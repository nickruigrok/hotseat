//! A real Wayland app against the compositor: windows, pixels, input,
//! decorations and the clipboard, over the compositor's socket.

use std::io::{ErrorKind, Read, Write};
use std::ops::ControlFlow;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use hotseat_guest::encoder::EncoderPipeline;
use hotseat_guest::shell::wm::TITLEBAR_HEIGHT;
use hotseat_guest::wayland::{Compositor, CompositorError, Desktop};
use hotseat_proto::CursorImage;
use hotseat_proto::{
    ActionData, GuestMessage, InputEvent, MouseButton, SeatMode, StreamFrame, Theme, Viewport,
    WindowInfo,
};
use wayland_client::protocol::{wl_data_device_manager, wl_shm, wl_subcompositor};
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use wayland_protocols::xdg::shell::client::{xdg_positioner, xdg_surface, xdg_toplevel};

use crate::app::{
    Client, PointerEvent, decode_webp, open_red_toplevel, open_red_window, pixel, shm_file,
};

type Job = Box<dyn FnOnce(&mut Compositor) + Send>;

/// The compositor on its own thread, driven by closures.
struct Seat {
    jobs: Option<Sender<Job>>,
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
    socket: PathBuf,
    stream: Receiver<StreamFrame>,
    messages: Receiver<GuestMessage>,
}

