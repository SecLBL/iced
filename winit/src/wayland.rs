//! Clipboard and drag and drop on Wayland, through `wl_data_device`.
//!
//! `winit` does not implement drag and drop on Wayland, and `arboard` reads the
//! clipboard through the `data-control` protocols, which some compositors do not
//! expose to every client (e.g. Hyprland to Flatpak apps). Both are covered here
//! the way regular toolkits do it: a `wl_data_device` bound on the application's
//! own `wl_display`, with its own event queue on a worker thread (the same
//! approach as `smithay-clipboard`, extended with images, files and drops).
use crate::core::clipboard::{Content, Error, Kind};
use crate::core::{Event, window};

use sctk::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use sctk::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use sctk::data_device_manager::data_source::{CopyPasteSource, DataSourceHandler};
use sctk::data_device_manager::{DataDeviceManagerState, WritePipe};
use sctk::dispatch2::Dispatch2;
use sctk::reexports::calloop::channel::{self, Sender};
use sctk::reexports::calloop::{EventLoop, LoopHandle};
use sctk::reexports::calloop_wayland_source::WaylandSource;
use sctk::reexports::client::backend::{Backend, ObjectId};
use sctk::reexports::client::globals::registry_queue_init;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_data_source::WlDataSource;
use sctk::reexports::client::protocol::wl_keyboard::{self, WlKeyboard};
use sctk::reexports::client::protocol::wl_pointer::WlPointer;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};
use sctk::registry::{ProvidesRegistryState, RegistryState};
use sctk::seat::pointer::{PointerData, PointerEvent, PointerEventKind, PointerHandler};
use sctk::seat::{Capability, SeatHandler, SeatState};
use sctk::{delegate_dispatch2, delegate_registry, registry_handlers};

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::SendError;
use std::thread;

/// Delivers an event to the window with the given id.
pub type Emit = Arc<dyn Fn(window::Id, Event) + Send + Sync>;

type ReadCallback = Box<dyn FnOnce(Result<Content, Error>) + Send>;
type WriteCallback = Box<dyn FnOnce(Result<(), Error>) + Send>;

enum Command {
    Read(Kind, ReadCallback),
    Write(Content, WriteCallback),
    AddWindow {
        surface: usize,
        id: window::Id,
    },
    RemoveWindow(window::Id),
    /// A drop was read completely; the offer can be finished.
    DropDone(DragOffer),
    Exit,
}

