//! The window manager end to end: a fake X server on its connection and a
//! real Wayland client on Xwayland's, against the running compositor.

use std::io::{ErrorKind, Read as _, Write as _};
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use hotseat_proto::{
    ActionData, InputEvent, MouseButton, SeatMode, StreamFrame, Theme, Viewport, WindowInfo,
};
use tiny_skia::Pixmap;
use wayland_client::Proxy as _;
use wayland_client::protocol::wl_surface::WlSurface;
use x11rb::connection::Connection as _;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::xproto::{ConnectionExt as _, Setup};
use x11rb::rust_connection::{DefaultStream, RustConnection};

use self::app::{Client, PointerEvent, decode_webp, pixel};
use super::fake_server::{FakeServer, ROOT, Seen};
use super::{MAX_READ_BYTES_PER_TURN, WmStream};
use crate::encoder::EncoderPipeline;
use crate::ui::tokens::{TITLEBAR_BUTTON, TITLEBAR_HEIGHT};
use crate::wayland::{Compositor, Desktop, MAX_X11_WINDOWS};

#[allow(dead_code, reason = "shared with the seat tests, which use the rest")]
#[path = "../../tests/seat/app.rs"]
mod app;

/// Red, as a buffer's BGRA.
const RED: [u8; 4] = [0, 0, 255, 255];
/// Red, as the screenshot's RGBA.
const SHOWN_RED: [u8; 4] = [255, 0, 0, 255];
/// Green, in either order.
const GREEN: [u8; 4] = [0, 255, 0, 255];
const WAIT: Duration = Duration::from_secs(5);
/// `PropertyChangeMask`.
const PROPERTY_CHANGE: u32 = 0x0040_0000;
/// `SubstructureNotifyMask | SubstructureRedirectMask`.
const SUBSTRUCTURE: u32 = 0x0008_0000 | 0x0010_0000;

type Job = Box<dyn FnOnce(&mut Compositor) + Send>;

/// The compositor on its own thread, driven by closures.
struct Seat {
    jobs: Option<Sender<Job>>,
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
    socket: PathBuf,
    _stream: Receiver<StreamFrame>,
}

impl Seat {
    fn start() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "hotseat-x11-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (jobs, inbox) = unbounded::<Job>();
        let (wake, woken) = UnixStream::pair().unwrap();
        let (ready, started) = bounded(1);
        let (pipeline, stream) = EncoderPipeline::spawn(Instant::now()).unwrap();
        let path = socket.clone();
        let thread = thread::spawn(move || {
            let mut compositor = Compositor::new(
                &path,
                Desktop {
                    viewport: Viewport {
                        width: 1280,
                        height: 800,
                        dpr: 1.0,
                    },
                    theme: Theme::default(),
                    mode: SeatMode::Agent,
                },
                Arc::new(pipeline),
                Box::new(|_| {}),
                Box::new(|_| Ok(())),
            )
            .unwrap();
            ready.send(()).unwrap();
            compositor
                .run(&inbox, &woken, |compositor, job: Job| {
                    job(compositor);
                    ControlFlow::Continue(())
                })
                .unwrap();
        });
        started.recv().unwrap();
        Self {
            jobs: Some(jobs),
            wake,
            thread: Some(thread),
            socket,
            _stream: stream,
        }
    }

    fn with<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Compositor) -> T + Send + 'static,
    ) -> T {
        let (done, result) = bounded(1);
        self.jobs
            .as_ref()
            .unwrap()
            .send(Box::new(move |compositor| {
                let _ = done.send(job(compositor));
            }))
            .unwrap();
        (&self.wake).write_all(&[1]).unwrap();
        result.recv().unwrap()
    }

    fn input(&self, event: InputEvent) {
        self.with(move |compositor| compositor.input(&event));
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.with(|compositor| compositor.windows())
    }

    /// The screen's RGBA pixels and width.
    fn screen(&self) -> (Vec<u8>, u32) {
        let ActionData::Screenshot { data, .. } =
            self.with(|compositor| compositor.screenshot().unwrap())
        else {
            panic!("not a screenshot");
        };
        let (width, _, rgba) = decode_webp(&data);
        (rgba, width)
    }

    fn pixel(&self, x: i32, y: i32) -> [u8; 4] {
        let (rgba, width) = self.screen();
        pixel(&rgba, width, x, y)
    }

    fn click(&self, x: i32, y: i32) {
        let (x, y) = (u16::try_from(x).unwrap(), u16::try_from(y).unwrap());
        let button = MouseButton::Left;
        self.input(InputEvent::PointerDown { x, y, button });
        self.input(InputEvent::PointerUp { x, y, button });
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.jobs = None;
        let _ = (&self.wake).write_all(&[1]);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits until `done` holds.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A compositor serving an X server, with Xwayland's Wayland client.
struct X11 {
    seat: Seat,
    server: FakeServer,
    xwayland: Client,
}

impl X11 {
    fn start() -> Self {
        let seat = Seat::start();
        let (server, xwayland) = adopt(&seat);
        Self {
            seat,
            server,
            xwayland,
        }
    }

    /// A drawn surface of Xwayland's, `width` by `height` of `bgra`.
    fn surface(&mut self, width: i32, height: i32, bgra: [u8; 4]) -> WlSurface {
        let qh = self.xwayland.queue.handle();
        let surface = self.xwayland.compositor.create_surface(&qh, ());
        draw(&mut self.xwayland, &surface, width, height, bgra);
        surface
    }

    /// Names `window`'s surface, as Xwayland does.
    fn name(&self, window: u32, surface: &WlSurface) {
        let id = surface.id().protocol_id();
        self.server
            .client_message(window, "WL_SURFACE_ID", [id, 0, 0, 0, 0], false);
    }

    /// Opens a managed 400×300 window titled `title` and waits until it
    /// shows; with `delete`, it takes `WM_DELETE_WINDOW`.
    fn open(&mut self, window: u32, title: &str, delete: bool) -> (WlSurface, WindowInfo) {
        self.server
            .set_property(window, "WM_NAME", "STRING", 8, title.as_bytes());
        self.server
            .set_property(window, "WM_CLASS", "STRING", 8, b"xterm\0XTerm\0");
        if delete {
            self.server
                .set_atoms(window, "WM_PROTOCOLS", &["WM_DELETE_WINDOW"]);
        }
        self.server.create(window, (10, 20, 400, 300), false);
        self.server.map_request(window);
        self.server
            .wait_for("the map", |seen| *seen == Seen::MapWindow(window));
        let surface = self.surface(400, 300, RED);
        self.name(window, &surface);
        let info = self.shown(title);
        (surface, info)
    }

    /// Waits until the desktop shows a window titled `title`.
    fn shown(&self, title: &str) -> WindowInfo {
        let mut found = None;
        eventually(&format!("a window titled {title}"), || {
            found = self
                .seat
                .windows()
                .into_iter()
                .find(|window| window.title == title);
            found.is_some()
        });
        found.unwrap()
    }
}

/// Hands the compositor a new X server and Xwayland client.
fn adopt(seat: &Seat) -> (FakeServer, Client) {
    let (wayland, xwayland) = UnixStream::pair().unwrap();
    let (wm, theirs) = UnixStream::pair().unwrap();
    let server = FakeServer::spawn(theirs);
    seat.with(move |compositor| compositor.adopt_xwayland(wayland, wm))
        .unwrap();
    let xwayland = Client::from_stream(xwayland);
    let active = server.atom("_NET_ACTIVE_WINDOW");
    server.wait_for("the window manager's start", |seen| {
        *seen
            == Seen::ChangeProperty {
                window: ROOT,
                property: active,
            }
    });
    (server, xwayland)
}

fn draw(client: &mut Client, surface: &WlSurface, width: i32, height: i32, bgra: [u8; 4]) {
    let buffer = client.buffer(width, height, bgra);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, width, height);
    surface.commit();
    client.roundtrip();
}