impl Seat {
    fn start(viewport: Viewport) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "hotseat-wl-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (jobs, jobs_in) = unbounded::<Job>();
        let (wake, wake_in) = UnixStream::pair().expect("wake pair");
        let (messages_out, messages) = unbounded();
        let (ready, ready_in) = bounded(1);
        let (pipeline, stream) = EncoderPipeline::spawn(Instant::now()).expect("encoder");
        let path = socket.clone();
        let thread = thread::spawn(move || {
            let mut compositor = Compositor::new(
                &path,
                Desktop {
                    viewport,
                    theme: Theme::default(),
                    mode: SeatMode::Agent,
                },
                Arc::new(pipeline),
                Box::new(move |message| {
                    let _ = messages_out.send(message);
                }),
                Box::new(|_| Ok(())),
            )
            .expect("compositor");
            ready.send(()).expect("ready");
            compositor
                .run(&jobs_in, &wake_in, |compositor, job: Job| {
                    job(compositor);
                    ControlFlow::Continue(())
                })
                .expect("runs");
        });
        ready_in.recv().expect("compositor started");
        Self {
            jobs: Some(jobs),
            wake,
            thread: Some(thread),
            socket,
            stream,
            messages,
        }
    }

    /// Runs `job` on the compositor thread and returns what it returns.
    fn with<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Compositor) -> T + Send + 'static,
    ) -> T {
        let (done, result) = bounded(1);
        self.jobs
            .as_ref()
            .expect("running")
            .send(Box::new(move |compositor| {
                let _ = done.send(job(compositor));
            }))
            .expect("compositor alive");
        (&self.wake).write_all(&[1]).expect("wake");
        result.recv().expect("job ran")
    }

    fn input(&self, event: InputEvent) {
        self.with(move |compositor| compositor.input(&event));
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

fn only_window(seat: &Seat) -> WindowInfo {
    let mut windows = seat.with(|compositor| compositor.windows());
    assert_eq!(windows.len(), 1, "{windows:?}");
    windows.remove(0)
}

#[test]
fn an_app_window_is_framed_drawn_and_streamed() {
    let seat = Seat::start(Viewport {
        width: 1280,
        height: 800,
        dpr: 1.0,
    });
    let mut client = Client::connect(&seat.socket);
    assert_eq!(client.app.output, Some((1280, 800)));
    let keymap = client.app.keymap.clone().expect("keymap on bind");
    assert!(keymap.starts_with("xkb_keymap {"), "{keymap}");
    assert!(keymap.ends_with('\0'));

    open_red_window(&mut client);
    assert_eq!(
        client.app.decoration,
        Some(zxdg_toplevel_decoration_v1::Mode::ServerSide)
    );
    assert!(
        client
            .app
            .states
            .contains(&(xdg_toplevel::State::Activated as u32))
    );
    assert_eq!(client.app.released, 1, "the copied buffer is released");

    let window = only_window(&seat);
    assert_eq!(window.title, "Inbox");
    assert_eq!(window.app_id, "test.mail");
    assert!(window.focused);
    let (width, height) = client.app.configured.expect("configured");
    assert_eq!(
        (window.width, window.height),
        (
            u32::try_from(width).expect("w"),
            u32::try_from(height + TITLEBAR_HEIGHT).expect("h")
        ),
        "the frame is the app's size plus the shell's titlebar"
    );

    // The shell drew the app's pixels below its own titlebar.
    let screenshot = seat.with(|compositor| compositor.screenshot().expect("screenshot"));
    let ActionData::Screenshot {
        width: shot_width,
        mime,
        data,
        ..
    } = screenshot
    else {
        panic!("not a screenshot");
    };
    assert_eq!(mime, "image/webp");
    let (decoded_width, _, rgba) = decode_webp(&data);
    assert_eq!(decoded_width, u32::from(shot_width));
    let inside = (window.x + 20, window.y + TITLEBAR_HEIGHT + 20);
    assert_eq!(
        pixel(&rgba, decoded_width, inside.0, inside.1),
        [255, 0, 0, 255]
    );
    assert_ne!(
        pixel(&rgba, decoded_width, window.x + 20, window.y + 10),
        [255, 0, 0, 255],
        "the titlebar is the shell's"
    );

    // The encoder streams the frame; once motion settles, a lossless tile
    // of the screen shows the red window.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut red_tile = false;
    while !red_tile && Instant::now() < deadline {
        let Ok(frame) = seat.stream.recv_timeout(Duration::from_millis(500)) else {
            continue;
        };
        if let StreamFrame::Tile {
            x,
            y,
            width,
            height,
            webp,
        } = frame
        {
            let (tile_width, _, rgba) = decode_webp(&webp);
            let (tx, ty) = (inside.0 - i32::from(x), inside.1 - i32::from(y));
            if tx >= 0 && ty >= 0 && tx < i32::from(width) && ty < i32::from(height) {
                red_tile = pixel(&rgba, tile_width, tx, ty) == [255, 0, 0, 255];
            }
        }
    }
    assert!(red_tile, "a WebP tile shows the window");
    client.roundtrip();
    assert!(client.app.frames >= 1, "the frame callback fired");
}

#[test]
fn pointer_and_keys_reach_the_app_in_surface_coordinates() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    let client_top = window.y + TITLEBAR_HEIGHT;
    let at = |x: i32, y: i32| {
        (
            u16::try_from(window.x + x).expect("x"),
            u16::try_from(client_top + y).expect("y"),
        )
    };

    let (x, y) = at(30, 40);
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    seat.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Right,
    });
    seat.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });
    seat.input(InputEvent::Wheel {
        x,
        y,
        dx: 0,
        dy: 120,
    });
    // Over the titlebar the shell has the pointer; the app sees it leave.
    let (tx, ty) = (
        u16::try_from(window.x + 40).expect("x"),
        u16::try_from(window.y + 10).expect("y"),
    );
    seat.input(InputEvent::PointerMove { x: tx, y: ty });
    client.roundtrip();
    assert_eq!(
        client.app.pointer,
        [
            PointerEvent::Enter(30.0, 40.0),
            PointerEvent::Motion(30.0, 40.0),
            PointerEvent::Motion(30.0, 40.0),
            PointerEvent::Button(0x110, true),
            PointerEvent::Motion(30.0, 40.0),
            PointerEvent::Button(0x110, false),
            PointerEvent::Axis(120.0),
            PointerEvent::Leave,
        ]
    );

    assert!(client.app.keyboard_focus);
    for event in [
        InputEvent::KeyDown {
            keysym: 0xffe1,
            code: "ShiftLeft".to_owned(),
        },
        InputEvent::KeyDown {
            keysym: 0x41,
            code: "KeyA".to_owned(),
        },
        InputEvent::KeyUp {
            keysym: 0x41,
            code: "KeyA".to_owned(),
        },
    ] {
        seat.input(event);
    }
    client.roundtrip();
    assert_eq!(client.app.keys, [(42, true), (30, true), (30, false)]);
    assert_eq!(client.app.modifiers, 1, "Shift is held");

    // A takeover releases what the last driver held.
    seat.with(|compositor| compositor.set_mode(SeatMode::Human));
    client.roundtrip();
    assert_eq!(client.app.keys.last(), Some(&(42, false)));
    assert_eq!(client.app.modifiers, 0);

    seat.with(|compositor| {
        assert!(compositor.type_text("hi!").is_ok());
        assert!(compositor.press_chord("Ctrl+Enter"));
    });
    client.roundtrip();
    let typed: Vec<(u32, bool)> = client.app.keys[4..].to_vec();
    assert_eq!(
        typed,
        [
            (35, true),
            (35, false),
            (23, true),
            (23, false),
            (42, true),
            (2, true),
            (2, false),
            (42, false),
            (29, true),
            (28, true),
            (28, false),
            (29, false),
        ]
    );
}

