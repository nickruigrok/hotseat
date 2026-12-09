//! An X server for the window manager's tests: it speaks the X11 wire
//! protocol on one connection, answers the requests the window manager
//! waits on, records the rest, and sends the events a test asks for.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use x11rb::protocol::xproto::{
    BackingStore, ClientMessageEvent, ConfigWindow, ConfigureNotifyEvent, ConfigureRequestEvent,
    CreateNotifyEvent, DestroyNotifyEvent, EventMask, ImageOrder, MapNotifyEvent, MapRequestEvent,
    Property, PropertyNotifyEvent, Screen, Setup, StackMode, UnmapNotifyEvent,
};
use x11rb::x11_utils::Serialize;

/// The screen's root window.
pub(super) const ROOT: u32 = 0x100;
/// The first atom the server makes; the ones below are X11's own.
const FIRST_ATOM: u32 = 100;
/// X11's predefined atoms the window manager uses.
const PREDEFINED: [(&str, u32); 6] = [
    ("ATOM", 4),
    ("CARDINAL", 6),
    ("STRING", 31),
    ("WINDOW", 33),
    ("WM_NAME", 39),
    ("WM_CLASS", 67),
];
/// The major opcodes the server gives its extensions.
const COMPOSITE: u8 = 140;
const XFIXES: u8 = 141;
/// How long a test waits for the window manager.
const WAIT: Duration = Duration::from_secs(5);
/// How often the server looks for a test's events while no request comes.
const TICK: Duration = Duration::from_millis(2);

/// A request the window manager sent, as the server understood it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Seen {
    CreateWindow {
        window: u32,
        parent: u32,
    },
    EventMask {
        window: u32,
        mask: u32,
    },
    DestroyWindow(u32),
    MapWindow(u32),
    ConfigureWindow {
        window: u32,
        x: Option<i32>,
        y: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        above: bool,
    },
    ChangeProperty {
        window: u32,
        property: u32,
    },
    SendEvent {
        destination: u32,
        mask: u32,
        event: [u8; 32],
    },
    SetInputFocus(u32),
    /// Composite's `RedirectSubwindows`; `manual` for `Redirect::MANUAL`.
    RedirectSubwindows {
        window: u32,
        manual: bool,
    },
    /// `XFixes`' `SetClientDisconnectMode`.
    ClientDisconnectMode(u32),
    SetSelectionOwner {
        owner: u32,
        selection: u32,
    },
    /// A request the server doesn't know: the window manager waits in
    /// vain if it wanted a reply.
    Unknown(u8),
}

/// A property's type, format and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Value {
    pub(super) kind: u32,
    pub(super) format: u8,
    pub(super) data: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct Geometry {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    mapped: bool,
    override_redirect: bool,
}

#[derive(Debug, Default)]
struct World {
    seen: Vec<Seen>,
    atoms: Vec<String>,
    properties: HashMap<(u32, u32), Value>,
    windows: HashMap<u32, Geometry>,
    focus: u32,
}

impl World {
    fn atom(&mut self, name: &str) -> u32 {
        if let Some((_, atom)) = PREDEFINED.iter().find(|(known, _)| *known == name) {
            return *atom;
        }
        let index = self
            .atoms
            .iter()
            .position(|known| known == name)
            .unwrap_or_else(|| {
                self.atoms.push(name.to_owned());
                self.atoms.len() - 1
            });
        FIRST_ATOM + u32::try_from(index).unwrap()
    }
}

enum Command {
    Event([u8; 32]),
}