/// A configure's x, y, width and height, each when set.
type Configured = (Option<i32>, Option<i32>, Option<u32>, Option<u32>);

fn configured(seen: &Seen, of: u32) -> Option<Configured> {
    match seen {
        Seen::ConfigureWindow {
            window,
            x,
            y,
            width,
            height,
            ..
        } if *window == of => Some((*x, *y, *width, *height)),
        _ => None,
    }
}

fn side(value: u32) -> i32 {
    i32::try_from(value).unwrap()
}

/// A property's 32-bit values.
fn longs(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_ne_bytes(*bytes))
        .collect()
}

#[test]
fn an_x11_window_shows_framed_with_its_pixels_and_the_keyboard() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    let (_surface, info) = x11.open(window, "Terminal", true);
    assert_eq!(info.app_id, "XTerm");
    assert!(info.focused);

    let server = &x11.server;
    assert!(server.seen().contains(&Seen::EventMask {
        window,
        mask: PROPERTY_CHANGE
    }));
    let state = server.property(window, "WM_STATE").unwrap();
    assert_eq!(longs(&state.data), [1, 0], "ICCCM's normal state");
    let client = (
        Some(info.x),
        Some(info.y + TITLEBAR_HEIGHT),
        Some(info.width),
        Some(info.height - TITLEBAR_HEIGHT.unsigned_abs()),
    );
    server.wait_for("the frame's client area", |seen| {
        configured(seen, window) == Some(client)
    });
    server.wait_for("the keyboard", |seen| *seen == Seen::SetInputFocus(window));
    eventually("the active window", || {
        server
            .property(ROOT, "_NET_ACTIVE_WINDOW")
            .is_some_and(|active| longs(&active.data) == [window])
    });
    let net_state = server.property(window, "_NET_WM_STATE").unwrap();
    assert!(net_state.data.is_empty(), "neither maximized nor hidden");

    // The shell draws the X11 window's pixels below its own titlebar.
    assert_eq!(
        x11.seat.pixel(info.x + 20, info.y + TITLEBAR_HEIGHT + 20),
        SHOWN_RED
    );
    assert_ne!(x11.seat.pixel(info.x + 20, info.y + 10), SHOWN_RED);
}

#[test]
fn a_window_named_before_its_surface_exists_shows_once_drawn() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    x11.server
        .set_property(window, "_NET_WM_NAME", "UTF8_STRING", 8, "Café".as_bytes());
    x11.server.create(window, (0, 0, 300, 200), false);
    x11.server.map_request(window);
    // Xwayland names the surface before the compositor reads its creation:
    // the request is still in the client's buffer.
    let qh = x11.xwayland.queue.handle();
    let surface = x11.xwayland.compositor.create_surface(&qh, ());
    x11.name(window, &surface);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());

    draw(&mut x11.xwayland, &surface, 300, 200, RED);
    let info = x11.shown("Café");
    assert_eq!(
        x11.seat.pixel(info.x + 20, info.y + TITLEBAR_HEIGHT + 20),
        SHOWN_RED
    );
}

#[test]
fn a_mapped_window_waits_for_pixels_and_a_name_waits_for_the_map() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    x11.server
        .set_property(window, "WM_NAME", "STRING", 8, b"Editor");
    x11.server.create(window, (0, 0, 300, 200), false);
    // Named and drawn, but not mapped yet.
    let surface = x11.surface(300, 200, RED);
    x11.name(window, &surface);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());
    x11.server.map_request(window);
    x11.shown("Editor");
}