#[test]
fn the_title_bar_close_button_asks_the_app_to_close() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    // The close button is the titlebar's rightmost.
    let (x, y) = (
        u16::try_from(window.x + i32::try_from(window.width).expect("w") - 10).expect("x"),
        u16::try_from(window.y + 10).expect("y"),
    );
    seat.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    seat.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });
    client.roundtrip();
    assert!(client.app.closed);
}

#[test]
fn a_resized_screen_resizes_the_output_and_maximized_windows() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let window = only_window(&seat);
    // Double-clicking the titlebar maximizes.
    let (x, y) = (
        u16::try_from(window.x + 200).expect("x"),
        u16::try_from(window.y + 10).expect("y"),
    );
    for _ in 0..2 {
        seat.input(InputEvent::PointerDown {
            x,
            y,
            button: MouseButton::Left,
        });
        seat.input(InputEvent::PointerUp {
            x,
            y,
            button: MouseButton::Left,
        });
    }
    client.roundtrip();
    assert!(
        client
            .app
            .states
            .contains(&(xdg_toplevel::State::Maximized as u32))
    );
    let before = client.app.configured;

    seat.with(|compositor| {
        compositor.resize(Viewport {
            width: 1000,
            height: 700,
            dpr: 1.0,
        });
    });
    client.roundtrip();
    assert_eq!(client.app.output, Some((1000, 700)));
    let (width, _) = client.app.configured.expect("configured");
    assert_ne!(client.app.configured, before);
    assert_eq!(width, 1000, "a maximized window fills the new width");
    drop(surface);
}

#[test]
fn invalid_shm_buffers_are_protocol_errors_and_the_compositor_lives_on() {
    let seat = Seat::start(Viewport::default());
    let mut good = Client::connect(&seat.socket);
    open_red_window(&mut good);

    let cases: [(i32, i32, i32, i32, u32); 4] = [
        // offset, width, height, stride, expected wl_shm error
        (0, 100, 100, 400, wl_shm::Error::InvalidStride as u32),
        (0, 4, 4, 8, wl_shm::Error::InvalidStride as u32),
        (-4, 1, 1, 4, wl_shm::Error::InvalidStride as u32),
        (0, 1, 1, i32::MIN, wl_shm::Error::InvalidStride as u32),
    ];
    for (offset, width, height, stride, code) in cases {
        let mut bad = Client::connect(&seat.socket);
        let qh = bad.queue.handle();
        let file = shm_file(&[0; 64]);
        let pool = bad.shm.create_pool(file.as_fd(), 64, &qh, ());
        let _buffer = pool.create_buffer(
            offset,
            width,
            height,
            stride,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        assert!(bad.queue.roundtrip(&mut bad.app).is_err());
        let error = bad.conn.protocol_error().expect("protocol error");
        assert_eq!(error.code, code, "{offset} {width} {height} {stride}");
        assert_eq!(error.object_interface, "wl_shm_pool");
    }

    // A pool larger than its file, and an unsupported format.
    let mut bad = Client::connect(&seat.socket);
    let qh = bad.queue.handle();
    let file = shm_file(&[0; 16]);
    bad.shm.create_pool(file.as_fd(), 4096, &qh, ());
    assert!(bad.queue.roundtrip(&mut bad.app).is_err());
    assert_eq!(
        bad.conn.protocol_error().expect("error").code,
        wl_shm::Error::InvalidFd as u32
    );
    let mut bad = Client::connect(&seat.socket);
    let qh = bad.queue.handle();
    let file = shm_file(&[0; 64]);
    let pool = bad.shm.create_pool(file.as_fd(), 64, &qh, ());
    pool.create_buffer(0, 2, 2, 8, wl_shm::Format::Rgb565, &qh, ());
    assert!(bad.queue.roundtrip(&mut bad.app).is_err());
    assert_eq!(
        bad.conn.protocol_error().expect("error").code,
        wl_shm::Error::InvalidFormat as u32
    );

    // A file shrunk under a committed buffer disconnects only that app.
    let mut shrinking = Client::connect(&seat.socket);
    let qh = shrinking.queue.handle();
    let surface = shrinking.compositor.create_surface(&qh, ());
    let xdg = shrinking.wm_base.get_xdg_surface(&surface, &qh, ());
    xdg.get_toplevel(&qh, ());
    surface.commit();
    shrinking.roundtrip();
    let file = shm_file(&[0; 64]);
    let pool = shrinking.shm.create_pool(file.as_fd(), 64, &qh, ());
    let buffer = pool.create_buffer(0, 4, 4, 16, wl_shm::Format::Argb8888, &qh, ());
    file.set_len(8).expect("shrink");
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    assert!(shrinking.queue.roundtrip(&mut shrinking.app).is_err());
    assert_eq!(
        shrinking.conn.protocol_error().expect("error").code,
        wl_shm::Error::InvalidFd as u32
    );

    // The well-behaved app and the desktop carry on.
    good.roundtrip();
    let windows = seat.with(|compositor| compositor.windows());
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].title, "Inbox");
}