/// A `wl_data_device` running on its own thread.
pub struct Wayland {
    sender: Sender<Command>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Wayland {
    /// Connects to the given `wl_display`.
    ///
    /// Returns `None` if the compositor has no `wl_data_device_manager`.
    ///
    /// # Safety
    /// `display` must be a valid `wl_display` pointer that outlives the result.
    #[allow(unsafe_code)]
    pub unsafe fn connect(display: *mut c_void, emit: Emit) -> Option<Self> {
        // SAFETY: forwarded to the caller.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);
        let (sender, receiver) = channel::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker_sender = sender.clone();

        let thread = thread::Builder::new()
            .name("iced-wayland-data-device".into())
            .spawn(move || run(connection, receiver, worker_sender, emit, ready_tx))
            .ok()?;

        if ready_rx.recv().unwrap_or(false) {
            Some(Self {
                sender,
                thread: Some(thread),
            })
        } else {
            let _ = thread.join();
            None
        }
    }

    /// Reads the clipboard.
    pub fn read(&self, kind: Kind, callback: impl FnOnce(Result<Content, Error>) + Send + 'static) {
        if let Err(SendError(Command::Read(_, callback))) =
            self.sender.send(Command::Read(kind, Box::new(callback)))
        {
            callback(Err(Error::ClipboardUnavailable));
        }
    }

    /// Writes the clipboard.
    pub fn write(
        &self,
        content: Content,
        callback: impl FnOnce(Result<(), Error>) + Send + 'static,
    ) {
        if let Err(SendError(Command::Write(_, callback))) = self
            .sender
            .send(Command::Write(content, Box::new(callback)))
        {
            callback(Err(Error::ClipboardUnavailable));
        }
    }

    /// Routes drops on the given `wl_surface` pointer to the window `id`.
    pub fn add_window(&self, surface: *mut c_void, id: window::Id) {
        let _ = self.sender.send(Command::AddWindow {
            surface: surface as usize,
            id,
        });
    }

    /// Forgets the window `id`.
    pub fn remove_window(&self, id: window::Id) {
        let _ = self.sender.send(Command::RemoveWindow(id));
    }
}

impl Drop for Wayland {
    fn drop(&mut self) {
        let _ = self.sender.send(Command::Exit);

        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    connection: Connection,
    receiver: channel::Channel<Command>,
    sender: Sender<Command>,
    emit: Emit,
    ready: std::sync::mpsc::Sender<bool>,
) {
    let Ok((globals, queue)) = registry_queue_init::<State>(&connection) else {
        let _ = ready.send(false);
        return;
    };

    let qh = queue.handle();

    let Ok(manager) = DataDeviceManagerState::bind(&globals, &qh) else {
        let _ = ready.send(false);
        return;
    };

    let Ok(mut event_loop) = EventLoop::<State>::try_new() else {
        let _ = ready.send(false);
        return;
    };

    let seat_state = SeatState::new(&globals, &qh);
    let mut state = State {
        registry: RegistryState::new(&globals),
        manager,
        seats: HashMap::new(),
        latest_seat: None,
        sources: Vec::new(),
        offered: Arc::new(Vec::new()),
        windows: Vec::new(),
        sender,
        emit,
        qh: qh.clone(),
        exit: false,
        seat_state,
    };

    for seat in state.seat_state.seats() {
        state.add_seat(&seat);
    }

    let handle: LoopHandle<'static, State> = event_loop.handle();

    let inserted = handle
        .insert_source(receiver, |event, _, state| {
            if let channel::Event::Msg(command) = event {
                state.command(command);
            }
        })
        .is_ok()
        && WaylandSource::new(connection, queue)
            .insert(handle.clone())
            .is_ok();

    let _ = ready.send(inserted);

    while inserted && !state.exit {
        if event_loop.dispatch(None, &mut state).is_err() {
            break;
        }
    }
}

struct Seat {
    device: DataDevice,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    has_focus: bool,
    serial: u32,
}

struct State {
    registry: RegistryState,
    seat_state: SeatState,
    manager: DataDeviceManagerState,
    seats: HashMap<ObjectId, Seat>,
    latest_seat: Option<ObjectId>,
    sources: Vec<CopyPasteSource>,
    /// What our current selection offers, per MIME type.
    offered: Arc<Vec<(String, Vec<u8>)>>,
    windows: Vec<(usize, window::Id)>,
    sender: Sender<Command>,
    emit: Emit,
    qh: QueueHandle<State>,
    exit: bool,
}

impl State {
    fn add_seat(&mut self, seat: &WlSeat) {
        let _ = self.seats.entry(seat.id()).or_insert_with(|| Seat {
            device: self.manager.get_data_device(&self.qh, seat),
            keyboard: None,
            pointer: None,
            has_focus: false,
            serial: 0,
        });
    }

    fn latest(&self) -> Option<&Seat> {
        self.seats.get(self.latest_seat.as_ref()?)
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Read(kind, callback) => self.read(kind, callback),
            Command::Write(content, callback) => callback(self.write(content)),
            Command::AddWindow { surface, id } => self.windows.push((surface, id)),
            Command::RemoveWindow(id) => self.windows.retain(|(_, window)| *window != id),
            Command::DropDone(offer) => {
                offer.finish();
                offer.destroy();
            }
            Command::Exit => self.exit = true,
        }
    }

    fn read(&mut self, kind: Kind, callback: ReadCallback) {
        let Some(offer) = self
            .latest()
            .filter(|seat| seat.has_focus)
            .and_then(|seat| seat.device.data().selection_offer())
        else {
            callback(Err(Error::ContentNotAvailable));
            return;
        };

        let Some(mime) = offer.with_mime_types(|offered| pick_mime(kind, offered)) else {
            callback(Err(Error::ContentNotAvailable));
            return;
        };

        let Ok(pipe) = offer.receive(mime.clone()) else {
            callback(Err(Error::ContentNotAvailable));
            return;
        };

        // The source may be ourselves: its `send` is answered by this very
        // thread, so the pipe must be drained elsewhere.
        let _ = thread::spawn(move || {
            callback(read_to_end(pipe.into()).and_then(|bytes| decode(kind, &mime, bytes)));
        });
    }