#[test]
fn a_title_change_retitles_the_frame() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    x11.open(window, "Terminal", false);
    // `WM_NAME` in Latin-1.
    x11.server
        .set_property(window, "WM_NAME", "STRING", 8, b"caf\xe9");
    x11.server.property_notify(window, "WM_NAME");
    x11.shown("café");
    // `_NET_WM_NAME` wins over it.
    x11.server.set_property(
        window,
        "_NET_WM_NAME",
        "UTF8_STRING",
        8,
        "~/src — vim".as_bytes(),
    );
    x11.server.property_notify(window, "_NET_WM_NAME");
    x11.shown("~/src — vim");
}

#[test]
fn the_shell_sizes_and_places_x11_windows() {
    let mut x11 = X11::start();
    // Before it shows, a window gets what it asks.
    let early = 0x0040_0009;
    x11.server.create(early, (5, 6, 100, 100), false);
    x11.server.configure_request(early, 640, 480);
    x11.server.wait_for("the early configure", |seen| {
        configured(seen, early) == Some((Some(5), Some(6), Some(640), Some(480)))
    });

    let window = 0x0040_0001;
    let (_surface, info) = x11.open(window, "Terminal", false);
    let server = &x11.server;
    let top = info.y + TITLEBAR_HEIGHT;

    // Shown, it gets the size it asks, where the shell put it.
    server.clear();
    server.configure_request(window, 500, 350);
    server.wait_for("the new size", |seen| {
        configured(seen, window) == Some((Some(info.x), Some(top), Some(500), Some(350)))
    });
    // A size larger than the screen is held to it.
    server.clear();
    server.configure_request(window, 30_000, 30_000);
    let held = server.wait_for("the held size", |seen| {
        matches!(configured(seen, window), Some((_, _, Some(_), Some(_))))
    });
    let Some((_, _, Some(width), Some(height))) = configured(&held, window) else {
        panic!("no size");
    };
    assert!(width <= 1280 && height <= 800, "{width}x{height}");
    // A request that changes nothing hears so in a synthetic notify.
    server.clear();
    server.configure_request(
        window,
        u16::try_from(width).unwrap(),
        u16::try_from(height).unwrap(),
    );
    let notify = server.wait_for(
        "the synthetic notify",
        |seen| matches!(seen, Seen::SendEvent { destination, .. } if *destination == window),
    );
    let Seen::SendEvent { event, mask, .. } = notify else {
        unreachable!()
    };
    assert_eq!(event[0], 22, "a ConfigureNotify");
    assert_eq!(mask, 0x0002_0000, "StructureNotifyMask");

    // Dragging the titlebar moves it.
    let info = x11
        .seat
        .windows()
        .into_iter()
        .find(|shown| shown.title == "Terminal")
        .unwrap();
    server.clear();
    let (from_x, from_y) = (info.x + 60, info.y + 10);
    let (x, y) = (
        u16::try_from(from_x).unwrap(),
        u16::try_from(from_y).unwrap(),
    );
    let button = MouseButton::Left;
    x11.seat.input(InputEvent::PointerDown { x, y, button });
    x11.seat.input(InputEvent::PointerMove {
        x: x + 40,
        y: y + 30,
    });
    x11.seat.input(InputEvent::PointerUp {
        x: x + 40,
        y: y + 30,
        button,
    });
    let moved = x11
        .seat
        .windows()
        .into_iter()
        .find(|shown| shown.title == "Terminal")
        .unwrap();
    assert_eq!((moved.x, moved.y), (info.x + 40, info.y + 30));
    server.wait_for("the move", |seen| {
        matches!(configured(seen, window), Some((Some(x), Some(y), _, _))
            if x == moved.x && y == moved.y + TITLEBAR_HEIGHT)
    });

    // The app asks to be maximized.
    server.clear();
    server.client_message(
        window,
        "_NET_WM_STATE",
        [
            1,
            server.atom("_NET_WM_STATE_MAXIMIZED_VERT"),
            server.atom("_NET_WM_STATE_MAXIMIZED_HORZ"),
            0,
            0,
        ],
        false,
    );
    server.wait_for("the maximized size", |seen| {
        matches!(configured(seen, window), Some((_, _, Some(1280), _)))
    });
    let maximized = [
        server.atom("_NET_WM_STATE_MAXIMIZED_VERT"),
        server.atom("_NET_WM_STATE_MAXIMIZED_HORZ"),
    ];
    eventually("the maximized state", || {
        server
            .property(window, "_NET_WM_STATE")
            .is_some_and(|state| longs(&state.data) == maximized)
    });
}

#[test]
fn focusing_an_x11_window_gives_it_the_keyboard_and_raises_it() {
    let mut x11 = X11::start();
    let (first, second) = (0x0040_0001, 0x0040_0002);
    let (_a, info) = x11.open(first, "First", false);
    let (_b, _) = x11.open(second, "Second", false);
    let server = &x11.server;
    server.wait_for("the second's keyboard", |seen| {
        *seen == Seen::SetInputFocus(second)
    });
    server.clear();

    let id = info.id.clone();
    assert!(
        x11.seat
            .with(move |compositor| compositor.focus_window(&id))
    );
    server.wait_for("the keyboard", |seen| *seen == Seen::SetInputFocus(first));
    server.wait_for("the raise", |seen| {
        matches!(seen, Seen::ConfigureWindow { window, above: true, .. } if *window == first)
    });
    eventually("the active window", || {
        server
            .property(ROOT, "_NET_ACTIVE_WINDOW")
            .is_some_and(|active| longs(&active.data) == [first])
    });
    assert_eq!(server.focus(), first);
}