#[test]
fn the_clipboard_goes_both_ways_between_apps_and_the_host() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let qh = client.queue.handle();
    let manager: wl_data_device_manager::WlDataDeviceManager = client
        .globals
        .bind(&qh, 3..=3, ())
        .expect("data device manager");
    let device = manager.get_data_device(&client.seat, &qh, ());

    // The host sets the clipboard: the focused app is offered it and reads it.
    seat.with(|compositor| compositor.set_clipboard("from the host".as_bytes()));
    client.roundtrip();
    let offer = client.app.selection.clone().expect("selection offered");
    assert!(
        client
            .app
            .offered
            .iter()
            .any(|mime| mime == "text/plain;charset=utf-8")
    );
    let (mut ours, theirs) = UnixStream::pair().expect("pair");
    offer.receive("text/plain;charset=utf-8".to_owned(), theirs.as_fd());
    drop(theirs);
    client.roundtrip();
    let mut pasted = String::new();
    ours.read_to_string(&mut pasted).expect("paste");
    assert_eq!(pasted, "from the host");

    // The app copies: the host hears the text and the clipboard holds it.
    let source = manager.create_data_source(&qh, ());
    source.offer("text/plain".to_owned());
    device.set_selection(Some(&source), 0);
    client.roundtrip();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut copied = None;
    while copied.is_none() && Instant::now() < deadline {
        client.roundtrip();
        copied = seat.messages.try_iter().find_map(|message| match message {
            GuestMessage::Stream(StreamFrame::Clipboard { mime, data }) => Some((mime, data)),
            _ => None,
        });
    }
    assert_eq!(
        copied,
        Some((
            "text/plain;charset=utf-8".to_owned(),
            b"from the app".to_vec()
        ))
    );
    assert_eq!(
        seat.with(|compositor| compositor.clipboard()),
        Some("from the app".to_owned())
    );
}

/// The screen as RGBA, with its width.
fn screen(seat: &Seat) -> (u32, Vec<u8>) {
    let ActionData::Screenshot { data, .. } =
        seat.with(|compositor| compositor.screenshot().expect("screenshot"))
    else {
        panic!("not a screenshot");
    };
    let (width, _, rgba) = decode_webp(&data);
    (width, rgba)
}

fn at(window: &WindowInfo, x: i32, y: i32) -> (u16, u16) {
    (
        u16::try_from(window.x + x).expect("x"),
        u16::try_from(window.y + TITLEBAR_HEIGHT + y).expect("y"),
    )
}