    fn write(&mut self, content: Content) -> Result<(), Error> {
        let seat = self
            .latest()
            .filter(|seat| seat.has_focus)
            .ok_or(Error::ClipboardUnavailable)?;

        let offered = encode(content)?;
        let source = self
            .manager
            .create_copy_paste_source(&self.qh, offered.iter().map(|(mime, _)| mime.as_str()));

        source.set_selection(&seat.device, seat.serial);
        self.offered = Arc::new(offered);
        self.sources.push(source);

        Ok(())
    }

    fn window(&self, surface: &WlSurface) -> Option<window::Id> {
        let pointer = surface.id().as_ptr() as usize;

        self.windows
            .iter()
            .find(|(surface, _)| *surface == pointer)
            .or_else(|| self.windows.first().filter(|_| self.windows.len() == 1))
            .map(|(_, id)| *id)
    }

    fn drag_offer(&self, device: &WlDataDevice) -> Option<DragOffer> {
        self.seats
            .values()
            .find(|seat| seat.device.inner() == device)?
            .device
            .data()
            .drag_offer()
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        self.add_seat(&seat);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let pointer = (capability == Capability::Pointer)
            .then(|| self.seat_state.get_pointer(qh, &seat).ok())
            .flatten();

        let Some(state) = self.seats.get_mut(&seat.id()) else {
            return;
        };

        match capability {
            Capability::Keyboard => {
                state.keyboard = Some(seat.get_keyboard(qh, KeyboardData(seat.id())));
            }
            Capability::Pointer => state.pointer = pointer,
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        let Some(state) = self.seats.get_mut(&seat.id()) else {
            return;
        };

        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = state.keyboard.take()
                    && keyboard.version() >= 3
                {
                    keyboard.release();
                }

                state.has_focus = false;
            }
            Capability::Pointer => {
                if let Some(pointer) = state.pointer.take()
                    && pointer.version() >= 3
                {
                    pointer.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        let _ = self.seats.remove(&seat.id());
    }
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(seat_id) = pointer
            .data::<PointerData<()>>()
            .map(|data| data.seat().id())
        else {
            return;
        };

        let Some(seat) = self.seats.get_mut(&seat_id) else {
            return;
        };

        for event in events {
            if let PointerEventKind::Press { serial, .. }
            | PointerEventKind::Release { serial, .. } = event.kind
            {
                seat.serial = serial;
                self.latest_seat = Some(seat_id.clone());
            }
        }
    }
}

/// Our own `wl_keyboard`, only for focus and the serial a selection needs.
struct KeyboardData(ObjectId);

impl Dispatch2<WlKeyboard, State> for KeyboardData {
    fn event(
        &self,
        state: &mut State,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        let seat_id = &self.0;
        let Some(seat) = state.seats.get_mut(seat_id) else {
            return;
        };

        match event {
            wl_keyboard::Event::Enter { serial, .. } => {
                seat.serial = serial;
                seat.has_focus = true;
                state.latest_seat = Some(seat_id.clone());
            }
            wl_keyboard::Event::Leave { .. } => {
                seat.has_focus = false;
            }
            wl_keyboard::Event::Key { serial, .. }
            | wl_keyboard::Event::Modifiers { serial, .. } => {
                seat.serial = serial;
                state.latest_seat = Some(seat_id.clone());
            }
            _ => {}
        }
    }
}

impl DataDeviceHandler for State {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        device: &WlDataDevice,
        _: f64,
        _: f64,
        surface: &WlSurface,
    ) {
        let Some(offer) = self.drag_offer(device) else {
            return;
        };

        // Only files are accepted; anything else is refused so the source can
        // show the right cursor.
        let accepts = offer.with_mime_types(|mimes| mimes.iter().any(|mime| mime == URI_LIST));

        if accepts {
            offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
            offer.accept_mime_type(offer.serial, Some(URI_LIST.to_owned()));
        } else {
            offer.set_actions(DndAction::empty(), DndAction::empty());
            offer.accept_mime_type(offer.serial, None);
        }

        // ponytail: no `FileHovered` (would need the paths before the drop);
        // add it when a frontend wants hover feedback.
        let _ = surface;
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, device: &WlDataDevice) {
        let Some(offer) = self.drag_offer(device) else {
            return;
        };

        let Some(window) = self.window(&offer.surface) else {
            offer.destroy();
            return;
        };

        let Ok(pipe) = offer.receive(URI_LIST.to_owned()) else {
            offer.destroy();
            return;
        };

        let emit = self.emit.clone();
        let sender = self.sender.clone();

        let _ = thread::spawn(move || {
            if let Ok(bytes) = read_to_end(pipe.into()) {
                for path in parse_uri_list(&String::from_utf8_lossy(&bytes)) {
                    emit(window, Event::Window(window::Event::FileDropped(path)));
                }
            }

            let _ = sender.send(Command::DropDone(offer));
        });
    }
}

impl DataOfferHandler for State {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

impl DataSourceHandler for State {
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        mime: String,
        pipe: WritePipe,
    ) {
        let offered = self.offered.clone();

        // A slow reader must not stall this thread.
        let _ = thread::spawn(move || {
            if let Some((_, bytes)) = offered.iter().find(|(offered, _)| *offered == mime) {
                let _ = File::from(OwnedFd::from(pipe)).write_all(bytes);
            }
        });
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.sources.retain(|own| own.inner() != source);
        source.destroy();
    }

    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
}

impl ProvidesRegistryState for State {
    registry_handlers![SeatState];

    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
}

delegate_registry!(State);
delegate_dispatch2!(State);

fn read_to_end(fd: OwnedFd) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();