#[test]
fn closing_asks_an_app_that_listens_and_destroys_one_that_doesnt() {
    let mut x11 = X11::start();
    let (polite, plain) = (0x0040_0001, 0x0040_0002);
    x11.open(polite, "Polite", true);
    let (_surface, info) = x11.open(plain, "Plain", false);

    // The close button, the titlebar's rightmost, destroys the window
    // that doesn't take `WM_DELETE_WINDOW`.
    x11.seat.click(info.x + side(info.width) - 10, info.y + 10);
    x11.server
        .wait_for("the destroy", |seen| *seen == Seen::DestroyWindow(plain));
    eventually("the window leaves", || {
        x11.seat
            .windows()
            .iter()
            .all(|shown| shown.title != "Plain")
    });

    // Alt+F4 on the polite one asks it.
    let polite_info = x11.shown("Polite");
    assert!(polite_info.focused, "the next window has the keyboard");
    assert!(x11.seat.with(|compositor| compositor.press_chord("Alt+F4")));
    let asked = x11.server.wait_for(
        "the delete message",
        |seen| matches!(seen, Seen::SendEvent { destination, .. } if *destination == polite),
    );
    let Seen::SendEvent { event, mask, .. } = asked else {
        unreachable!()
    };
    assert_eq!(event[0], 33, "a ClientMessage");
    assert_eq!(mask, 0);
    let data = longs(&event[12..20]);
    assert_eq!(data[0], x11.server.atom("WM_DELETE_WINDOW"));
    assert_eq!(
        u32::from_ne_bytes(event[8..12].try_into().unwrap()),
        x11.server.atom("WM_PROTOCOLS")
    );
    assert!(!x11.server.seen().contains(&Seen::DestroyWindow(polite)));
    // It stays until the app closes it.
    x11.shown("Polite");
}

#[test]
fn unmapped_windows_hide_and_destroyed_ones_leave() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    x11.open(window, "Terminal", false);
    x11.server.unmap(window);
    eventually("the window hides", || x11.seat.windows().is_empty());
    x11.server.map_request(window);
    x11.shown("Terminal");
    x11.server.destroy(window);
    eventually("the window leaves", || x11.seat.windows().is_empty());
    // A surface named for a window that is gone shows nothing.
    let surface = x11.surface(100, 100, RED);
    x11.name(window, &surface);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());
}

#[test]
fn override_redirect_and_menu_windows_are_unframed_overlays() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    let (_main, info) = x11.open(window, "Editor", false);

    let popup = 0x0040_0010;
    x11.server.create(popup, (600, 500, 120, 80), true);
    x11.server.map(popup);
    let surface = x11.surface(120, 80, GREEN);
    x11.name(popup, &surface);
    eventually("the popup shows", || x11.seat.pixel(610, 510) == GREEN);
    let windows = x11.seat.windows();
    assert_eq!(windows.len(), 1, "an overlay isn't a window: {windows:?}");
    assert_eq!(windows[0].title, "Editor");
    assert!(windows[0].focused, "an overlay never takes the keyboard");

    // It takes the pointer.
    x11.seat.input(InputEvent::PointerMove { x: 650, y: 540 });
    x11.xwayland.roundtrip();
    assert!(
        x11.xwayland
            .app
            .pointer
            .iter()
            .any(|event| matches!(event, PointerEvent::Enter(x, y) if (*x, *y) == (50.0, 40.0))),
        "{:?}",
        x11.xwayland.app.pointer
    );

    // It moves itself.
    x11.server.move_to(popup, (200, 150, 120, 80));
    eventually("the popup moves", || x11.seat.pixel(210, 160) == GREEN);
    assert_ne!(x11.seat.pixel(610, 510), GREEN);

    // A managed window of a menu's type is one too.
    let menu = 0x0040_0011;
    x11.server.set_atoms(
        menu,
        "_NET_WM_WINDOW_TYPE",
        &["_NET_WM_WINDOW_TYPE_DROPDOWN_MENU"],
    );
    x11.server.create(menu, (900, 100, 50, 50), false);
    x11.server.map_request(menu);
    let menu_surface = x11.surface(50, 50, GREEN);
    x11.name(menu, &menu_surface);
    eventually("the menu shows", || x11.seat.pixel(920, 120) == GREEN);
    assert_eq!(x11.seat.windows().len(), 1);

    x11.server.destroy(popup);
    eventually("the popup leaves", || x11.seat.pixel(210, 160) != GREEN);
    assert_eq!(x11.seat.windows()[0].id, info.id);

    // Its type is read again at each map: no longer a menu, it comes back
    // a window.
    x11.server.unmap(menu);
    eventually("the menu hides", || x11.seat.pixel(920, 120) != GREEN);
    x11.server
        .set_atoms(menu, "_NET_WM_WINDOW_TYPE", &["_NET_WM_WINDOW_TYPE_NORMAL"]);
    x11.server.map_request(menu);
    eventually("the menu is a window", || x11.seat.windows().len() == 2);
}