#[test]
fn a_role_request_for_a_destroyed_surface_disconnects_only_that_app() {
    let seat = Seat::start(Viewport::default());
    let mut good = Client::connect(&seat.socket);
    open_red_window(&mut good);

    // A toplevel for a surface that is gone.
    let mut bad = Client::connect(&seat.socket);
    let qh = bad.queue.handle();
    let surface = bad.compositor.create_surface(&qh, ());
    let xdg = bad.wm_base.get_xdg_surface(&surface, &qh, ());
    surface.destroy();
    xdg.get_toplevel(&qh, ());
    assert!(bad.queue.roundtrip(&mut bad.app).is_err());
    let error = bad.conn.protocol_error().expect("protocol error");
    assert_eq!(error.code, xdg_surface::Error::DefunctRoleObject as u32);
    assert_eq!(error.object_interface, "xdg_surface");

    // A popup for a surface that is gone.
    let mut bad = Client::connect(&seat.socket);
    let qh = bad.queue.handle();
    let parent = bad.compositor.create_surface(&qh, ());
    let parent_xdg = bad.wm_base.get_xdg_surface(&parent, &qh, ());
    let surface = bad.compositor.create_surface(&qh, ());
    let xdg = bad.wm_base.get_xdg_surface(&surface, &qh, ());
    let positioner = bad.wm_base.create_positioner(&qh, ());
    positioner.set_size(10, 10);
    positioner.set_anchor_rect(0, 0, 1, 1);
    surface.destroy();
    xdg.get_popup(Some(&parent_xdg), &positioner, &qh, ());
    assert!(bad.queue.roundtrip(&mut bad.app).is_err());
    let error = bad.conn.protocol_error().expect("protocol error");
    assert_eq!(error.code, xdg_surface::Error::DefunctRoleObject as u32);

    // The desktop and the well-behaved app carry on.
    good.roundtrip();
    assert_eq!(only_window(&seat).title, "Inbox");
}

#[test]
fn an_xdg_surface_destroyed_before_its_role_takes_the_window_and_popup_with_it() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let qh = client.queue.handle();
    let (_surface, xdg, toplevel) = open_red_toplevel(&mut client);
    let window = only_window(&seat);

    // A green popup over the window.
    let positioner = client.wm_base.create_positioner(&qh, ());
    positioner.set_size(20, 20);
    positioner.set_anchor_rect(10, 10, 1, 1);
    positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup_surface = client.compositor.create_surface(&qh, ());
    let popup_xdg = client.wm_base.get_xdg_surface(&popup_surface, &qh, ());
    let popup = popup_xdg.get_popup(Some(&xdg), &positioner, &qh, ());
    popup_surface.commit();
    client.roundtrip();
    let green = client.buffer(20, 20, [0, 255, 0, 255]);
    popup_surface.attach(Some(&green), 0, 0);
    popup_surface.commit();
    client.roundtrip();
    let (x, y) = at(&window, 15, 15);
    let (width, rgba) = screen(&seat);
    assert_eq!(pixel(&rgba, width, x.into(), y.into()), [0, 255, 0, 255]);

    // Its xdg_surface goes first: the popup leaves the screen at once.
    popup_xdg.destroy();
    client.roundtrip();
    let (width, rgba) = screen(&seat);
    assert_eq!(pixel(&rgba, width, x.into(), y.into()), [255, 0, 0, 255]);
    popup.destroy();

    // The window's xdg_surface goes first: no window is left behind.
    xdg.destroy();
    client.roundtrip();
    assert_eq!(seat.with(|compositor| compositor.windows()), []);
    toplevel.destroy();
    client.roundtrip();
    assert_eq!(seat.with(|compositor| compositor.windows()), []);
}