    let _ = File::from(fd)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::ContentNotAvailable)?;

    Ok(bytes)
}

const URI_LIST: &str = "text/uri-list";
const TEXT: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];
const HTML: &str = "text/html";
const PNG: &str = "image/png";

/// Picks the MIME type to read `kind` from, out of what a source offers.
fn pick_mime(kind: Kind, offered: &[String]) -> Option<String> {
    let find = |wanted: &str| offered.iter().find(|mime| *mime == wanted).cloned();

    match kind {
        Kind::Text => TEXT.iter().find_map(|mime| find(mime)),
        Kind::Html => find(HTML),
        Kind::Files => find(URI_LIST),
        #[cfg(feature = "image")]
        Kind::Image => find(PNG).or_else(|| {
            offered
                .iter()
                .find(|mime| {
                    mime.starts_with("image/") && image::ImageFormat::from_mime_type(mime).is_some()
                })
                .cloned()
        }),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Turns the bytes read for `mime` into clipboard content.
fn decode(kind: Kind, mime: &str, bytes: Vec<u8>) -> Result<Content, Error> {
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|_| Error::ConversionFailure);

    match kind {
        Kind::Text => text(bytes).map(|text| Content::Text(text.replace("\r\n", "\n"))),
        Kind::Html => text(bytes).map(Content::Html),
        Kind::Files => Ok(Content::Files(parse_uri_list(&text(bytes)?))),
        #[cfg(feature = "image")]
        Kind::Image => {
            let format =
                image::ImageFormat::from_mime_type(mime).ok_or(Error::ConversionFailure)?;
            let rgba = image::load_from_memory_with_format(&bytes, format)
                .map_err(|_| Error::ConversionFailure)?
                .to_rgba8();

            Ok(Content::Image(crate::core::clipboard::Image {
                size: crate::core::Size::new(rgba.width(), rgba.height()),
                rgba: crate::core::Bytes::from(rgba.into_raw()),
            }))
        }
        #[allow(unreachable_patterns)]
        _ => {
            let _ = mime;
            Err(Error::ContentNotAvailable)
        }
    }
}

/// Turns clipboard content into the bytes we offer, per MIME type.
fn encode(content: Content) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let each = |mimes: &[&str], bytes: Vec<u8>| {
        mimes
            .iter()
            .map(|mime| ((*mime).to_owned(), bytes.clone()))
            .collect()
    };

    match content {
        Content::Text(text) => Ok(each(&TEXT, text.into_bytes())),
        Content::Html(html) => Ok(each(&[HTML], html.into_bytes())),
        Content::Files(files) => {
            let list = to_uri_list(&files);
            let mut offered = each(&[URI_LIST], list.clone().into_bytes());
            // Plain-text targets get the paths, like file managers do.
            offered.extend(each(
                &TEXT,
                files
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into_bytes(),
            ));
            Ok(offered)
        }
        #[cfg(feature = "image")]
        Content::Image(image) => {
            let rgba = image::RgbaImage::from_raw(
                image.size.width,
                image.size.height,
                image.rgba.to_vec(),
            )
            .ok_or(Error::ConversionFailure)?;
            let mut png = std::io::Cursor::new(Vec::new());

            rgba.write_to(&mut png, image::ImageFormat::Png)
                .map_err(|_| Error::ConversionFailure)?;

            Ok(each(&[PNG], png.into_inner()))
        }
        #[allow(unreachable_patterns)]
        _ => Err(Error::ClipboardUnavailable),
    }
}