/// The X server on its own thread, serving one connection.
pub(super) struct FakeServer {
    world: Arc<Mutex<World>>,
    commands: Sender<Command>,
    stream: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl FakeServer {
    /// Serves the window manager connected to `stream`.
    pub(super) fn spawn(stream: UnixStream) -> Self {
        let world = Arc::new(Mutex::new(World::default()));
        world.lock().unwrap().windows.insert(
            ROOT,
            Geometry {
                x: 0,
                y: 0,
                width: 1280,
                height: 800,
                mapped: true,
                override_redirect: false,
            },
        );
        let (commands, inbox) = unbounded();
        let shared = Arc::clone(&world);
        let ours = stream.try_clone().unwrap();
        let thread = thread::spawn(move || {
            let mut connection = Connection {
                stream,
                world: shared,
                inbox,
                sequence: 0,
            };
            connection.serve();
        });
        Self {
            world,
            commands,
            stream: ours,
            thread: Some(thread),
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    /// An atom's number, made when new.
    pub(super) fn atom(&self, name: &str) -> u32 {
        self.world().atom(name)
    }

    /// Everything the window manager sent so far.
    pub(super) fn seen(&self) -> Vec<Seen> {
        self.world().seen.clone()
    }

    /// A window's property, as the window manager or a test last set it.
    pub(super) fn property(&self, window: u32, name: &str) -> Option<Value> {
        let atom = self.atom(name);
        self.world().properties.get(&(window, atom)).cloned()
    }

    /// The window with the keyboard.
    pub(super) fn focus(&self) -> u32 {
        self.world().focus
    }

    /// Waits until the window manager sent what `found` looks for.
    pub(super) fn wait_for(&self, what: &str, found: impl Fn(&Seen) -> bool) -> Seen {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(seen) = self.world().seen.iter().find(|seen| found(seen)) {
                return seen.clone();
            }
            assert!(
                Instant::now() < deadline,
                "the window manager never sent {what}: {:?}",
                self.seen()
            );
            thread::sleep(TICK);
        }
    }

    /// Forgets what the window manager sent so far.
    pub(super) fn clear(&self) {
        self.world().seen.clear();
    }

    /// Waits until the window manager handled every event sent before:
    /// it passes on a configure request for a window it doesn't track.
    pub(super) fn sync(&self) {
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);
        let marker = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stranger = 0x00ff_0000;
        self.send(&ConfigureRequestEvent {
            response_type: x11rb::protocol::xproto::CONFIGURE_REQUEST_EVENT,
            stack_mode: StackMode::ABOVE,
            sequence: 0,
            parent: ROOT,
            window: stranger,
            sibling: 0,
            x: 0,
            y: 0,
            width: marker,
            height: 1,
            border_width: 0,
            value_mask: ConfigWindow::WIDTH,
        });
        self.wait_for("the sync's configure", |seen| {
            matches!(seen, Seen::ConfigureWindow { window, width: Some(width), .. }
                if *window == stranger && *width == u32::from(marker))
        });
    }

    fn send<'a, E>(&self, event: &'a E)
    where
        [u8; 32]: From<&'a E>,
    {
        self.commands
            .send(Command::Event(<[u8; 32]>::from(event)))
            .unwrap();
    }

    /// Sets a property without telling anyone.
    pub(super) fn set_property(
        &self,
        window: u32,
        name: &str,
        kind: &str,
        format: u8,
        data: &[u8],
    ) {
        let mut world = self.world();
        let (atom, kind) = (world.atom(name), world.atom(kind));
        world.properties.insert(
            (window, atom),
            Value {
                kind,
                format,
                data: data.to_vec(),
            },
        );
    }

    /// Sets a list of atoms.
    pub(super) fn set_atoms(&self, window: u32, name: &str, atoms: &[&str]) {
        let data: Vec<u8> = atoms
            .iter()
            .flat_map(|atom| self.atom(atom).to_ne_bytes())
            .collect();
        self.set_property(window, name, "ATOM", 32, &data);
    }

    /// Says a property changed.
    pub(super) fn property_notify(&self, window: u32, name: &str) {
        self.send(&PropertyNotifyEvent {
            response_type: x11rb::protocol::xproto::PROPERTY_NOTIFY_EVENT,
            sequence: 0,
            window,
            atom: self.atom(name),
            time: 0,
            state: Property::NEW_VALUE,
        });
    }