/// Drags `window` by its titlebar by `by`.
fn drag_titlebar(seat: &Seat, window: &WindowInfo, by: (u16, u16)) {
    let (x, y) = (
        u16::try_from(window.x + 60).unwrap(),
        u16::try_from(window.y + 10).unwrap(),
    );
    let (to_x, to_y) = (x + by.0, y + by.1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
}

/// Waits until the desktop's only window is `wanted`, and says so.
fn only_window(x11: &X11, what: &str, wanted: impl Fn(&WindowInfo) -> bool) -> WindowInfo {
    let mut found = None;
    eventually(what, || {
        found = match x11.seat.windows().as_slice() {
            [window] if wanted(window) => Some(window.clone()),
            _ => None,
        };
        found.is_some()
    });
    found.unwrap()
}

#[test]
fn a_framed_x11_window_keeps_its_frame_and_state_between_buffers_and_surfaces() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    let (surface, info) = x11.open(window, "Terminal", false);

    // Sized by its app, then moved by its titlebar.
    x11.server.configure_request(window, 500, 350);
    let sized = only_window(&x11, "the new size", |shown| {
        shown.height == 350 + TITLEBAR_HEIGHT.unsigned_abs()
    });
    drag_titlebar(&x11.seat, &sized, (40, 30));
    let placed = only_window(&x11, "the move", |shown| {
        (shown.x, shown.y) == (sized.x + 40, sized.y + 30)
    });
    assert_eq!(placed.id, info.id);
    let inside = |shown: &WindowInfo| (shown.x + 20, shown.y + TITLEBAR_HEIGHT + 20);
    let (cx, cy) = inside(&placed);

    // Its buffer taken away, it keeps its frame, without the old pixels,
    // and draws again into it.
    surface.attach(None, 0, 0);
    surface.commit();
    x11.xwayland.roundtrip();
    eventually("the old pixels go", || x11.seat.pixel(cx, cy) != SHOWN_RED);
    assert_eq!(x11.seat.windows(), std::slice::from_ref(&placed));
    draw(&mut x11.xwayland, &surface, 500, 350, GREEN);
    eventually("it draws again", || x11.seat.pixel(cx, cy) == GREEN);
    assert_eq!(x11.seat.windows(), std::slice::from_ref(&placed));

    // Maximized, then Xwayland replaces its surface.
    let maximize = [
        1,
        x11.server.atom("_NET_WM_STATE_MAXIMIZED_VERT"),
        x11.server.atom("_NET_WM_STATE_MAXIMIZED_HORZ"),
        0,
        0,
    ];
    x11.server
        .client_message(window, "_NET_WM_STATE", maximize, false);
    let maximized = only_window(&x11, "the maximized frame", |shown| {
        shown.width == 1280 && shown.id == info.id
    });
    let (cx, cy) = inside(&maximized);
    eventually("it draws maximized", || x11.seat.pixel(cx, cy) == GREEN);
    surface.destroy();
    x11.xwayland.roundtrip();
    eventually("the dead surface's pixels go", || {
        x11.seat.pixel(cx, cy) != GREEN
    });
    assert_eq!(x11.seat.windows(), std::slice::from_ref(&maximized));
    let replacement = x11.surface(400, 300, RED);
    x11.name(window, &replacement);
    eventually("the new surface draws in the same frame", || {
        x11.seat.pixel(cx, cy) == SHOWN_RED
    });
    assert_eq!(x11.seat.windows(), std::slice::from_ref(&maximized));
    // The new surface has the keyboard.
    x11.xwayland.app.keys.clear();
    assert_eq!(
        x11.seat.with(|compositor| compositor.type_text("a")),
        Ok(())
    );
    x11.xwayland.roundtrip();
    assert_eq!(x11.xwayland.app.keys, [(30, true), (30, false)]);
    // And the X server still hears it is maximized, from the same frame.
    let maximized_state = [maximize[1], maximize[2]];
    assert!(
        x11.server
            .property(window, "_NET_WM_STATE")
            .is_some_and(|state| longs(&state.data) == maximized_state)
    );

    // Minimized, it stays minimized between buffers.
    x11.seat.click(
        maximized.x + side(maximized.width) - 2 * TITLEBAR_BUTTON - TITLEBAR_BUTTON / 2,
        maximized.y + 10,
    );
    let minimized = only_window(&x11, "the minimized window", |shown| shown.minimized);
    replacement.attach(None, 0, 0);
    replacement.commit();
    x11.xwayland.roundtrip();
    draw(&mut x11.xwayland, &replacement, 400, 300, RED);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), std::slice::from_ref(&minimized));
    assert_eq!(minimized.id, info.id);

    // Brought back, it shows its last pixels where it was.
    let id = info.id.clone();
    assert!(
        x11.seat
            .with(move |compositor| compositor.focus_window(&id))
    );
    eventually("it shows again", || x11.seat.pixel(cx, cy) == SHOWN_RED);
    let restored = only_window(&x11, "the restored window", |shown| !shown.minimized);
    assert_eq!(
        (
            restored.id,
            restored.x,
            restored.y,
            restored.width,
            restored.height
        ),
        (
            maximized.id,
            maximized.x,
            maximized.y,
            maximized.width,
            maximized.height
        )
    );
}

#[test]
fn an_overlay_without_pixels_or_a_surface_hides_until_it_draws_again() {
    let mut x11 = X11::start();
    let popup = 0x0040_0010;
    x11.server.create(popup, (600, 500, 120, 80), true);
    x11.server.map(popup);
    let overlay = x11.surface(120, 80, GREEN);
    x11.name(popup, &overlay);
    eventually("the popup shows", || x11.seat.pixel(610, 510) == GREEN);
    let takes_the_pointer = |x11: &mut X11| {
        x11.xwayland.app.pointer.clear();
        x11.seat.input(InputEvent::PointerMove { x: 1000, y: 100 });
        x11.seat.input(InputEvent::PointerMove { x: 650, y: 540 });
        x11.xwayland.roundtrip();
        x11.xwayland
            .app
            .pointer
            .iter()
            .any(|event| matches!(event, PointerEvent::Enter(x, y) if (*x, *y) == (50.0, 40.0)))
    };
    assert!(takes_the_pointer(&mut x11));

    // Its buffer taken away, it hides, and nothing unseen takes the
    // pointer.
    overlay.attach(None, 0, 0);
    overlay.commit();
    x11.xwayland.roundtrip();
    eventually("the popup hides", || x11.seat.pixel(610, 510) != GREEN);
    assert!(!takes_the_pointer(&mut x11));
    draw(&mut x11.xwayland, &overlay, 120, 80, GREEN);
    eventually("the popup shows again", || {
        x11.seat.pixel(610, 510) == GREEN
    });
    assert!(takes_the_pointer(&mut x11));

    // Its surface destroyed, it hides until a new one draws, where it was.
    overlay.destroy();
    x11.xwayland.roundtrip();
    eventually("the popup hides", || x11.seat.pixel(610, 510) != GREEN);
    assert!(!takes_the_pointer(&mut x11));
    let replacement = x11.surface(120, 80, GREEN);
    x11.name(popup, &replacement);
    eventually("the popup shows on its new surface", || {
        x11.seat.pixel(610, 510) == GREEN
    });
    assert!(takes_the_pointer(&mut x11));
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());
}