/// Parses a `text/uri-list` (RFC 2483) into local paths; other URIs are skipped.
fn parse_uri_list(list: &str) -> Vec<PathBuf> {
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|uri| uri.strip_prefix("file://"))
        // `file://host/path`: the path starts at the first slash.
        .filter_map(|rest| rest.find('/').map(|slash| &rest[slash..]))
        .filter_map(percent_decode)
        .map(PathBuf::from)
        .collect()
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }

    String::from_utf8(decoded).ok()
}

fn to_uri_list(files: &[PathBuf]) -> String {
    files
        .iter()
        .map(|path| {
            let mut uri = String::from("file://");

            for byte in path.display().to_string().bytes() {
                if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                    uri.push(byte as char);
                } else {
                    uri.push_str(&format!("%{byte:02X}"));
                }
            }

            uri + "\r\n"
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list_round_trips_local_paths() {
        let files = vec![PathBuf::from("/home/a b/ü.png"), PathBuf::from("/tmp/x%y")];
        let list = to_uri_list(&files);

        assert_eq!(
            list,
            "file:///home/a%20b/%C3%BC.png\r\nfile:///tmp/x%25y\r\n"
        );
        assert_eq!(parse_uri_list(&list), files);
    }

    #[test]
    fn uri_list_skips_comments_remote_uris_and_broken_escapes() {
        let list = "# comment\r\nhttps://example.com/x\r\nfile://localhost/etc/hosts\r\nfile:///bad%zz\r\n\r\n";

        assert_eq!(parse_uri_list(list), vec![PathBuf::from("/etc/hosts")]);
    }

    #[test]
    fn picks_preferred_text_mime() {
        let offered = [
            "text/plain".to_owned(),
            "text/plain;charset=utf-8".to_owned(),
        ];

        assert_eq!(
            pick_mime(Kind::Text, &offered).as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(pick_mime(Kind::Files, &offered), None);
    }

    #[test]
    fn text_offers_all_text_targets_and_normalizes_on_read() {
        let offered = encode(Content::Text("a\r\nb".into())).unwrap();

        assert_eq!(offered.len(), TEXT.len());
        assert!(matches!(
            decode(Kind::Text, TEXT[0], offered[0].1.clone()),
            Ok(Content::Text(text)) if text == "a\nb"
        ));
    }

    #[cfg(feature = "image")]
    #[test]
    fn image_round_trips_through_png() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 128];
        let image = crate::core::clipboard::Image {
            size: crate::core::Size::new(2, 1),
            rgba: crate::core::Bytes::from(rgba.clone()),
        };

        let offered = encode(Content::Image(image)).unwrap();
        assert_eq!(offered[0].0, PNG);
        assert_eq!(
            pick_mime(Kind::Image, &[PNG.to_owned()]).as_deref(),
            Some(PNG)
        );

        let Ok(Content::Image(back)) = decode(Kind::Image, PNG, offered[0].1.clone()) else {
            panic!("PNG did not decode");
        };

        assert_eq!(back.size, crate::core::Size::new(2, 1));
        assert_eq!(back.rgba.as_ref(), rgba.as_slice());
    }
}