    /// An app creates a top-level window.
    pub(super) fn create(
        &self,
        window: u32,
        (x, y, width, height): (i16, i16, u16, u16),
        override_redirect: bool,
    ) {
        self.world().windows.insert(
            window,
            Geometry {
                x,
                y,
                width,
                height,
                mapped: false,
                override_redirect,
            },
        );
        self.send(&CreateNotifyEvent {
            response_type: x11rb::protocol::xproto::CREATE_NOTIFY_EVENT,
            sequence: 0,
            parent: ROOT,
            window,
            x,
            y,
            width,
            height,
            border_width: 0,
            override_redirect,
        });
    }

    /// An app asks to map a managed window.
    pub(super) fn map_request(&self, window: u32) {
        self.send(&MapRequestEvent {
            response_type: x11rb::protocol::xproto::MAP_REQUEST_EVENT,
            sequence: 0,
            parent: ROOT,
            window,
        });
    }

    /// An app maps an override-redirect window itself.
    pub(super) fn map(&self, window: u32) {
        if let Some(geometry) = self.world().windows.get_mut(&window) {
            geometry.mapped = true;
        }
        self.send(&map_notify(window, true));
    }

    /// An app moves an override-redirect window itself.
    pub(super) fn move_to(&self, window: u32, (x, y, width, height): (i16, i16, u16, u16)) {
        if let Some(geometry) = self.world().windows.get_mut(&window) {
            (geometry.x, geometry.y, geometry.width, geometry.height) = (x, y, width, height);
        }
        self.send(&ConfigureNotifyEvent {
            response_type: x11rb::protocol::xproto::CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: ROOT,
            window,
            above_sibling: 0,
            x,
            y,
            width,
            height,
            border_width: 0,
            override_redirect: true,
        });
    }

    /// An app unmaps a window.
    pub(super) fn unmap(&self, window: u32) {
        if let Some(geometry) = self.world().windows.get_mut(&window) {
            geometry.mapped = false;
        }
        self.send(&unmap_notify(window));
    }

    /// An app destroys a window.
    pub(super) fn destroy(&self, window: u32) {
        let gone = self.world().windows.remove(&window);
        if gone.is_some_and(|geometry| geometry.mapped) {
            self.send(&unmap_notify(window));
        }
        self.send(&destroy_notify(window));
    }

    /// A managed window asks for a size.
    pub(super) fn configure_request(&self, window: u32, width: u16, height: u16) {
        self.send(&ConfigureRequestEvent {
            response_type: x11rb::protocol::xproto::CONFIGURE_REQUEST_EVENT,
            stack_mode: StackMode::ABOVE,
            sequence: 0,
            parent: ROOT,
            window,
            sibling: 0,
            x: 0,
            y: 0,
            width,
            height,
            border_width: 0,
            value_mask: ConfigWindow::WIDTH | ConfigWindow::HEIGHT,
        });
    }

    /// A client message about `window`: from the X server itself, or, with
    /// `sent`, through another app's `SendEvent`.
    pub(super) fn client_message(&self, window: u32, kind: &str, data: [u32; 5], sent: bool) {
        let mut event =
            <[u8; 32]>::from(&ClientMessageEvent::new(32, window, self.atom(kind), data));
        if sent {
            event[0] |= super::SENT_EVENT;
        }
        self.commands.send(Command::Event(event)).unwrap();
    }