#[test]
fn the_window_manager_redirects_windows_before_it_claims_wm_s0() {
    let x11 = X11::start();
    let server = &x11.server;
    let wm_s0 = server.atom("WM_S0");
    let owned = server.wait_for(
        "WM_S0",
        |seen| matches!(seen, Seen::SetSelectionOwner { selection, .. } if *selection == wm_s0),
    );
    let seen = server.seen();
    let Some(Seen::CreateWindow { window: check, .. }) = seen
        .iter()
        .find(|seen| matches!(seen, Seen::CreateWindow { parent: ROOT, .. }))
    else {
        panic!("no check window: {seen:?}");
    };
    assert_eq!(
        owned,
        Seen::SetSelectionOwner {
            owner: *check,
            selection: wm_s0
        }
    );
    let at = |wanted: &Seen| {
        seen.iter()
            .position(|seen| seen == wanted)
            .unwrap_or_else(|| panic!("never sent {wanted:?}: {seen:?}"))
    };
    let root_property = |name: &str| Seen::ChangeProperty {
        window: ROOT,
        property: server.atom(name),
    };
    let order = [
        at(&Seen::EventMask {
            window: ROOT,
            mask: SUBSTRUCTURE,
        }),
        at(&Seen::RedirectSubwindows {
            window: ROOT,
            manual: true,
        }),
        // `XFixes`' `ClientDisconnectFlags::TERMINATE`.
        at(&Seen::ClientDisconnectMode(1)),
        at(&root_property("_NET_SUPPORTING_WM_CHECK")),
        at(&root_property("_NET_SUPPORTED")),
        at(&owned),
    ];
    assert!(order.is_sorted(), "{order:?} in {seen:?}");
}

/// The window manager's connection on `ours`, to a server at its other
/// end.
fn wm_connection(ours: UnixStream) -> RustConnection<WmStream> {
    let (stream, _) = DefaultStream::from_unix_stream(ours).unwrap();
    let setup = Setup {
        resource_id_base: 0x0020_0000,
        resource_id_mask: 0x001f_ffff,
        ..Setup::default()
    };
    RustConnection::for_connected_stream(WmStream::new(stream), setup).unwrap()
}

fn timed_out(error: &ConnectionError) -> bool {
    matches!(error, ConnectionError::IoError(error) if error.kind() == ErrorKind::TimedOut)
}

#[test]
fn an_x_server_dripping_a_reply_is_given_up_on_within_the_turn() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let conn = wm_connection(ours);
    let turn = Duration::from_millis(300);
    conn.stream().deadline.set(Instant::now() + turn);
    let started = Instant::now();
    let cookie = conn.get_input_focus().unwrap();
    // A byte at a time, each well within a wait but all far past the turn.
    let server = thread::spawn(move || {
        let mut request = [0; 4];
        theirs.read_exact(&mut request).unwrap();
        let mut reply = [0_u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&1_u16.to_ne_bytes());
        for byte in reply {
            thread::sleep(Duration::from_millis(100));
            if theirs.write_all(&[byte]).is_err() {
                return;
            }
        }
    });
    let Err(ReplyError::ConnectionError(error)) = cookie.reply() else {
        panic!("the dripped reply was waited for");
    };
    assert!(timed_out(&error), "{error:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    drop(conn);
    server.join().unwrap();
}