#[test]
fn geometry_at_the_ends_of_the_integers_never_overflows() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let qh = client.queue.handle();
    let (surface, xdg, _toplevel) = open_red_toplevel(&mut client);
    let window = only_window(&seat);
    xdg.set_window_geometry(i32::MIN, i32::MIN, 100, 100);
    surface.commit();

    // A subsurface as far off as it goes.
    let subcompositor: wl_subcompositor::WlSubcompositor =
        client.globals.bind(&qh, 1..=1, ()).expect("subcompositor");
    let child = client.compositor.create_surface(&qh, ());
    let subsurface = subcompositor.get_subsurface(&child, &surface, &qh, ());
    subsurface.set_position(i32::MAX, i32::MAX);
    let blue = client.buffer(4, 4, [255, 0, 0, 255]);
    child.attach(Some(&blue), 0, 0);
    child.commit();
    surface.commit();
    client.roundtrip();

    // A popup anchored and offset at the ends, with its own far geometry.
    let positioner = client.wm_base.create_positioner(&qh, ());
    positioner.set_size(i32::MAX, i32::MAX);
    positioner.set_anchor_rect(i32::MAX, i32::MIN, i32::MAX, i32::MAX);
    positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    positioner.set_offset(i32::MAX, i32::MIN);
    let popup_surface = client.compositor.create_surface(&qh, ());
    let popup_xdg = client.wm_base.get_xdg_surface(&popup_surface, &qh, ());
    popup_xdg.get_popup(Some(&xdg), &positioner, &qh, ());
    popup_xdg.set_window_geometry(i32::MIN, i32::MAX, 1, 1);
    popup_surface.commit();
    client.roundtrip();
    let green = client.buffer(4, 4, [0, 255, 0, 255]);
    popup_surface.attach(Some(&green), 0, 0);
    popup_surface.commit();
    client.roundtrip();

    // The pointer crosses, presses and scrolls in every corner.
    let (width, height) = (
        i32::try_from(window.width).expect("w") - 1,
        i32::try_from(window.height).expect("h") - TITLEBAR_HEIGHT - 1,
    );
    for (x, y) in [(0, 0), (width, 0), (0, height), (width, height)] {
        let (x, y) = at(&window, x, y);
        seat.input(InputEvent::PointerMove { x, y });
        seat.input(InputEvent::PointerDown {
            x,
            y,
            button: MouseButton::Left,
        });
        seat.input(InputEvent::Wheel { x, y, dx: 1, dy: 1 });
        seat.input(InputEvent::PointerUp {
            x,
            y,
            button: MouseButton::Left,
        });
    }
    client.roundtrip();
    screen(&seat);
    assert_eq!(only_window(&seat).title, "Inbox");
}

#[test]
fn the_screen_takes_only_sizes_it_can_show() {
    let (pipeline, _stream) = EncoderPipeline::spawn(Instant::now()).expect("encoder");
    let empty = Viewport {
        width: 0,
        height: 0,
        dpr: 1.0,
    };
    let refused = Compositor::new(
        &std::env::temp_dir().join(format!("hotseat-wl-empty-{}", std::process::id())),
        Desktop {
            viewport: empty,
            theme: Theme::default(),
            mode: SeatMode::Agent,
        },
        Arc::new(pipeline),
        Box::new(drop),
        Box::new(|_| Ok(())),
    );
    assert!(matches!(refused, Err(CompositorError::InvalidScreen)));

    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let size = |width, height, dpr| Viewport { width, height, dpr };
    for viewport in [
        size(0, 0, 1.0),
        size(0, 600, 1.0),
        size(20_000, 20_000, 1.0),
        size(4097, 600, 1.0),
        size(800, 600, 0.0),
        size(800, 600, -1.0),
        size(800, 600, 4.5),
        size(800, 600, f32::NAN),
        size(800, 600, f32::INFINITY),
    ] {
        assert!(
            !seat.with(move |compositor| compositor.resize(viewport)),
            "{viewport:?}"
        );
    }
    assert_eq!(
        seat.with(|compositor| compositor.viewport()),
        Viewport::default()
    );
    client.roundtrip();
    assert_eq!(client.app.output, Some((1440, 900)));

    let largest = size(4096, 4096, 4.0);
    assert!(seat.with(move |compositor| compositor.resize(largest)));
    client.roundtrip();
    assert_eq!(client.app.output, Some((4096, 4096)));
}

#[test]
fn an_app_holding_too_many_surfaces_is_disconnected() {
    let seat = Seat::start(Viewport::default());
    let mut greedy = Client::connect(&seat.socket);
    let qh = greedy.queue.handle();
    let surfaces: Vec<_> = (0..=1024)
        .map(|_| greedy.compositor.create_surface(&qh, ()))
        .collect();
    assert!(greedy.queue.roundtrip(&mut greedy.app).is_err());
    drop(surfaces);

    // What it held is freed, and other apps open windows.
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    assert_eq!(only_window(&seat).title, "Inbox");
}