    /// Xwayland crashes: its window manager's connection closes.
    pub(super) fn crash(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.crash();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn map_notify(window: u32, override_redirect: bool) -> MapNotifyEvent {
    MapNotifyEvent {
        response_type: x11rb::protocol::xproto::MAP_NOTIFY_EVENT,
        sequence: 0,
        event: ROOT,
        window,
        override_redirect,
    }
}

fn unmap_notify(window: u32) -> UnmapNotifyEvent {
    UnmapNotifyEvent {
        response_type: x11rb::protocol::xproto::UNMAP_NOTIFY_EVENT,
        sequence: 0,
        event: ROOT,
        window,
        from_configure: false,
    }
}

fn destroy_notify(window: u32) -> DestroyNotifyEvent {
    DestroyNotifyEvent {
        response_type: x11rb::protocol::xproto::DESTROY_NOTIFY_EVENT,
        sequence: 0,
        event: ROOT,
        window,
    }
}

/// The server's end of the window manager's connection.
struct Connection {
    stream: UnixStream,
    world: Arc<Mutex<World>>,
    inbox: Receiver<Command>,
    sequence: u16,
}

impl Connection {
    fn serve(&mut self) {
        let mut request = [0; 12];
        if self.stream.read_exact(&mut request).is_err() {
            return;
        }
        if self.stream.write_all(&setup()).is_err() {
            return;
        }
        self.stream.set_read_timeout(Some(TICK)).unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            while let Ok(Command::Event(event)) = self.inbox.try_recv() {
                if self.event(event).is_err() {
                    return;
                }
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(_) => return,
            }
            while buffer.len() >= 4 {
                let length = usize::from(u16::from_ne_bytes([buffer[2], buffer[3]])) * 4;
                if length == 0 || buffer.len() < length {
                    break;
                }
                let request: Vec<u8> = buffer.drain(..length).collect();
                self.sequence = self.sequence.wrapping_add(1);
                if self.request(&request).is_err() {
                    return;
                }
            }
        }
    }

    fn event(&mut self, mut event: [u8; 32]) -> std::io::Result<()> {
        event[2..4].copy_from_slice(&self.sequence.to_ne_bytes());
        self.stream.write_all(&event)
    }

    fn reply(&mut self, data: u8, body: &[u8]) -> std::io::Result<()> {
        let mut reply = vec![1, data];
        reply.extend_from_slice(&self.sequence.to_ne_bytes());
        let extra = body.len().saturating_sub(24).div_ceil(4);
        reply.extend_from_slice(&u32::try_from(extra).unwrap().to_ne_bytes());
        reply.extend_from_slice(body);
        reply.resize(32 + extra * 4, 0);
        self.stream.write_all(&reply)
    }

    fn request(&mut self, request: &[u8]) -> std::io::Result<()> {
        match request[0] {
            1 => self.create_window(request),
            4 => self.destroy_window(word(request, 4)),
            8 => self.map_window(word(request, 4)),
            12 => self.configure(request),
            16 | 20 | 43 | 98 => self.answer(request),
            COMPOSITE | XFIXES => self.extension(request),
            _ => {
                self.record(request);
                Ok(())
            }
        }
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    /// `CreateWindow`: the X server tells the window manager.
    fn create_window(&mut self, request: &[u8]) -> std::io::Result<()> {
        let (window, parent) = (word(request, 4), word(request, 8));
        self.world()
            .seen
            .push(Seen::CreateWindow { window, parent });
        self.event(<[u8; 32]>::from(&CreateNotifyEvent {
            response_type: x11rb::protocol::xproto::CREATE_NOTIFY_EVENT,
            sequence: 0,
            parent,
            window,
            x: -1,
            y: -1,
            width: 1,
            height: 1,
            border_width: 0,
            override_redirect: false,
        }))
    }

    fn destroy_window(&mut self, window: u32) -> std::io::Result<()> {
        let gone = {
            let mut world = self.world();
            world.seen.push(Seen::DestroyWindow(window));
            world.windows.remove(&window)
        };
        if gone.is_some_and(|geometry| geometry.mapped) {
            self.event(<[u8; 32]>::from(&unmap_notify(window)))?;
        }
        self.event(<[u8; 32]>::from(&destroy_notify(window)))
    }

    fn map_window(&mut self, window: u32) -> std::io::Result<()> {
        let geometry = {
            let mut world = self.world();
            world.seen.push(Seen::MapWindow(window));
            world.windows.get_mut(&window).map(|geometry| {
                geometry.mapped = true;
                *geometry
            })
        };
        match geometry {
            Some(geometry) => self.event(<[u8; 32]>::from(&map_notify(
                window,
                geometry.override_redirect,
            ))),
            None => Ok(()),
        }
    }

    /// The requests the window manager waits on.
    fn answer(&mut self, request: &[u8]) -> std::io::Result<()> {
        match request[0] {
            // InternAtom.
            16 => {
                let length = usize::from(u16::from_ne_bytes([request[4], request[5]]));
                let name = String::from_utf8_lossy(&request[8..8 + length]).into_owned();
                let atom = self.world().atom(&name);
                self.reply(0, &atom.to_ne_bytes())
            }
            // GetProperty.
            20 => {
                let key = (word(request, 4), word(request, 8));
                let value = self.world().properties.get(&key).cloned();
                let Some(value) = value else {
                    return self.reply(0, &[0; 24]);
                };
                let units = value.data.len() / usize::from(value.format / 8);
                let mut body = Vec::new();
                body.extend_from_slice(&value.kind.to_ne_bytes());
                body.extend_from_slice(&0_u32.to_ne_bytes());
                body.extend_from_slice(&u32::try_from(units).unwrap().to_ne_bytes());
                body.extend_from_slice(&[0; 12]);
                body.extend_from_slice(&value.data);
                self.reply(value.format, &body)
            }
            // GetInputFocus.
            43 => {
                let focus = self.world().focus;
                self.reply(0, &focus.to_ne_bytes())
            }
            // QueryExtension: Composite and `XFixes`.
            _ => {
                let length = usize::from(u16::from_ne_bytes([request[4], request[5]]));
                let opcode = match &request[8..8 + length] {
                    b"Composite" => COMPOSITE,
                    b"XFIXES" => XFIXES,
                    _ => return self.reply(0, &[0; 4]),
                };
                self.reply(0, &[1, opcode, 0, 0])
            }
        }
    }

    /// A Composite or `XFixes` request, by its minor opcode.
    fn extension(&mut self, request: &[u8]) -> std::io::Result<()> {
        let seen = match (request[0], request[1]) {
            // QueryVersion: Composite 0.4, `XFixes` 6.0.
            (COMPOSITE, 0) => return self.version(0, 4),
            (XFIXES, 0) => return self.version(6, 0),
            (COMPOSITE, 2) => Seen::RedirectSubwindows {
                window: word(request, 4),
                manual: request[8] == 1,
            },
            (XFIXES, 33) => Seen::ClientDisconnectMode(word(request, 4)),
            (opcode, _) => Seen::Unknown(opcode),
        };
        self.world().seen.push(seen);
        Ok(())
    }

    fn version(&mut self, major: u32, minor: u32) -> std::io::Result<()> {
        let mut body = major.to_ne_bytes().to_vec();
        body.extend_from_slice(&minor.to_ne_bytes());
        self.reply(0, &body)
    }

    /// The requests the window manager doesn't wait on.
    fn record(&self, request: &[u8]) {
        let long = |at: usize| word(request, at);
        let mut world = self.world();
        let seen = match request[0] {
            // ChangeWindowAttributes, of which the window manager sets only
            // the event mask.
            2 => {
                let mask = long(8);
                let event_mask = 0x800;
                if mask & event_mask == 0 {
                    return;
                }
                let index = usize::try_from((mask & (event_mask - 1)).count_ones()).unwrap();
                Seen::EventMask {
                    window: long(4),
                    mask: long(12 + index * 4),
                }
            }
            18 => {
                let (window, property, kind) = (long(4), long(8), long(12));
                let format = request[16];
                let bytes = usize::try_from(long(20)).unwrap() * usize::from(format / 8);
                let data = request[24..24 + bytes].to_vec();
                world
                    .properties
                    .insert((window, property), Value { kind, format, data });
                Seen::ChangeProperty { window, property }
            }
            25 => Seen::SendEvent {
                destination: long(4),
                mask: long(8),
                event: request[12..44].try_into().unwrap(),
            },
            22 => Seen::SetSelectionOwner {
                owner: long(4),
                selection: long(8),
            },
            42 => {
                world.focus = long(4);
                Seen::SetInputFocus(long(4))
            }
            opcode => Seen::Unknown(opcode),
        };
        world.seen.push(seen);
    }

    /// `ConfigureWindow`: recorded, and told back as the X server does.
    fn configure(&mut self, request: &[u8]) -> std::io::Result<()> {
        let window = word(request, 4);
        let mask = ConfigWindow::from(u16::from_ne_bytes([request[8], request[9]]));
        let mut values = request[12..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|value| u32::from_ne_bytes(*value));
        let mut value = |flag: ConfigWindow| mask.contains(flag).then(|| values.next().unwrap());
        let signed = |value: u32| i32::from_ne_bytes(value.to_ne_bytes());
        let x = value(ConfigWindow::X).map(signed);
        let y = value(ConfigWindow::Y).map(signed);
        let width = value(ConfigWindow::WIDTH);
        let height = value(ConfigWindow::HEIGHT);
        let _border = value(ConfigWindow::BORDER_WIDTH);
        let _sibling = value(ConfigWindow::SIBLING);
        let above = value(ConfigWindow::STACK_MODE) == Some(u32::from(StackMode::ABOVE));
        let geometry = {
            let mut world = self.world();
            world.seen.push(Seen::ConfigureWindow {
                window,
                x,
                y,
                width,
                height,
                above,
            });
            world.windows.get_mut(&window).map(|geometry| {
                let short = |value: i32| i16::try_from(value).unwrap();
                let side = |value: u32| u16::try_from(value).unwrap();
                geometry.x = x.map_or(geometry.x, short);
                geometry.y = y.map_or(geometry.y, short);
                geometry.width = width.map_or(geometry.width, side);
                geometry.height = height.map_or(geometry.height, side);
                *geometry
            })
        };
        let Some(geometry) = geometry else {
            return Ok(());
        };
        self.event(<[u8; 32]>::from(&ConfigureNotifyEvent {
            response_type: x11rb::protocol::xproto::CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: ROOT,
            window,
            above_sibling: 0,
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            height: geometry.height,
            border_width: 0,
            override_redirect: geometry.override_redirect,
        }))
    }
}

/// A request's 32-bit value at byte `at`.
fn word(request: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(request[at..at + 4].try_into().unwrap())
}

/// The server's setup: one 1280×800 screen, ids from `0x0020_0000`.
fn setup() -> Vec<u8> {
    let setup = Setup {
        status: 1,
        protocol_major_version: 11,
        protocol_minor_version: 0,
        length: 0,
        release_number: 1,
        resource_id_base: 0x0020_0000,
        resource_id_mask: 0x001f_ffff,
        motion_buffer_size: 0,
        maximum_request_length: u16::MAX,
        image_byte_order: ImageOrder::LSB_FIRST,
        bitmap_format_bit_order: ImageOrder::LSB_FIRST,
        bitmap_format_scanline_unit: 32,
        bitmap_format_scanline_pad: 32,
        min_keycode: 8,
        max_keycode: 255,
        vendor: b"test".to_vec(),
        pixmap_formats: Vec::new(),
        roots: vec![Screen {
            root: ROOT,
            default_colormap: 0x20,
            white_pixel: 0x00ff_ffff,
            black_pixel: 0,
            current_input_masks: EventMask::NO_EVENT,
            width_in_pixels: 1280,
            height_in_pixels: 800,
            width_in_millimeters: 338,
            height_in_millimeters: 211,
            min_installed_maps: 1,
            max_installed_maps: 1,
            root_visual: 0x21,
            backing_stores: BackingStore::NOT_USEFUL,
            save_unders: false,
            root_depth: 24,
            allowed_depths: Vec::new(),
        }],
    };
    let mut bytes = setup.serialize();
    let length = u16::try_from((bytes.len() - 8) / 4).unwrap();
    bytes[6..8].copy_from_slice(&length.to_ne_bytes());
    bytes
}