#[test]
fn an_x_server_flooding_its_window_manager_is_given_up_on() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let conn = wm_connection(ours);
    // Time enough: only the flood ends the turn.
    conn.stream()
        .deadline
        .set(Instant::now() + Duration::from_secs(60));
    let server = thread::spawn(move || {
        // `KeyPress` events, past what one turn reads.
        let mut event = [0_u8; 32];
        event[0] = 2;
        let chunk: Vec<u8> = event.repeat(1024);
        for _ in 0..=MAX_READ_BYTES_PER_TURN / chunk.len() {
            if theirs.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + WAIT;
    let error = loop {
        match conn.poll_for_event() {
            Ok(Some(_)) => {}
            Ok(None) => {
                assert!(Instant::now() < deadline, "the flood was read to the end");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => break error,
        }
    };
    assert!(timed_out(&error), "{error:?}");
    drop(conn);
    server.join().unwrap();
}

#[test]
fn only_xwayland_names_the_surfaces_of_x11_windows() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    x11.server
        .set_property(window, "WM_NAME", "STRING", 8, b"Terminal");
    x11.server.create(window, (0, 0, 300, 200), false);
    x11.server.map_request(window);
    x11.server
        .wait_for("the map", |seen| *seen == Seen::MapWindow(window));

    // Another app's drawn surface can't be taken. Its id is one that
    // Xwayland's client doesn't give a surface here, so nothing of
    // Xwayland's can pair with it by chance.
    let mut other = Client::connect(&x11.seat.socket);
    let qh = other.queue.handle();
    let _spare: Vec<WlSurface> = (0..8)
        .map(|_| other.compositor.create_surface(&qh, ()))
        .collect();
    let theirs = other.compositor.create_surface(&qh, ());
    draw(&mut other, &theirs, 300, 200, RED);
    x11.name(window, &theirs);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());

    // Nor can an X11 app name Xwayland's through `SendEvent`.
    let ours = x11.surface(300, 200, RED);
    let id = ours.id().protocol_id();
    assert_ne!(id, theirs.id().protocol_id());
    x11.server
        .client_message(window, "WL_SURFACE_ID", [id, 0, 0, 0, 0], true);
    x11.server.sync();
    assert_eq!(x11.seat.windows(), Vec::<WindowInfo>::new());

    // The X server itself can.
    x11.name(window, &ours);
    x11.shown("Terminal");
    other.roundtrip();
}

#[test]
fn an_app_with_too_many_windows_isnt_tracked_past_the_cap() {
    let x11 = X11::start();
    let count = u32::try_from(MAX_X11_WINDOWS).unwrap() + 1;
    for window in 0..count {
        x11.server
            .create(0x0040_0000 + window, (0, 0, 10, 10), false);
    }
    x11.server.sync();
    let watched = x11
        .server
        .seen()
        .iter()
        .filter(|seen| {
            matches!(
                seen,
                Seen::EventMask {
                    mask: PROPERTY_CHANGE,
                    ..
                }
            )
        })
        .count();
    assert_eq!(watched, MAX_X11_WINDOWS);
}

#[test]
fn a_crashed_x_server_takes_its_windows_and_the_next_one_serves_again() {
    let mut x11 = X11::start();
    x11.open(0x0040_0001, "Terminal", false);
    x11.server.crash();
    eventually("the windows leave", || x11.seat.windows().is_empty());
    // Xwayland's Wayland connection is closed with it.
    assert!(x11.xwayland.queue.roundtrip(&mut x11.xwayland.app).is_err());

    let (server, xwayland) = adopt(&x11.seat);
    x11.server = server;
    x11.xwayland = xwayland;
    x11.open(0x0040_0001, "Again", false);
}

#[test]
fn a_closed_wayland_connection_stops_the_x_server() {
    let mut x11 = X11::start();
    x11.open(0x0040_0001, "Terminal", false);
    // Xwayland closes its Wayland connection as it exits.
    let X11 {
        seat,
        server,
        xwayland,
    } = x11;
    drop(xwayland);
    eventually("the windows leave", || seat.windows().is_empty());
    drop(server);
}

#[test]
fn retained_x11_frames_count_toward_the_desktop_window_limit() {
    let mut x11 = X11::start();
    // Borderless draws only the focused window so filling all 256 slots stays
    // fast in debug builds.
    x11.seat.with(|compositor| {
        compositor.set_theme(Theme::Config(Box::new(hotseat_proto::ThemeConfig {
            chrome: Some(hotseat_proto::WindowChrome::Borderless),
            ..Default::default()
        })));
    });
    // Open one framed X11 window and destroy its Wayland surface so its
    // frame stays retained without an entry in `State::windows`.
    let (retained, retained_info) = x11.open(0x0040_0001, "Retained", false);
    retained.destroy();
    x11.xwayland.roundtrip();
    assert_eq!(x11.seat.windows().len(), 1);

    // Fill the remaining 255 desktop slots with Wayland toplevels.
    let mut wl = Client::connect(&x11.seat.socket);
    let qh = wl.queue.handle();
    let mut held = Vec::with_capacity(255);
    for _ in 0..255 {
        let surface = wl.compositor.create_surface(&qh, ());
        let xdg = wl.wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        surface.commit();
        held.push((surface, xdg, toplevel));
    }
    wl.roundtrip();
    assert_eq!(x11.seat.windows().len(), 256);

    // Opening window #257 from another Wayland client must be refused even
    // though the retained X11 frame currently has no surface attached.
    let mut wl2 = Client::connect(&x11.seat.socket);
    let qh2 = wl2.queue.handle();
    let extra_surface = wl2.compositor.create_surface(&qh2, ());
    let extra_xdg = wl2.wm_base.get_xdg_surface(&extra_surface, &qh2, ());
    let _extra_toplevel = extra_xdg.get_toplevel(&qh2, ());
    extra_surface.commit();
    assert!(
        wl2.queue.roundtrip(&mut wl2.app).is_err(),
        "window #257 should be refused with no_memory"
    );
    assert_eq!(x11.seat.windows().len(), 256);

    // Opening a new X11 window at 256 windows is also refused by `x11.rs`.
    let extra_x11 = 0x0040_0002;
    x11.server.create(extra_x11, (0, 0, 64, 64), false);
    x11.server.map_request(extra_x11);
    x11.server
        .wait_for("the extra X11 window gets mapped on X", |seen| {
            *seen == Seen::MapWindow(extra_x11)
        });
    let extra_x11_surface = x11.surface(64, 64, GREEN);
    x11.name(extra_x11, &extra_x11_surface);

    // Re-attaching a new surface to the retained X11 frame still succeeds at
    // 256 windows and draws its pixels when focused; because `replacement`'s
    // `WL_SURFACE_ID` is queued after `extra_x11`'s on the same X11 socket,
    // seeing it drawn also proves `extra_x11` was already processed and
    // rejected at the cap.
    let id = retained_info.id.clone();
    x11.seat.with(move |compositor| {
        assert!(compositor.focus_window(&id));
    });
    assert_ne!(x11.seat.pixel(10, 10), GREEN);
    let replacement = x11.surface(1280, 800, GREEN);
    x11.name(0x0040_0001, &replacement);
    eventually(
        "the retained X11 window draws its replacement surface",
        || x11.seat.pixel(10, 10) == GREEN,
    );
    assert_eq!(x11.seat.windows().len(), 256);
    drop(held);
}

#[test]
fn a_window_whose_motif_hints_drop_the_decorations_shows_unframed() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    let hints: Vec<u8> = [2_u32, 0, 0, 0, 0]
        .iter()
        .flat_map(|long| long.to_ne_bytes())
        .collect();
    x11.server
        .set_property(window, "_MOTIF_WM_HINTS", "_MOTIF_WM_HINTS", 32, &hints);
    let (_surface, info) = x11.open(window, "Frameless", false);

    // Its client area is the whole frame, its own pixels where a titlebar
    // would be.
    let whole = (
        Some(info.x),
        Some(info.y),
        Some(info.width),
        Some(info.height),
    );
    x11.server.wait_for("the whole frame", |seen| {
        configured(seen, window) == Some(whole)
    });
    eventually("its pixels at the top", || {
        x11.seat.pixel(info.x + 20, info.y + 5) == SHOWN_RED
    });
}