#[test]
fn pastes_an_app_never_reads_are_bounded_and_given_up() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let qh = client.queue.handle();
    let manager: wl_data_device_manager::WlDataDeviceManager = client
        .globals
        .bind(&qh, 3..=3, ())
        .expect("data device manager");
    let _device = manager.get_data_device(&client.seat, &qh, ());
    // More text than a socket buffers, so no paste finishes unread.
    let text = vec![b'x'; 4 << 20];
    seat.with(move |compositor| compositor.set_clipboard(&text));
    client.roundtrip();
    let offer = client.app.selection.clone().expect("selection offered");

    let pastes: Vec<UnixStream> = (0..40)
        .map(|_| {
            let (ours, theirs) = UnixStream::pair().expect("pair");
            offer.receive("text/plain".to_owned(), theirs.as_fd());
            ours.set_nonblocking(true).expect("non-blocking");
            ours
        })
        .collect();
    client.roundtrip();
    // Whether the compositor still holds its end: writing to a closed
    // pair fails, and writing reads nothing it sent.
    let held = |paste: &UnixStream| match (&*paste).write(&[0]) {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::WouldBlock => true,
        Err(error) if error.kind() == ErrorKind::BrokenPipe => false,
        Err(error) => panic!("{error}"),
    };
    let still_held: Vec<bool> = pastes.iter().map(held).collect();
    assert_eq!(still_held[..24], [false; 24], "the oldest are dropped");
    assert_eq!(still_held[24..], [true; 16], "the newest wait");

    // Unread, the rest are given up on their deadline.
    let deadline = Instant::now() + Duration::from_secs(15);
    while pastes.iter().any(held) {
        assert!(
            Instant::now() < deadline,
            "a stalled paste was never dropped"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn releasing_one_shift_keeps_the_other_held() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let key = |code: &str, down: bool| {
        let code = code.to_owned();
        if down {
            InputEvent::KeyDown { keysym: 0, code }
        } else {
            InputEvent::KeyUp { keysym: 0, code }
        }
    };
    seat.input(key("ShiftLeft", true));
    seat.input(key("ShiftRight", true));
    seat.input(key("ShiftLeft", false));
    client.roundtrip();
    assert_eq!(client.app.modifiers, 1, "the right Shift is still down");
    seat.input(key("ShiftRight", false));
    client.roundtrip();
    assert_eq!(client.app.modifiers, 0);
}

#[test]
fn an_apps_cursor_reaches_viewers_and_follows_its_buffer() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 30);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();

    let qh = client.queue.handle();
    let pointer = client.seat.get_pointer(&qh, ());
    let cursor = client.compositor.create_surface(&qh, ());
    let red = client.buffer(2, 2, [0, 0, 255, 255]);
    cursor.attach(Some(&red), 0, 0);
    cursor.commit();
    pointer.set_cursor(client.app.enter_serial, Some(&cursor), 1, 1);
    client.roundtrip();
    let cursor_pixels = |seat: &Seat| {
        // A no-op turn flushes what the compositor sends.
        seat.with(|_| ());
        seat.messages
            .try_iter()
            .filter_map(|message| match message {
                GuestMessage::Stream(StreamFrame::Cursor {
                    image: CursorImage::Rgba { pixels, .. },
                    ..
                }) => Some(pixels),
                _ => None,
            })
            .last()
    };
    assert_eq!(cursor_pixels(&seat), Some([255, 0, 0, 255].repeat(4)));
    // An unchanged cursor isn't sent again.
    seat.input(InputEvent::PointerMove { x: x + 1, y });
    assert_eq!(cursor_pixels(&seat), None);

    let blue = client.buffer(2, 2, [255, 0, 0, 255]);
    cursor.attach(Some(&blue), 0, 0);
    cursor.damage_buffer(0, 0, 2, 2);
    cursor.commit();
    client.roundtrip();
    assert_eq!(cursor_pixels(&seat), Some([0, 0, 255, 255].repeat(4)));
}