#[test]
fn an_x11_window_goes_fullscreen_and_back_when_it_asks() {
    let mut x11 = X11::start();
    let window = 0x0040_0001;
    let (_surface, info) = x11.open(window, "Player", false);
    let fullscreen = x11.server.atom("_NET_WM_STATE_FULLSCREEN");

    x11.server
        .client_message(window, "_NET_WM_STATE", [1, fullscreen, 0, 0, 0], false);
    let whole = only_window(&x11, "the whole screen", |shown| {
        (shown.x, shown.y, shown.width, shown.height) == (0, 0, 1280, 800)
    });
    assert_eq!(whole.id, info.id);
    x11.server
        .wait_for("the screen as its client area", |seen| {
            configured(seen, window) == Some((Some(0), Some(0), Some(1280), Some(800)))
        });
    eventually("the fullscreen state", || {
        x11.server
            .property(window, "_NET_WM_STATE")
            .is_some_and(|state| longs(&state.data) == [fullscreen])
    });

    x11.server
        .client_message(window, "_NET_WM_STATE", [0, fullscreen, 0, 0, 0], false);
    let back = only_window(&x11, "the old frame", |shown| {
        (shown.x, shown.y, shown.width, shown.height) == (info.x, info.y, info.width, info.height)
    });
    assert_eq!(back.id, info.id);
    eventually("the state cleared", || {
        x11.server
            .property(window, "_NET_WM_STATE")
            .is_some_and(|state| state.data.is_empty())
    });
}

#[test]
fn motif_hints_drop_the_frame_only_when_they_set_no_decorations() {
    assert!(super::motif_decorated(&[]));
    assert!(super::motif_decorated(&[2]), "too short to say");
    assert!(
        super::motif_decorated(&[0, 0, 0, 0, 0]),
        "decorations unset"
    );
    assert!(super::motif_decorated(&[2, 0, 1, 0, 0]));
    assert!(!super::motif_decorated(&[2, 0, 0, 0, 0]));
    assert!(!super::motif_decorated(&[3, 1, 0]));
}

/// `_NET_WM_ICON`'s longs for a `side`-square icon of one `argb`.
fn net_icon(side: u32, argb: u32) -> Vec<u32> {
    let count = usize::try_from(side * side).unwrap();
    let mut longs = vec![side, side];
    longs.extend(std::iter::repeat_n(argb, count));
    longs
}

#[test]
fn net_wm_icon_picks_the_icon_nearest_above_48_and_skips_bad_ones() {
    let red = 0xffff_0000;
    let blue = 0xff00_00ff;
    let half_white = 0x80ff_ffff;
    let first = |icon: &Pixmap| icon.pixel(0, 0).unwrap();

    let mut longs = net_icon(16, red);
    longs.extend(net_icon(64, blue));
    longs.extend(net_icon(32, red));
    let icon = super::net_wm_icon(&longs).unwrap();
    assert_eq!((icon.width(), icon.height()), (64, 64));
    let pixel = first(&icon);
    assert_eq!(
        (pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()),
        (0, 0, 255, 255)
    );

    // Only smaller ones: the largest, its colour premultiplied.
    let mut longs = net_icon(16, red);
    longs.extend(net_icon(24, half_white));
    let icon = super::net_wm_icon(&longs).unwrap();
    assert_eq!(icon.width(), 24);
    let pixel = first(&icon);
    assert_eq!((pixel.red(), pixel.alpha()), (128, 128));

    // Larger than any read is passed over.
    let mut longs = net_icon(300, red);
    longs.extend(net_icon(16, blue));
    assert_eq!(super::net_wm_icon(&longs).unwrap().width(), 16);
    assert!(super::net_wm_icon(&net_icon(300, red)).is_none());

    // An icon claiming more pixels than follow ends the list there.
    let mut longs = net_icon(16, red);
    longs.extend([64, 64, blue]);
    assert_eq!(super::net_wm_icon(&longs).unwrap().width(), 16);
    let mut longs = net_icon(16, red);
    longs.extend([u32::MAX, u32::MAX, blue]);
    assert_eq!(super::net_wm_icon(&longs).unwrap().width(), 16);

    // Empty, zero-sized, truncated or headerless: no icon.
    assert!(super::net_wm_icon(&[]).is_none());
    assert!(super::net_wm_icon(&[16]).is_none());
    assert!(super::net_wm_icon(&[0, 16]).is_none());
    assert!(super::net_wm_icon(&[2, 2, red]).is_none());
}
