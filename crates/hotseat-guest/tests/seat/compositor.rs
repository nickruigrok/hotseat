//! A real Wayland app against the compositor: windows, pixels, input,
//! decorations and the clipboard, over the compositor's socket.

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::ops::{ControlFlow, Range};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, SendError, Sender, bounded, unbounded};
use hotseat_guest::damage::Rect;
use hotseat_guest::encoder::EncoderPipeline;
use hotseat_guest::file_uri;
use hotseat_guest::files_app::FilesView;
use hotseat_guest::image_app::ImageViewer;
use hotseat_guest::settings::SettingsView;
use hotseat_guest::shell::wm::{ControlPart, DESKTOP_TILE_HEIGHT, DESKTOP_TILE_WIDTH, ToastKind};
use hotseat_guest::shell::{DesktopDir, WindowManager};
use hotseat_guest::shell_ipc::ShellInfo;
use hotseat_guest::ui::shell_link::ShellLink;
use hotseat_guest::ui::tokens::{CARD_INSET, TITLEBAR_HEIGHT};
use hotseat_guest::ui::window;
use hotseat_guest::wayland::{Compositor, CompositorError, Desktop, LaunchRequest};
use hotseat_proto::CursorImage;
use hotseat_proto::{
    ActionData, ColorScheme, GuestMessage, InputEvent, MAX_FILE_BYTES, MouseButton, SeatMode,
    StreamFrame, Theme, Viewport, WindowInfo,
};
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_output, wl_pointer,
    wl_shm, wl_subcompositor, wl_surface,
};
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use wayland_protocols::xdg::shell::client::{xdg_positioner, xdg_surface, xdg_toplevel};

use crate::app::{
    Client, DragEvent, PointerEvent, SourceEvent, decode_webp, open_red_toplevel,
    open_red_toplevel_framed_by, open_red_window, pixel, shm_file,
};

type Job = Box<dyn FnOnce(&mut Compositor) + Send>;

/// The compositor on its own thread, driven by closures.
pub(crate) struct Seat {
    jobs: Option<Sender<Job>>,
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
    pub(crate) socket: PathBuf,
    stream: Receiver<StreamFrame>,
    messages: Receiver<GuestMessage>,
    /// What the compositor started: `browser` or a program and its
    /// arguments.
    launched: Receiver<String>,
}

impl Seat {
    pub(crate) fn start(viewport: Viewport) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "hotseat-wl-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (jobs, jobs_in) = unbounded::<Job>();
        let (wake, wake_in) = UnixStream::pair().expect("wake pair");
        let (messages_out, messages) = unbounded();
        let (launched_out, launched) = unbounded();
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
                Box::new(move |request| {
                    let started = match request {
                        LaunchRequest::Browser(_) => "browser".to_owned(),
                        LaunchRequest::Program { program, args } => std::iter::once(program)
                            .chain(args.iter().map(OsString::as_os_str))
                            .map(|part| part.to_string_lossy())
                            .collect::<Vec<_>>()
                            .join(" "),
                    };
                    let _ = launched_out.send(started);
                    Ok(())
                }),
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
            launched,
        }
    }

    /// Runs `job` on the compositor thread and returns what it returns.
    pub(crate) fn with<T: Send + 'static>(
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
    let red = [[255, 0, 0, 255]];
    assert_eq!(
        streamed(&seat, &[inside], &red),
        red,
        "a WebP tile shows the window"
    );
    client.roundtrip();
    assert!(client.app.frames >= 1, "the frame callback fired");
}

/// Until the compositor shows the client's window `minimized` or not,
/// and the client heard so.
fn await_minimized(seat: &Seat, client: &mut Client, minimized: bool) {
    let suspended = xdg_toplevel::State::Suspended as u32;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        client.roundtrip();
        if only_window(seat).minimized == minimized
            && client.app.states.contains(&suspended) == minimized
        {
            return;
        }
        assert!(Instant::now() < deadline, "never minimized: {minimized}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_minimized_window_is_suspended_and_asked_for_no_frames_until_restored() {
    let seat = Seat::start(Viewport {
        width: 1280,
        height: 800,
        dpr: 1.0,
    });
    let mut client = Client::connect(&seat.socket);
    let (surface, _xdg, toplevel) = open_red_toplevel(&mut client);
    let capability = |capability: xdg_toplevel::WmCapabilities| capability as u32;
    assert_eq!(
        client.app.capabilities,
        [
            capability(xdg_toplevel::WmCapabilities::Maximize),
            capability(xdg_toplevel::WmCapabilities::Fullscreen),
            capability(xdg_toplevel::WmCapabilities::Minimize),
        ],
        "told before the first configure"
    );
    assert!(waits_for(&seat, &mut client, |client| client.app.frames >= 1));

    toplevel.set_minimized();
    await_minimized(&seat, &mut client, true);
    // A frame asked for while minimized is held, however many frames the
    // desktop draws meanwhile.
    let qh = client.queue.handle();
    surface.frame(&qh, ());
    surface.commit();
    client.roundtrip();
    let frames = client.app.frames;
    seat.with(|compositor| compositor.show_toast(ToastKind::Note, "Redraws the desktop"));
    thread::sleep(Duration::from_millis(100));
    client.roundtrip();
    assert_eq!(client.app.frames, frames, "no frame for a minimized window");

    // Restored, it hears it may draw again, and its frame comes.
    let id = only_window(&seat).id;
    assert!(seat.with(move |compositor| compositor.focus_window(&id)));
    await_minimized(&seat, &mut client, false);
    assert!(waits_for(&seat, &mut client, |client| client.app.frames > frames));
}

/// The color at screen point `x`, `y` of a screenshot.
fn screen_pixel(seat: &Seat, x: i32, y: i32) -> [u8; 4] {
    let screenshot = seat.with(|compositor| compositor.screenshot().expect("screenshot"));
    let ActionData::Screenshot { data, .. } = screenshot else {
        panic!("not a screenshot");
    };
    let (width, _, rgba) = decode_webp(&data);
    pixel(&rgba, width, x, y)
}

#[test]
fn an_app_drawing_its_own_frame_fills_it_and_drags_it_while_a_button_is_held() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let (_surface, _xdg, toplevel) = open_red_toplevel_framed_by(
        &mut client,
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide),
    );
    assert_eq!(
        client.app.decoration,
        Some(zxdg_toplevel_decoration_v1::Mode::ClientSide)
    );
    let window = only_window(&seat);
    let (width, height) = client.app.configured.expect("configured");
    assert_eq!(
        (window.width, window.height),
        (
            u32::try_from(width).expect("w"),
            u32::try_from(height).expect("h")
        ),
        "the frame is the app's size, with no titlebar"
    );
    assert_eq!(
        screen_pixel(&seat, window.x + 40, window.y + 10),
        [255, 0, 0, 255],
        "the app draws where the shell's titlebar would be"
    );

    // An app may not take the pointer without a button held in it.
    toplevel._move(&client.seat, client.app.button_serial);
    client.roundtrip();
    let at = |dx: i32, dy: i32| {
        (
            u16::try_from(window.x + dx).expect("x"),
            u16::try_from(window.y + dy).expect("y"),
        )
    };
    let (x, y) = at(140, 60);
    seat.input(InputEvent::PointerMove { x, y });
    assert_eq!(
        (only_window(&seat).x, only_window(&seat).y),
        (window.x, window.y)
    );

    // A non-primary button press may not start a shell move either.
    let (x, y) = at(40, 10);
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Right,
    });
    client.roundtrip();
    toplevel._move(&client.seat, client.app.button_serial);
    client.roundtrip();
    let (mx, my) = at(140, 60);
    seat.input(InputEvent::PointerMove { x: mx, y: my });
    seat.input(InputEvent::PointerUp {
        x: mx,
        y: my,
        button: MouseButton::Right,
    });
    client.roundtrip();
    assert_eq!(
        (only_window(&seat).x, only_window(&seat).y),
        (window.x, window.y),
        "right-button move is ignored and leaves no drag stuck"
    );

    // Pressed on its own titlebar, it asks to move, and the shell drags it.
    let (x, y) = at(40, 10);
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    client.roundtrip();
    toplevel._move(&client.seat, client.app.button_serial);
    client.roundtrip();
    client.app.pointer.clear();
    for (dx, dy) in [(90, 35), (140, 60)] {
        let (x, y) = at(dx, dy);
        seat.input(InputEvent::PointerMove { x, y });
    }
    let (x, y) = at(140, 60);
    seat.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });
    client.roundtrip();
    let moved = only_window(&seat);
    assert_eq!((moved.x, moved.y), (window.x + 100, window.y + 50));
    assert!(
        client
            .app
            .pointer
            .iter()
            .all(|event| !matches!(event, PointerEvent::Motion(..) | PointerEvent::Button(..))),
        "the shell had the pointer: {:?}",
        client.app.pointer
    );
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
        continuous: false,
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
            // A notch: 120, and 10 axis units.
            PointerEvent::Source(wl_pointer::AxisSource::Wheel),
            PointerEvent::Value120(120),
            PointerEvent::Axis(10.0),
            PointerEvent::Leave,
        ]
    );

    assert!(client.app.keyboard_focus);
    for (keysym, code, down) in [
        (0xffe1, "ShiftLeft", true),
        (0x41, "KeyA", true),
        (0x41, "KeyA", false),
    ] {
        let code = code.to_owned();
        seat.input(if down {
            InputEvent::KeyDown { keysym, code }
        } else {
            InputEvent::KeyUp { keysym, code }
        });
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

/// The pointer events an app got, one group per `wl_pointer.frame`.
fn pointer_frames(client: &Client) -> Vec<Vec<PointerEvent>> {
    let mut start = 0;
    client
        .app
        .pointer_frame_ends
        .iter()
        .map(|&end| {
            let frame = client.app.pointer[start..end].to_vec();
            start = end;
            frame
        })
        .collect()
}

fn touchpad(x: u16, y: u16, dy: i32) -> InputEvent {
    InputEvent::Wheel {
        x,
        y,
        dx: 0,
        dy,
        continuous: true,
    }
}

#[test]
fn a_touchpad_scrolls_pixel_for_pixel_as_a_continuous_source_with_no_momentum_of_its_own() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 40);
    seat.input(InputEvent::PointerMove { x, y });
    // Pixels in axis units of 12, the scale browsers read the axis at.
    for dy in [36, 84, 12] {
        seat.input(touchpad(x, y, dy));
    }
    // Long after a touchpad's fingers would have lifted: the viewer's
    // scroll already carries its momentum, so apps get no stop to fling.
    thread::sleep(Duration::from_millis(200));
    seat.with(|_| ());
    client.roundtrip();
    let continuous = PointerEvent::Source(wl_pointer::AxisSource::Continuous);
    assert_eq!(
        pointer_frames(&client),
        [
            vec![PointerEvent::Enter(30.0, 40.0)],
            vec![PointerEvent::Motion(30.0, 40.0)],
            vec![continuous.clone(), PointerEvent::Axis(3.0)],
            vec![continuous.clone(), PointerEvent::Axis(7.0)],
            vec![continuous, PointerEvent::Axis(1.0)],
        ],
        "no notches, and no axis_stop"
    );
}

#[test]
fn a_touchpad_scroll_goes_to_the_surface_under_the_pointer() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    // A 100 by 100 subsurface over the window's top-left corner.
    mapped_subsurface(
        &mut client,
        &parent,
        (100, 100, &[0, 255, 0, 255].repeat(100 * 100)),
        1,
        wl_output::Transform::Normal,
    );
    let (x, y) = at(&window, 10, 10);
    seat.input(touchpad(x, y, 36));
    let (x, y) = at(&window, 150, 150);
    seat.input(touchpad(x, y, 60));
    client.roundtrip();
    let continuous = PointerEvent::Source(wl_pointer::AxisSource::Continuous);
    assert_eq!(
        pointer_frames(&client),
        [
            vec![PointerEvent::Enter(10.0, 10.0)],
            vec![continuous.clone(), PointerEvent::Axis(3.0)],
            vec![PointerEvent::Leave],
            vec![PointerEvent::Enter(150.0, 150.0)],
            vec![continuous, PointerEvent::Axis(5.0)],
        ]
    );
}

#[test]
fn a_wheel_scrolls_by_notches_and_an_empty_scroll_sends_nothing() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 40);
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(touchpad(x, y, 0));
    seat.input(touchpad(x, y, 36));
    seat.input(InputEvent::Wheel {
        x,
        y,
        dx: 0,
        dy: 120,
        continuous: false,
    });
    seat.input(InputEvent::Wheel {
        x,
        y,
        dx: 0,
        dy: 0,
        continuous: false,
    });
    client.roundtrip();
    assert_eq!(
        pointer_frames(&client),
        [
            vec![PointerEvent::Enter(30.0, 40.0)],
            vec![PointerEvent::Motion(30.0, 40.0)],
            vec![
                PointerEvent::Source(wl_pointer::AxisSource::Continuous),
                PointerEvent::Axis(3.0),
            ],
            vec![
                PointerEvent::Source(wl_pointer::AxisSource::Wheel),
                PointerEvent::Value120(120),
                PointerEvent::Axis(10.0),
            ],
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
fn quick_look_stays_open_through_a_press_off_it_until_show_desktop() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let (surface, _xdg, toplevel) = open_red_toplevel(&mut client);
    toplevel.set_app_id("hotseat-preview".to_owned());
    surface.commit();
    client.roundtrip();
    let window = only_window(&seat);
    let (x, y) = (2, 2);
    assert!(
        window.x > x && window.y > y,
        "centered, clear of the corner"
    );
    seat.input(InputEvent::PointerDown {
        x: 2,
        y: 2,
        button: MouseButton::Left,
    });
    seat.input(InputEvent::PointerUp {
        x: 2,
        y: 2,
        button: MouseButton::Left,
    });
    client.roundtrip();
    assert!(!client.app.closed, "a press off it leaves it open");
    chord(&seat, "MetaLeft", "KeyD");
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
    let serial = client.app.keyboard_serial;
    copy(&mut client, &manager, &device, serial);
    assert_eq!(
        copied(&seat, &mut client),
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

/// The app's clipboard device.
fn data_device(
    client: &mut Client,
) -> (
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_device::WlDataDevice,
) {
    let qh = client.queue.handle();
    let manager: wl_data_device_manager::WlDataDeviceManager = client
        .globals
        .bind(&qh, 3..=3, ())
        .expect("data device manager");
    let device = manager.get_data_device(&client.seat, &qh, ());
    (manager, device)
}

/// Copies text, naming the input event with `serial`.
fn copy(
    client: &mut Client,
    manager: &wl_data_device_manager::WlDataDeviceManager,
    device: &wl_data_device::WlDataDevice,
    serial: u32,
) -> wl_data_source::WlDataSource {
    let source = manager.create_data_source(&client.queue.handle(), ());
    source.offer("text/plain".to_owned());
    device.set_selection(Some(&source), serial);
    client.roundtrip();
    source
}

/// The clipboard text the host heard of, waiting a little for it.
fn copied(seat: &Seat, client: &mut Client) -> Option<(String, Vec<u8>)> {
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        client.roundtrip();
        // A no-op turn flushes what the compositor sends.
        seat.with(|_| ());
        let copied = seat.messages.try_iter().find_map(|message| match message {
            GuestMessage::Stream(StreamFrame::Clipboard { mime, data }) => Some((mime, data)),
            _ => None,
        });
        if copied.is_some() {
            return copied;
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn only_the_focused_app_copies_and_only_for_input_it_was_sent() {
    let seat = Seat::start(Viewport::default());
    let mut background = Client::connect(&seat.socket);
    open_red_window(&mut background);
    let (background_manager, background_device) = data_device(&mut background);
    let mut focused = Client::connect(&seat.socket);
    open_red_window(&mut focused);
    let (manager, device) = data_device(&mut focused);
    background.roundtrip();
    assert!(!background.app.keyboard_focus);
    assert!(focused.app.keyboard_focus);

    // The app in the background names input it really got, while it had
    // focus: it no longer has it, so its copy is refused.
    let serial = background.app.keyboard_serial;
    copy(
        &mut background,
        &background_manager,
        &background_device,
        serial,
    );
    assert_eq!(background.app.cancelled, 1);
    // The focused app with a serial it never got, or the other app's.
    let made_up = focused.app.keyboard_serial.wrapping_add(1000);
    copy(&mut focused, &manager, &device, made_up);
    copy(&mut focused, &manager, &device, serial);
    assert_eq!(focused.app.cancelled, 2);
    assert_eq!(
        copied(&seat, &mut focused),
        None,
        "the host heard a refused copy"
    );
    assert_eq!(seat.with(|compositor| compositor.clipboard()), None);

    // A click in the focused app lets it copy.
    let window = seat.with(|compositor| compositor.windows()).remove(1);
    let (x, y) = at(&window, 20, 20);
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
    focused.roundtrip();
    let clicked = focused.app.button_serial;
    copy(&mut focused, &manager, &device, clicked);
    assert_eq!(focused.app.cancelled, 2);
    assert_eq!(
        copied(&seat, &mut focused).map(|(_, data)| data),
        Some(b"from the app".to_vec())
    );
    assert_eq!(
        seat.with(|compositor| compositor.clipboard()),
        Some("from the app".to_owned())
    );
}

#[test]
fn a_copy_still_being_read_never_replaces_newer_text() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let (manager, device) = data_device(&mut client);
    client.app.hold_copies = true;
    let serial = client.app.keyboard_serial;
    copy(&mut client, &manager, &device, serial);
    let held = client
        .app
        .held_copies
        .pop()
        .expect("the compositor reads the copy");

    // The host sets the clipboard while the app is still writing its copy.
    seat.with(|compositor| compositor.set_clipboard(b"from the host"));
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1);
    let mut late = File::from(held);
    // The compositor may have stopped reading: the write may fail.
    let _ = late.write_all(b"stale copy");
    drop(late);

    assert_eq!(copied(&seat, &mut client), None);
    assert_eq!(
        seat.with(|compositor| compositor.clipboard()),
        Some("from the host".to_owned())
    );
}

/// What the app reads when it pastes `offer` as `mime`.
fn paste(client: &mut Client, offer: &wl_data_offer::WlDataOffer, mime: &str) -> Vec<u8> {
    let (mut ours, theirs) = UnixStream::pair().expect("pair");
    offer.receive(mime.to_owned(), theirs.as_fd());
    drop(theirs);
    client.roundtrip();
    let mut pasted = Vec::new();
    ours.read_to_end(&mut pasted).expect("paste");
    pasted
}

#[test]
fn images_and_file_lists_go_both_ways_between_apps_and_the_host() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let (manager, device) = data_device(&mut client);
    let png = b"\x89PNG\r\n\x1a\nimage".to_vec();

    let files = ["text/uri-list", "x-special/gnome-copied-files"];
    for (mime, data, offered) in [
        ("image/png", png.clone(), &["image/png"][..]),
        (
            "text/uri-list",
            b"file:///home/seat/Documents/a.txt\r\n".to_vec(),
            &files[..],
        ),
    ] {
        // The host's copy is offered as its type, files as copied files
        // too, and pastes as is.
        let copy = data.clone();
        assert!(seat.with(move |compositor| compositor.set_clipboard_as(mime, &copy)));
        client.roundtrip();
        assert_eq!(client.app.offered, offered);
        let offer = client.app.selection.clone().expect("selection offered");
        assert_eq!(paste(&mut client, &offer, mime), data);
        if offered.len() > 1 {
            assert_eq!(
                paste(&mut client, &offer, offered[1]),
                b"copy\nfile:///home/seat/Documents/a.txt"
            );
        }
        // Not as text.
        assert_eq!(paste(&mut client, &offer, "text/plain"), b"");

        // An app's copy of that type alone reaches the host as it.
        let source = manager.create_data_source(&client.queue.handle(), ());
        source.offer(mime.to_owned());
        device.set_selection(Some(&source), client.app.keyboard_serial);
        client.roundtrip();
        assert_eq!(
            copied(&seat, &mut client),
            Some((mime.to_owned(), b"from the app".to_vec()))
        );
    }
    // An image is no text for the agent to read.
    assert!(seat.with(move |compositor| compositor.set_clipboard_as("image/png", &png)));
    assert_eq!(seat.with(|compositor| compositor.clipboard()), None);

    // Any plain text is text, offered as every text type.
    assert!(seat.with(|compositor| compositor.set_clipboard_as("Text/Plain", b"hi")));
    client.roundtrip();
    assert_eq!(
        client.app.offered,
        ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
    );
    // A type it doesn't hold, or an image larger than a file, changes
    // nothing.
    let huge = vec![0; MAX_FILE_BYTES + 1];
    assert!(!seat.with(move |compositor| compositor.set_clipboard_as("image/png", &huge)));
    assert!(!seat.with(|compositor| compositor.set_clipboard_as("text/html", b"<b>")));
    assert_eq!(
        seat.with(|compositor| compositor.clipboard()),
        Some("hi".to_owned())
    );
}

#[test]
fn an_apps_text_wins_over_its_image_of_the_same_copy() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let (manager, device) = data_device(&mut client);
    let source = manager.create_data_source(&client.queue.handle(), ());
    for mime in ["text/uri-list", "image/png", "UTF8_STRING"] {
        source.offer(mime.to_owned());
    }
    device.set_selection(Some(&source), client.app.keyboard_serial);
    client.roundtrip();
    assert_eq!(
        copied(&seat, &mut client).map(|(mime, _)| mime),
        Some("text/plain;charset=utf-8".to_owned())
    );
}

const URIS: &[u8] = b"file:///home/seat/Documents/q1%20report.pdf\r\n";

#[test]
fn files_dropped_on_a_window_reach_its_app_to_copy() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let _device = data_device(&mut client);
    client.roundtrip();
    let window = only_window(&seat);

    // Nothing takes a drop on the bare desktop.
    assert!(!seat.with(|compositor| compositor.drop_files(1, 1, URIS)));
    let (x, y) = at(&window, 30, 40);
    assert!(seat.with(move |compositor| compositor.drop_files(x, y, URIS)));
    client.roundtrip();
    assert_eq!(client.app.offered, ["text/uri-list"]);
    let copy = wl_data_device_manager::DndAction::Copy.bits();
    let move_ = wl_data_device_manager::DndAction::Move.bits();
    assert_eq!(
        client.app.drag,
        [
            DragEvent::SourceActions(copy | move_),
            DragEvent::Enter(30.0, 40.0)
        ]
    );
    let offer = client.app.drag_offer.clone().expect("a drag offer");

    // The app accepts the list and asks to copy: it drops at once.
    offer.accept(client.app.drag_serial, Some("text/uri-list".to_owned()));
    offer.set_actions(
        wl_data_device_manager::DndAction::Copy,
        wl_data_device_manager::DndAction::Copy,
    );
    client.roundtrip();
    assert_eq!(
        client.app.drag[2..],
        [DragEvent::Action(copy), DragEvent::Drop]
    );
    assert_eq!(paste(&mut client, &offer, "text/uri-list"), URIS);
    offer.finish();
    client.roundtrip();
    assert_eq!(client.app.drag.last(), Some(&DragEvent::Leave));
}

/// Starts a drag of a file list from `origin`, naming the input event
/// with `serial`, as an app moving files does.
fn start_drag(
    client: &mut Client,
    data: &(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    origin: &wl_surface::WlSurface,
    serial: u32,
) -> wl_data_source::WlDataSource {
    let both = wl_data_device_manager::DndAction::Move | wl_data_device_manager::DndAction::Copy;
    start_drag_allowing(client, data, origin, serial, both)
}

/// Starts a drag of a file list from `origin` as [`start_drag`] does,
/// allowing only `actions`.
fn start_drag_allowing(
    client: &mut Client,
    (manager, device): &(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    origin: &wl_surface::WlSurface,
    serial: u32,
    actions: wl_data_device_manager::DndAction,
) -> wl_data_source::WlDataSource {
    let source = manager.create_data_source(&client.queue.handle(), ());
    source.offer("text/uri-list".to_owned());
    source.set_actions(actions);
    device.start_drag(Some(&source), origin, None, serial);
    client.roundtrip();
    source
}

#[test]
fn an_app_drags_only_from_its_own_press_while_it_is_held() {
    const KEY_ESC: u32 = 1;
    const KEY_LEFTCTRL: u32 = 29;
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 40);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();

    // With nothing pressed, no drag.
    let serial = client.app.enter_serial;
    start_drag(&mut client, &data, &surface, serial);
    assert_eq!(client.app.cancelled, 1);

    // Pressed, a drag must name that press, from the window pressed.
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    let press = client.app.button_serial;
    start_drag(&mut client, &data, &surface, press.wrapping_add(1));
    assert_eq!(client.app.cancelled, 2, "another serial");
    let elsewhere = client.compositor.create_surface(&client.queue.handle(), ());
    start_drag(&mut client, &data, &elsewhere, press);
    assert_eq!(client.app.cancelled, 3, "a surface never pressed");

    // Let go, the press is over.
    seat.input(InputEvent::PointerUp { x, y, button });
    client.roundtrip();
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.cancelled, 4, "a press let go");

    // Held, it drags: the app hears the pointer leave and, under the
    // pointer still, is offered its own drag.
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    let press = client.app.button_serial;
    client.app.pointer.clear();
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.cancelled, 4);
    assert_eq!(client.app.pointer, [PointerEvent::Leave]);
    assert_eq!(client.app.offered, ["text/uri-list"]);
    let both = wl_data_device_manager::DndAction::Move | wl_data_device_manager::DndAction::Copy;
    assert_eq!(
        client.app.drag,
        [
            DragEvent::SourceActions(both.bits()),
            DragEvent::Enter(30.0, 40.0)
        ]
    );
    // One drag at a time.
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.cancelled, 5);

    // Other keys reach the app meanwhile: Ctrl let go mid-drag is let go
    // there too, never left held.
    key(&seat, "ControlLeft", true);
    key(&seat, "ControlLeft", false);
    client.roundtrip();
    assert_eq!(
        client.app.keys,
        [(KEY_LEFTCTRL, true), (KEY_LEFTCTRL, false)]
    );
    assert_eq!(client.app.modifiers, 0);
    assert_eq!(client.app.cancelled, 5, "the drag goes on");

    // Escape cancels it, and the pointer is the apps' again.
    tap(&seat, "Escape");
    client.roundtrip();
    assert_eq!(client.app.cancelled, 6);
    assert_eq!(client.app.drag.last(), Some(&DragEvent::Leave));
    assert!(
        !client.app.keys.contains(&(KEY_ESC, true)) && !client.app.keys.contains(&(KEY_ESC, false)),
        "the app never heard Escape pressed or let go"
    );
    seat.input(InputEvent::PointerUp { x, y, button });
    seat.input(InputEvent::PointerMove { x: x + 1, y });
    client.roundtrip();
    assert_eq!(
        client.app.pointer.last(),
        Some(&PointerEvent::Motion(31.0, 40.0))
    );

    // A drag let go where nothing takes it ends there: the shell holds no
    // press for the app, so a press on the bare desktop never reaches it.
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    let press = client.app.button_serial;
    start_drag(&mut client, &data, &surface, press);
    seat.input(InputEvent::PointerUp { x, y, button });
    client.roundtrip();
    assert_eq!(client.app.cancelled, 7);
    client.app.pointer.clear();
    seat.input(InputEvent::PointerMove { x: 1, y: 1 });
    seat.input(InputEvent::PointerDown { x: 1, y: 1, button });
    seat.input(InputEvent::PointerUp { x: 1, y: 1, button });
    client.roundtrip();
    assert!(
        !client
            .app
            .pointer
            .iter()
            .any(|event| matches!(event, PointerEvent::Button(..))),
        "{:?}",
        client.app.pointer
    );
}

#[test]
fn a_drag_held_when_someone_else_takes_over_is_cancelled_and_leaves_them_free() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 40);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    let press = client.app.button_serial;
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.drag.last(), Some(&DragEvent::Enter(30.0, 40.0)));

    // The person takes over mid-drag: it is cancelled, and its press is
    // gone, so the app can't start another from it.
    seat.with(|compositor| compositor.set_mode(SeatMode::Human));
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1);
    assert_eq!(client.app.drag.last(), Some(&DragEvent::Leave));
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.cancelled, 2, "the old press is over");

    // The pointer is theirs: it reaches the app, and their own press
    // starts a drag.
    client.app.pointer.clear();
    seat.input(InputEvent::PointerMove { x: x + 1, y });
    seat.input(InputEvent::PointerDown {
        x: x + 1,
        y,
        button,
    });
    client.roundtrip();
    assert!(
        client
            .app
            .pointer
            .iter()
            .any(|event| matches!(event, PointerEvent::Button(_, true))),
        "{:?}",
        client.app.pointer
    );
    let press = client.app.button_serial;
    start_drag(&mut client, &data, &surface, press);
    assert_eq!(client.app.cancelled, 2, "their drag runs");
    assert_eq!(client.app.drag.last(), Some(&DragEvent::Enter(31.0, 40.0)));
}

#[test]
fn an_apps_drag_dropped_on_another_app_is_offered_read_and_finished_through_the_compositor() {
    let seat = Seat::start(Viewport::default());
    let mut from = Client::connect(&seat.socket);
    let surface = open_red_window(&mut from);
    let data = data_device(&mut from);
    from.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    let mut to = Client::connect(&seat.socket);
    open_red_window(&mut to);
    let _device = data_device(&mut to);
    to.roundtrip();
    chord(&seat, "MetaLeft", "ArrowLeft");
    from.roundtrip();
    to.roundtrip();
    let windows = seat.with(|compositor| compositor.windows());
    let (right, left) = match windows.as_slice() {
        [first, second] if first.x > second.x => (first.clone(), second.clone()),
        [first, second] => (second.clone(), first.clone()),
        _ => panic!("two windows: {windows:?}"),
    };

    let (x, y) = at(&right, 30, 40);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    from.roundtrip();
    let serial = from.app.button_serial;
    start_drag(&mut from, &data, &surface, serial);
    from.app.copy_body = Some(URIS.to_vec());
    let (to_x, to_y) = at(&left, 50, 60);
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    to.roundtrip();
    assert_eq!(to.app.offered, ["text/uri-list"]);
    assert_eq!(to.app.drag.last(), Some(&DragEvent::Enter(50.0, 60.0)));
    let offer = to.app.drag_offer.clone().expect("offered");
    offer.accept(to.app.drag_serial, Some("text/uri-list".to_owned()));
    offer.set_actions(
        wl_data_device_manager::DndAction::Copy | wl_data_device_manager::DndAction::Move,
        wl_data_device_manager::DndAction::Move,
    );
    to.roundtrip();
    let moving = wl_data_device_manager::DndAction::Move.bits();
    assert_eq!(to.app.drag.last(), Some(&DragEvent::Action(moving)));
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
    to.roundtrip();
    assert_eq!(to.app.drag.last(), Some(&DragEvent::Drop));

    // The read goes to the dragging app, which writes its files.
    let (mut ours, theirs) = UnixStream::pair().expect("pair");
    offer.receive("text/uri-list".to_owned(), theirs.as_fd());
    drop(theirs);
    to.roundtrip();
    from.roundtrip();
    let mut read = Vec::new();
    ours.read_to_end(&mut read).expect("read");
    assert_eq!(read, URIS);
    offer.finish();
    to.roundtrip();
    from.roundtrip();
    assert_eq!((from.app.finished, from.app.cancelled), (1, 0));

    // An app that lets go of a drop it never finished took nothing: the
    // dragging app hears it was cancelled, so a move keeps its files.
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    from.roundtrip();
    let serial = from.app.button_serial;
    start_drag(&mut from, &data, &surface, serial);
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    to.roundtrip();
    let offer = to.app.drag_offer.clone().expect("offered again");
    offer.accept(to.app.drag_serial, Some("text/uri-list".to_owned()));
    offer.set_actions(
        wl_data_device_manager::DndAction::Move,
        wl_data_device_manager::DndAction::Move,
    );
    to.roundtrip();
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
    to.roundtrip();
    assert_eq!(to.app.drag.last(), Some(&DragEvent::Drop));
    offer.destroy();
    to.roundtrip();
    from.roundtrip();
    assert_eq!((from.app.finished, from.app.cancelled), (1, 1));
}

/// A desktop described as an app on its own sees it, its files in
/// `files_dir`.
fn shell_info(files_dir: PathBuf) -> ShellInfo {
    ShellInfo {
        theme: Theme::Mode(ColorScheme::Light),
        scheme: ColorScheme::Light,
        locked: hotseat_guest::shell::LockedTheme::default(),
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir,
        apps_count: 0,
        browser: String::new(),
        version: "0.0.0".to_owned(),
    }
}

/// Runs the built-in app `view` makes in a window on `seat`, on a thread
/// of its own, detached: it ends with the compositor. Returns its window,
/// titled `title`, once it opened, tiled to the left, then a red app's,
/// tiled to the right, which drags from its surface through `data`.
fn built_in_beside_an_app<V: window::AppView + 'static>(
    seat: &Seat,
    title: &str,
    view: impl FnOnce() -> V + Send + 'static,
) -> (
    WindowInfo,
    Client,
    wl_surface::WlSurface,
    (
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    WindowInfo,
) {
    let socket = seat.socket.clone();
    thread::spawn(move || {
        let stream = UnixStream::connect(&socket).expect("connects");
        let conn = wayland_client::Connection::from_socket(stream).expect("connection");
        let _ = window::run_on(&conn, view(), (600, 400));
    });
    let find = |title: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let windows = seat.with(|compositor| compositor.windows());
            if let Some(window) = windows.into_iter().find(|window| window.title == title) {
                return window;
            }
            assert!(Instant::now() < deadline, "{title} never opened");
            thread::sleep(Duration::from_millis(20));
        }
    };
    find(title);
    chord(seat, "MetaLeft", "ArrowLeft");
    let mut from = Client::connect(&seat.socket);
    let surface = open_red_window(&mut from);
    let data = data_device(&mut from);
    from.roundtrip();
    chord(seat, "MetaLeft", "ArrowRight");
    from.roundtrip();
    let windows = seat.with(|compositor| compositor.windows());
    let red = windows
        .iter()
        .find(|window| window.title != title)
        .expect("the app's window")
        .clone();
    (find(title), from, surface, data, red)
}

/// Drags `body` as a file list from the red app's window `red` to `to`,
/// and lets go once the built-in app there took the offer, as a move, on
/// its own thread.
fn drag_to_built_in(
    seat: &Seat,
    from: &mut Client,
    (surface, data, red): (
        &wl_surface::WlSurface,
        &(
            wl_data_device_manager::WlDataDeviceManager,
            wl_data_device::WlDataDevice,
        ),
        &WindowInfo,
    ),
    body: &[u8],
    (to_x, to_y): (u16, u16),
    chosen: wl_data_device_manager::DndAction,
) {
    let (x, y) = at(red, 30, 40);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    from.roundtrip();
    let serial = from.app.button_serial;
    from.app.copy_body = Some(body.to_vec());
    from.app.source_events.clear();
    start_drag(from, data, surface, serial);
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    let chosen = SourceEvent::Action(chosen.bits());
    assert!(waits_for(seat, from, |from| {
        from.app.source_events.last() == Some(&chosen)
    }));
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
}

#[test]
fn a_built_in_app_that_takes_no_files_lets_every_drop_go_unfinished() {
    let seat = Seat::start(Viewport::default());
    let (settings, mut from, surface, data, red) =
        built_in_beside_an_app(&seat, "Settings", || {
            let info = shell_info(PathBuf::from("/home/seat"));
            SettingsView::new(info, "seat".to_owned())
        });
    let to = at(&settings, 300, 200);

    // Settings takes the offer, but refuses the drop, of files or not: the
    // dragging app hears it was cancelled, so a move keeps its files.
    for (body, outcome) in [(b"not a file\r\n".as_slice(), (0, 1)), (URIS, (0, 2))] {
        let drag = (&surface, &data, &red);
        drag_to_built_in(
            &seat,
            &mut from,
            drag,
            body,
            to,
            wl_data_device_manager::DndAction::Move,
        );
        assert!(
            waits_for(&seat, &mut from, |from| {
                (from.app.finished, from.app.cancelled) == outcome
            }),
            "{:?} for {:?}",
            (from.app.finished, from.app.cancelled),
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn files_finishes_only_a_drop_whose_files_it_read_and_took() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let documents = home.0.join("Documents");
    let elsewhere = home.0.join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("folder");
    let dragged = elsewhere.join("report.txt");
    std::fs::write(&dragged, "report").expect("writes");
    let view_home = home.0.clone();
    let (files, mut from, surface, data, red) = built_in_beside_an_app(&seat, "Files", move || {
        FilesView::new(shell_info(view_home.clone()), view_home)
    });
    let to = at(&files, 500, 300);

    // What names no file is let go unfinished.
    let drag = (&surface, &data, &red);
    drag_to_built_in(
        &seat,
        &mut from,
        drag,
        b"not a file\r\n",
        to,
        wl_data_device_manager::DndAction::Move,
    );
    assert!(waits_for(&seat, &mut from, |from| from.app.cancelled == 1));
    assert_eq!(from.app.finished, 0);

    // A file Files moved into its folder is finished.
    let list = format!("file://{}\r\n", dragged.display()).into_bytes();
    drag_to_built_in(
        &seat,
        &mut from,
        drag,
        &list,
        to,
        wl_data_device_manager::DndAction::Move,
    );
    assert!(
        waits_for(&seat, &mut from, |from| from.app.finished == 1),
        "{:?}",
        (from.app.finished, from.app.cancelled)
    );
    assert_eq!(from.app.cancelled, 1);
    assert!(documents.join("report.txt").is_file());
    assert!(!dragged.exists());

    // One it can't take, gone before it is dropped, is let go unfinished.
    drag_to_built_in(
        &seat,
        &mut from,
        drag,
        &list,
        to,
        wl_data_device_manager::DndAction::Move,
    );
    assert!(waits_for(&seat, &mut from, |from| from.app.cancelled == 2));
    assert_eq!(from.app.finished, 1);
}

#[test]
fn the_image_viewer_takes_a_picture_dragged_in_only_as_a_copy() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let photo = home.0.join("photo.png");
    let picture = tiny_skia::Pixmap::new(4, 4).expect("pixmap");
    std::fs::write(&photo, picture.encode_png().expect("encodes")).expect("writes");
    let (viewer, mut from, surface, data, red) =
        built_in_beside_an_app(&seat, "Image Viewer", || {
            let info = shell_info(PathBuf::from("/home/seat"));
            ImageViewer::empty(ShellLink::offline(info))
        });
    let to = at(&viewer, 300, 200);

    // Offered a move, it asks for a copy, so the dragging app never takes
    // the picture away from where it is.
    let list = format!("file://{}\r\n", photo.display()).into_bytes();
    let drag = (&surface, &data, &red);
    drag_to_built_in(
        &seat,
        &mut from,
        drag,
        &list,
        to,
        wl_data_device_manager::DndAction::Copy,
    );
    assert!(
        waits_for(&seat, &mut from, |from| from.app.finished == 1),
        "{:?}",
        (from.app.finished, from.app.cancelled)
    );
    assert!(photo.is_file());
}

#[test]
fn an_app_a_held_drag_is_over_that_goes_away_hears_it_leave_and_the_drag_lets_go_cleanly() {
    let seat = Seat::start(Viewport::default());
    let mut from = Client::connect(&seat.socket);
    let surface = open_red_window(&mut from);
    let data = data_device(&mut from);
    from.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    let button = MouseButton::Left;

    // The app the drag is over unmaps its window, then a subsurface of
    // another window it is over is destroyed: each time it hears the drag
    // leave, the dragging app hears nothing takes it, and the drag let go
    // there is cancelled, never dropped on what went.
    for (round, gone) in ["unmapped", "destroyed"].into_iter().enumerate() {
        let mut to = Client::connect(&seat.socket);
        let (to_surface, _xdg, toplevel) = open_red_toplevel(&mut to);
        let _device = data_device(&mut to);
        to.roundtrip();
        chord(&seat, "MetaLeft", "ArrowLeft");
        from.roundtrip();
        to.roundtrip();
        let child = (gone == "destroyed").then(|| {
            let red = [0, 0, 255, 255].repeat(40 * 40);
            mapped_subsurface(
                &mut to,
                &to_surface,
                (40, 40, &red),
                1,
                wl_output::Transform::Normal,
            )
        });
        let windows = seat.with(|compositor| compositor.windows());
        let right = windows
            .iter()
            .max_by_key(|window| window.x)
            .expect("the dragging app's window")
            .clone();
        let left = windows
            .iter()
            .min_by_key(|window| window.x)
            .expect("the window dragged over")
            .clone();
        let (x, y) = at(&right, 30, 40);
        seat.input(InputEvent::PointerMove { x, y });
        seat.input(InputEvent::PointerDown { x, y, button });
        from.roundtrip();
        let serial = from.app.button_serial;
        start_drag(&mut from, &data, &surface, serial);
        let (to_x, to_y) = at(&left, 10, 10);
        seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
        to.roundtrip();
        assert_eq!(
            to.app.drag.last(),
            Some(&DragEvent::Enter(10.0, 10.0)),
            "{gone}"
        );
        let offer = to.app.drag_offer.clone().expect("offered");
        offer.accept(to.app.drag_serial, Some("text/uri-list".to_owned()));
        offer.set_actions(
            wl_data_device_manager::DndAction::Move,
            wl_data_device_manager::DndAction::Move,
        );
        to.roundtrip();
        from.roundtrip();
        assert_eq!(
            from.app.source_targets.last(),
            Some(&Some("text/uri-list".to_owned())),
            "{gone}"
        );

        match &child {
            Some(child) => child.destroy(),
            None => toplevel.destroy(),
        }
        to.roundtrip();
        from.roundtrip();
        assert_eq!(to.app.drag.last(), Some(&DragEvent::Leave), "{gone}");
        assert_eq!(from.app.source_targets.last(), Some(&None), "{gone}");

        seat.input(InputEvent::PointerUp {
            x: to_x,
            y: to_y,
            button,
        });
        assert!(
            waits_for(&seat, &mut from, |from| from.app.cancelled == round + 1),
            "{gone}: {:?}",
            (from.app.finished, from.app.cancelled)
        );
        to.roundtrip();
        assert!(!to.app.drag.contains(&DragEvent::Drop), "{gone}");
        assert_eq!(from.app.finished, 0, "{gone}");
        drop(to);
        from.roundtrip();
    }
}

/// Waits a little for the drag of `client`'s source to land.
fn landed(seat: &Seat, client: &mut Client, count: usize) -> bool {
    waits_for(seat, client, |client| client.app.finished >= count)
}

/// Waits a little, the compositor and `client` both running, for `done`.
fn waits_for(seat: &Seat, client: &mut Client, done: impl Fn(&Client) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        client.roundtrip();
        seat.with(|_| ());
        if done(client) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn files_an_app_drags_onto_the_desktop_move_there_into_a_folder_or_into_the_trash() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Desktop/Projects")).expect("folder");
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(home.0.join("Documents").join(name), name).expect("writes");
    }
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    assert!(window.x > 400, "{window:?}");

    // The Trash, then the folder, then the file, down the first column.
    let empty = (300, 400);
    let button = MouseButton::Left;
    for (count, (name, (to_x, to_y))) in [
        ("a.txt", empty),
        ("b.txt", desktop_icon(0)),
        ("c.txt", desktop_icon(1)),
    ]
    .into_iter()
    .enumerate()
    {
        let (x, y) = at(&window, 30, 40);
        seat.input(InputEvent::PointerMove { x, y });
        seat.input(InputEvent::PointerDown { x, y, button });
        client.roundtrip();
        let path = home.0.join("Documents").join(name);
        client.app.copy_body = Some(format!("file://{}\r\n", path.display()).into_bytes());
        let serial = client.app.button_serial;
        start_drag(&mut client, &data, &surface, serial);
        seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
        seat.input(InputEvent::PointerUp {
            x: to_x,
            y: to_y,
            button,
        });
        assert!(landed(&seat, &mut client, count + 1), "{name} landed");
        assert!(!path.exists(), "{name} moved");
    }
    assert_eq!(client.app.cancelled, 0);
    assert!(home.0.join("Desktop/a.txt").is_file());
    assert!(home.0.join(".local/share/Trash/files/b.txt").is_file());
    assert!(home.0.join("Desktop/Projects/c.txt").is_file());
    assert_eq!(toast(&seat), None);

    // Let go anywhere else, nothing moves.
    std::fs::write(home.0.join("Documents/d.txt"), "d").expect("writes");
    let (x, y) = at(&window, 30, 40);
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    let serial = client.app.button_serial;
    start_drag(&mut client, &data, &surface, serial);
    let bar = seat.with(|compositor| compositor.viewport().height) - 4;
    seat.input(InputEvent::PointerMove { x: 300, y: bar });
    seat.input(InputEvent::PointerUp {
        x: 300,
        y: bar,
        button,
    });
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1, "the taskbar takes no files");
    assert!(home.0.join("Documents/d.txt").is_file());
}

/// Drags the file at `path` out of `client`'s window, allowing only
/// `actions`, and lets go at `to`.
fn drag_file_to(
    seat: &Seat,
    client: &mut Client,
    data: &(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    (surface, window): (&wl_surface::WlSurface, &WindowInfo),
    (path, actions): (&std::path::Path, wl_data_device_manager::DndAction),
    to: (u16, u16),
) {
    let list = format!("file://{}\r\n", path.display()).into_bytes();
    drag_list_to(seat, client, data, (surface, window), (list, actions), to);
}

/// Drags the `text/uri-list` `list` out of `client`'s window, allowing
/// only `actions`, and lets go at `to`.
fn drag_list_to(
    seat: &Seat,
    client: &mut Client,
    data: &(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    ),
    (surface, window): (&wl_surface::WlSurface, &WindowInfo),
    (list, actions): (Vec<u8>, wl_data_device_manager::DndAction),
    (to_x, to_y): (u16, u16),
) {
    let (x, y) = at(window, 30, 40);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    client.roundtrip();
    client.app.copy_body = Some(list);
    let serial = client.app.button_serial;
    start_drag_allowing(client, data, surface, serial, actions);
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
}

#[test]
fn files_an_app_drags_onto_the_desktop_are_copied_unless_it_allows_a_move() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    let a = home.0.join("Documents/a.txt");
    std::fs::write(&a, "a").expect("writes");
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    let copy = wl_data_device_manager::DndAction::Copy;

    // Copied: the app hears so before it hears the drop taken.
    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&a, copy),
        (300, 400),
    );
    assert!(landed(&seat, &mut client, 1), "landed");
    assert_eq!(
        client.app.source_events,
        [SourceEvent::Action(copy.bits()), SourceEvent::DropPerformed]
    );
    assert_eq!(
        std::fs::read(home.0.join("Desktop/a.txt")).expect("copied"),
        b"a"
    );
    assert!(a.is_file(), "the app's file stays");

    // Only a move goes to the Trash.
    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&a, copy),
        desktop_icon(0),
    );
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1);
    assert!(a.is_file());
    assert!(!home.0.join(".local/share/Trash/files/a.txt").exists());

    // Allowed, it moves.
    let moving = wl_data_device_manager::DndAction::Move;
    client.app.source_events.clear();
    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&a, moving),
        (300, 400),
    );
    assert!(landed(&seat, &mut client, 2), "landed");
    assert_eq!(
        client.app.source_events,
        [
            SourceEvent::Action(moving.bits()),
            SourceEvent::DropPerformed
        ]
    );
    assert!(!a.exists(), "moved");
    assert_eq!(
        std::fs::read(home.0.join("Desktop/a 2.txt")).expect("moved"),
        b"a"
    );
}

#[test]
fn a_file_dragged_from_the_desktop_folder_onto_the_desktop_moves_to_where_it_is_let_go() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    let notes = home.0.join("Desktop/notes.md");
    let both = wl_data_device_manager::DndAction::Move | wl_data_device_manager::DndAction::Copy;

    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&notes, both),
        desktop_cell(1, 2),
    );
    assert!(landed(&seat, &mut client, 1), "landed");
    let names: Vec<_> = std::fs::read_dir(home.0.join("Desktop"))
        .expect("the desktop")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(names, ["notes.md"], "kept as it is");
    let layout = DesktopDir::new(&home.0, None, Vec::new(), "chromium".into()).load_layout();
    assert_eq!(layout.slots.get("notes.md"), Some(&[1, 2]));
    assert_eq!(toast(&seat), None);
}

#[test]
fn a_paste_on_the_desktop_is_done_off_the_compositor_thread_and_shown_once_done() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    let a = home.0.join("Documents/a.txt");
    std::fs::write(&a, "a").expect("writes");
    home.show(&seat);
    let (jobs_out, jobs) = unbounded();
    seat.with(move |compositor| {
        compositor.set_desktop_jobs(Box::new(move |job| {
            jobs_out.send(job).err().map(SendError::into_inner)
        }));
    });
    let paste = |body: String| {
        assert!(seat.with(move |compositor| {
            compositor.set_clipboard_as("x-special/gnome-copied-files", body.as_bytes())
        }));
        let (x, y, button) = (300, 400, MouseButton::Left);
        seat.input(InputEvent::PointerDown { x, y, button });
        seat.input(InputEvent::PointerUp { x, y, button });
        chord(&seat, "ControlLeft", "KeyV");
    };

    let cut = format!("cut\nfile://{}", a.display());
    paste(cut.clone());
    let job = jobs.try_recv().expect("handed off");
    assert!(a.is_file(), "nothing moved on the compositor's thread");
    // Pasted again before it lands, the cut is pasted once.
    chord(&seat, "ControlLeft", "KeyV");
    assert!(jobs.try_recv().is_err(), "once");
    let done = job.run();
    assert!(!a.exists());
    assert!(home.0.join("Desktop/a.txt").is_file());
    assert!(
        seat.with(|compositor| compositor.clipboard()).is_some(),
        "the cut holds until shown"
    );
    seat.with(move |compositor| compositor.finish_desktop_job(done));
    assert_eq!(seat.with(|compositor| compositor.clipboard()), None);
    assert_eq!(toast(&seat), None);

    // Too busy to take another, the desktop says so.
    seat.with(|compositor| compositor.set_desktop_jobs(Box::new(Some)));
    let notes = home.0.join("Desktop/notes.md");
    paste(format!("copy\nfile://{}", notes.display()));
    assert_eq!(
        toast(&seat).as_deref(),
        Some("Desktop is still busy with other files")
    );
}

#[test]
fn an_apps_drop_on_the_desktop_hears_it_finished_only_once_its_files_land() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    let a = home.0.join("Documents/a.txt");
    std::fs::write(&a, "a").expect("writes");
    home.show(&seat);
    let (jobs_out, jobs) = unbounded();
    seat.with(move |compositor| {
        compositor.set_desktop_jobs(Box::new(move |job| {
            jobs_out.send(job).err().map(SendError::into_inner)
        }));
    });
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    let moving = wl_data_device_manager::DndAction::Move;

    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&a, moving),
        (300, 400),
    );
    assert!(waits_for(&seat, &mut client, |_| !jobs.is_empty()));
    let job = jobs.try_recv().expect("handed off");
    client.roundtrip();
    assert_eq!(
        (client.app.finished, client.app.cancelled),
        (0, 0),
        "not yet"
    );
    assert!(a.is_file());
    let done = job.run();
    seat.with(move |compositor| compositor.finish_desktop_job(done));
    client.roundtrip();
    assert_eq!((client.app.finished, client.app.cancelled), (1, 0));
    assert!(!a.exists());
    assert!(home.0.join("Desktop/a.txt").is_file());

    // Refused for want of room, it never landed.
    let b = home.0.join("Documents/b.txt");
    std::fs::write(&b, "b").expect("writes");
    seat.with(|compositor| compositor.set_desktop_jobs(Box::new(Some)));
    drag_file_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (&b, moving),
        (300, 400),
    );
    assert!(waits_for(&seat, &mut client, |client| client.app.cancelled == 1));
    assert_eq!(client.app.finished, 1);
    assert!(b.is_file());
}

#[test]
fn an_apps_drop_into_a_desktop_folder_gone_before_it_lands_is_cancelled_and_moves_nothing() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Desktop/Projects")).expect("folder");
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    let paths: Vec<PathBuf> = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .map(|name| home.0.join("Documents").join(name))
        .collect();
    for path in &paths {
        std::fs::write(path, "x").expect("writes");
    }
    home.show(&seat);
    let (jobs_out, jobs) = unbounded();
    seat.with(move |compositor| {
        compositor.set_desktop_jobs(Box::new(move |job| {
            jobs_out.send(job).err().map(SendError::into_inner)
        }));
    });
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);

    // Three files let go on the folder, which goes before they land: the
    // batch fails as one, and the app hears it was cancelled, so its move
    // deletes nothing.
    let list = file_uri::uri_list(&paths);
    let moving = wl_data_device_manager::DndAction::Move;
    drag_list_to(
        &seat,
        &mut client,
        &data,
        (&surface, &window),
        (list, moving),
        desktop_icon(1),
    );
    assert!(waits_for(&seat, &mut client, |_| !jobs.is_empty()));
    let job = jobs.try_recv().expect("handed off");
    std::fs::remove_dir(home.0.join("Desktop/Projects")).expect("removes the folder");
    let done = job.run();
    seat.with(move |compositor| compositor.finish_desktop_job(done));
    client.roundtrip();
    assert_eq!((client.app.finished, client.app.cancelled), (0, 1));
    for path in &paths {
        assert!(path.is_file(), "{} stays", path.display());
    }
}

#[test]
fn an_apps_drop_on_the_desktop_that_lands_nothing_is_cancelled() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let outside = home.0.with_extension("outside.txt");
    std::fs::write(&outside, "elsewhere").expect("writes");
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let data = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    let moving = wl_data_device_manager::DndAction::Move;

    // Out of the home, it is refused: the app keeps its file.
    let drag = (&surface, &window);
    drag_file_to(
        &seat,
        &mut client,
        &data,
        drag,
        (&outside, moving),
        (300, 400),
    );
    assert!(waits_for(&seat, &mut client, |client| client.app.cancelled == 1));
    assert_eq!(client.app.finished, 0);
    assert!(outside.is_file());
    assert!(toast(&seat).is_some_and(|text| text.starts_with("Couldn't move")));

    // A list of web links names no file to put there.
    let links = b"https://example.test/a\r\nhttps://example.test/b\r\n".to_vec();
    drag_list_to(&seat, &mut client, &data, drag, (links, moving), (300, 400));
    assert!(waits_for(&seat, &mut client, |client| client.app.cancelled == 2));
    assert_eq!(client.app.finished, 0);
    std::fs::remove_file(&outside).expect("cleans up");
}

/// A home of its own with `Desktop/notes.md`, removed when dropped.
struct DesktopHome(PathBuf);

impl DesktopHome {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let home = std::env::temp_dir().join(format!(
            "hotseat-seat-desktop-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("Desktop")).expect("desktop");
        std::fs::write(home.join("Desktop/notes.md"), "notes").expect("writes");
        Self(home)
    }

    /// Shows its desktop on `seat`.
    fn show(&self, seat: &Seat) {
        let home = self.0.clone();
        seat.with(move |compositor| {
            compositor.set_desktop(DesktopDir::new(&home, None, Vec::new(), "chromium".into()));
        });
    }
}

impl Drop for DesktopHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The middle of the desktop icon in the first column's `row`th cell.
fn desktop_icon(row: i32) -> (u16, u16) {
    desktop_cell(0, row)
}

/// The middle of the desktop icon in the `column`th column's `row`th cell.
fn desktop_cell(column: i32, row: i32) -> (u16, u16) {
    let x = CARD_INSET + column * (DESKTOP_TILE_WIDTH + 8) + DESKTOP_TILE_WIDTH / 2;
    let y = CARD_INSET + row * (DESKTOP_TILE_HEIGHT + 8) + 30;
    (
        u16::try_from(x).expect("on screen"),
        u16::try_from(y).expect("on screen"),
    )
}

fn key(seat: &Seat, code: &str, down: bool) {
    let code = code.to_owned();
    seat.input(if down {
        InputEvent::KeyDown { keysym: 0, code }
    } else {
        InputEvent::KeyUp { keysym: 0, code }
    });
}

fn chord(seat: &Seat, modifier: &str, code: &str) {
    key(seat, modifier, true);
    key(seat, code, true);
    key(seat, code, false);
    key(seat, modifier, false);
}

#[test]
fn a_desktop_icon_dragged_onto_a_window_drops_there_as_its_file() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let _device = data_device(&mut client);
    client.roundtrip();
    // Snapped to the right half, clear of the icons.
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);
    assert!(window.x > 200, "{window:?}");

    // The Trash first, then the file: pressed, carried and let go over
    // the window.
    let (x, y) = desktop_icon(1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    let (to_x, to_y) = at(&window, 30, 40);
    seat.input(InputEvent::PointerMove {
        x: x + 20,
        y: y + 20,
    });
    seat.input(InputEvent::PointerMove { x: to_x, y: to_y });
    seat.input(InputEvent::PointerUp {
        x: to_x,
        y: to_y,
        button,
    });
    client.roundtrip();
    assert_eq!(client.app.offered, ["text/uri-list"]);
    let offer = client.app.drag_offer.clone().expect("a drag offer");
    offer.accept(client.app.drag_serial, Some("text/uri-list".to_owned()));
    offer.set_actions(
        wl_data_device_manager::DndAction::Copy,
        wl_data_device_manager::DndAction::Copy,
    );
    client.roundtrip();
    let expected = format!("file://{}\r\n", home.0.join("Desktop/notes.md").display());
    assert_eq!(
        String::from_utf8(paste(&mut client, &offer, "text/uri-list")).expect("utf-8"),
        expected
    );
    offer.finish();
    client.roundtrip();
    assert!(
        home.0.join("Desktop/notes.md").exists(),
        "copied, not moved"
    );
}

#[test]
fn a_desktop_rename_copies_to_the_host_and_pastes_its_clipboard() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    let (x, y) = desktop_icon(1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    key(&seat, "F2", true);
    key(&seat, "F2", false);
    // The name's stem is selected: copied, the host hears it.
    chord(&seat, "ControlLeft", "KeyC");
    assert_eq!(
        copied(&seat, &mut client).map(|(_, text)| text),
        Some(b"notes".to_vec())
    );
    // The host's text pastes in its place, and Enter renames the file.
    seat.with(|compositor| compositor.set_clipboard(b"draft\nignored"));
    chord(&seat, "ControlLeft", "KeyV");
    key(&seat, "Enter", true);
    key(&seat, "Enter", false);
    assert!(home.0.join("Desktop/draft.md").exists());
    assert!(!home.0.join("Desktop/notes.md").exists());
}

#[test]
fn a_desktop_change_that_fails_says_so_in_a_toast() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::write(home.0.join("Desktop/taken.md"), "taken").expect("writes");
    home.show(&seat);
    assert_eq!(
        seat.with(|compositor| compositor.toast().map(str::to_owned)),
        None
    );
    let (x, y) = desktop_icon(1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    key(&seat, "F2", true);
    key(&seat, "F2", false);
    // The stem is selected: typed over, the new name is taken.
    seat.with(|compositor| compositor.type_text("taken"))
        .expect("types");
    key(&seat, "Enter", true);
    key(&seat, "Enter", false);
    assert_eq!(
        seat.with(|compositor| compositor.toast().map(str::to_owned)),
        Some("Couldn't rename \u{201c}notes.md\u{201d}".to_owned())
    );
    assert_eq!(
        std::fs::read_to_string(home.0.join("Desktop/taken.md")).expect("kept"),
        "taken"
    );
    assert!(home.0.join("Desktop/notes.md").exists());
}

/// Presses and lets go of `code`.
fn tap(seat: &Seat, code: &str) {
    key(seat, code, true);
    key(seat, code, false);
}

/// Opens the context menu at `x`, `y` and picks its `nth` item, from 1,
/// with the keyboard.
fn pick_from_menu(seat: &Seat, (x, y): (u16, u16), nth: usize) {
    let button = MouseButton::Right;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    for _ in 0..nth {
        tap(seat, "ArrowDown");
    }
    tap(seat, "Enter");
}

fn toast(seat: &Seat) -> Option<String> {
    seat.with(|compositor| compositor.toast().map(str::to_owned))
}

#[test]
fn files_copied_on_the_desktop_paste_in_an_app_and_an_apps_cut_pastes_on_the_desktop_once() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    std::fs::create_dir_all(home.0.join("Documents")).expect("files");
    std::fs::write(home.0.join("Documents/a.txt"), "a").expect("writes");
    home.show(&seat);
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let (manager, device) = data_device(&mut client);
    client.roundtrip();
    chord(&seat, "MetaLeft", "ArrowRight");
    client.roundtrip();
    let window = only_window(&seat);

    // Copied on the desktop, the file pastes in the app as a copy.
    let (x, y) = desktop_icon(1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    chord(&seat, "ControlLeft", "KeyC");
    let notes = format!("file://{}", home.0.join("Desktop/notes.md").display());
    assert_eq!(
        copied(&seat, &mut client),
        Some((
            "text/uri-list".to_owned(),
            format!("{notes}\r\n").into_bytes()
        ))
    );
    let (x, y) = at(&window, 30, 40);
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    client.roundtrip();
    assert_eq!(
        client.app.offered,
        ["text/uri-list", "x-special/gnome-copied-files"]
    );
    let offer = client.app.selection.clone().expect("offered");
    assert_eq!(
        paste(&mut client, &offer, "x-special/gnome-copied-files"),
        format!("copy\n{notes}").into_bytes()
    );

    // Cut in the app, a file pastes on the desktop, moved, and the
    // clipboard empties.
    let a = home.0.join("Documents/a.txt");
    client.app.copy_body = Some(format!("cut\nfile://{}", a.display()).into_bytes());
    let source = manager.create_data_source(&client.queue.handle(), ());
    source.offer("x-special/gnome-copied-files".to_owned());
    source.offer("text/uri-list".to_owned());
    device.set_selection(Some(&source), client.app.keyboard_serial);
    client.roundtrip();
    assert!(copied(&seat, &mut client).is_some(), "the host hears it");
    seat.input(InputEvent::PointerDown {
        x: 300,
        y: 400,
        button,
    });
    seat.input(InputEvent::PointerUp {
        x: 300,
        y: 400,
        button,
    });
    chord(&seat, "ControlLeft", "KeyV");
    assert!(home.0.join("Desktop/a.txt").is_file());
    assert!(!a.exists());
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1, "the app's cut is gone");
    assert_eq!(seat.with(|compositor| compositor.clipboard()), None);
    // Pasting again pastes nothing.
    chord(&seat, "ControlLeft", "KeyV");
    assert_eq!(toast(&seat), None);
}

#[test]
fn files_too_many_to_copy_say_so_and_leave_nothing_older_to_paste() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    seat.with(|compositor| compositor.set_clipboard(b"older"));
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let (manager, device) = data_device(&mut client);
    client.roundtrip();
    let lines = "\nfile:///x".repeat(file_uri::MAX_LIST_PATHS + 1);
    client.app.copy_body = Some(format!("cut{lines}").into_bytes());
    let source = manager.create_data_source(&client.queue.handle(), ());
    source.offer("x-special/gnome-copied-files".to_owned());
    device.set_selection(Some(&source), client.app.keyboard_serial);
    let deadline = Instant::now() + Duration::from_secs(2);
    while toast(&seat).is_none() {
        assert!(Instant::now() < deadline, "no toast");
        client.roundtrip();
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        toast(&seat).as_deref(),
        Some("Couldn't copy: too many items")
    );
    client.roundtrip();
    assert_eq!(client.app.cancelled, 1, "the app's copy is gone");
    assert_eq!(seat.with(|compositor| compositor.clipboard()), None);
}

#[test]
fn open_in_terminal_starts_a_terminal_in_a_real_folder_and_refuses_a_linked_one() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let desktop = home.0.join("Desktop");
    std::fs::create_dir_all(desktop.join("real")).expect("folder");
    std::os::unix::fs::symlink(desktop.join("real"), desktop.join("alias")).expect("symlink");
    home.show(&seat);
    // The Trash, then `alias`, `real` and `notes.md` down the first column;
    // a folder's second item opens a terminal in it.
    pick_from_menu(&seat, desktop_icon(2), 2);
    assert_eq!(
        seat.launched.recv_timeout(Duration::from_secs(1)),
        Ok(format!(
            "foot --working-directory {} /bin/bash",
            desktop.join("real").display()
        ))
    );
    assert_eq!(toast(&seat), None);
    // Through a link, which its menu doesn't offer, out of the home, or at
    // a file, it never starts.
    for refused in [
        desktop.join("alias"),
        std::env::temp_dir(),
        desktop.join("notes.md"),
    ] {
        let opened = seat.with(move |compositor| compositor.open_terminal(&refused));
        assert!(opened.is_err());
    }
    assert!(seat.launched.try_recv().is_err(), "nothing started");
}

#[test]
fn space_shows_a_desktop_folder_in_quick_look_and_nothing_through_a_link() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let desktop = home.0.join("Desktop");
    std::fs::create_dir_all(desktop.join("real")).expect("folder");
    std::os::unix::fs::symlink(desktop.join("real"), desktop.join("alias")).expect("symlink");
    home.show(&seat);
    // The Trash, then `alias`, `real` and `notes.md` down the first column.
    let (x, y) = desktop_icon(2);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    tap(&seat, "Space");
    let started = seat
        .launched
        .recv_timeout(Duration::from_secs(1))
        .expect("started");
    assert!(
        started.ends_with(&format!(" preview {}", desktop.join("real").display())),
        "{started}"
    );
    assert_eq!(toast(&seat), None);
    // Through a link on the way, or out of the home, it never starts.
    for refused in [desktop.join("alias/inner"), std::env::temp_dir()] {
        let shown = seat.with(move |compositor| compositor.preview(&refused));
        assert!(shown.is_err());
    }
    assert!(seat.launched.try_recv().is_err(), "nothing started");
}

#[test]
fn a_new_text_file_on_the_desktop_is_named_in_place() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let empty = (640, 400);
    // The desktop's second item makes a text file, whose name is edited.
    pick_from_menu(&seat, empty, 2);
    assert!(home.0.join("Desktop/Untitled.txt").is_file());
    tap(&seat, "Escape");
    pick_from_menu(&seat, empty, 2);
    // "Untitled 2" is selected, so typing replaces it and keeps `.txt`.
    seat.with(|compositor| compositor.type_text("todo"))
        .expect("types");
    tap(&seat, "Enter");
    assert!(home.0.join("Desktop/todo.txt").is_file());
    assert!(home.0.join("Desktop/Untitled.txt").is_file());
    assert!(!home.0.join("Desktop/Untitled 2.txt").exists());
}

#[test]
fn alt_enter_shows_an_icons_properties_until_escape() {
    use std::os::unix::fs::PermissionsExt;

    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let notes = home.0.join("Desktop/notes.md");
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o640)).expect("chmod");
    home.show(&seat);
    let (x, y) = desktop_icon(1);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
    chord(&seat, "AltLeft", "Enter");
    let shown = || seat.with(|compositor| compositor.desktop_properties().cloned());
    let properties = shown().expect("shown");
    assert_eq!(
        (
            properties.name.as_str(),
            properties.kind.as_str(),
            properties.size.as_str(),
            properties.permissions.as_str(),
        ),
        ("notes.md", "MD document", "5 bytes", "rw-r-----")
    );
    assert_eq!(
        properties.location,
        home.0.join("Desktop").to_string_lossy()
    );
    tap(&seat, "Escape");
    assert_eq!(shown(), None);
}

#[test]
fn a_shortcut_opened_from_files_starts_its_app_as_the_desktop_does() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let files = home.0.join("Documents");
    std::fs::create_dir_all(&files).expect("files");
    let entry = |exec: &str| format!("[Desktop Entry]\nType=Application\nName=App\nExec={exec}\n");
    std::fs::write(
        files.join("calc.desktop"),
        entry("gnome-calculator --mode basic"),
    )
    .expect("writes");
    std::fs::write(files.join("web.desktop"), entry("chromium %U")).expect("writes");
    let open = |name: &str| {
        let path = files.join(name);
        seat.with(move |compositor| compositor.open_file(&path, None))
            .expect("opens");
        seat.launched
            .recv_timeout(Duration::from_secs(1))
            .expect("started")
    };
    assert_eq!(open("calc.desktop"), "gnome-calculator --mode basic");
    // The browser starts as the Seat's, with its flags.
    assert_eq!(open("web.desktop"), "browser");
}

#[test]
fn a_folder_opened_by_its_path_opens_in_files() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let reports = home.0.join("Documents/Reports");
    std::fs::create_dir_all(&reports).expect("folder");
    let path = reports.clone();
    seat.with(move |compositor| compositor.open_file(&path, None))
        .expect("opens");
    let started = seat
        .launched
        .recv_timeout(Duration::from_secs(1))
        .expect("started");
    assert!(
        started.ends_with(&format!(" files --dir {}", reports.display())),
        "{started}"
    );
}

#[test]
fn a_drop_lands_on_an_app_that_never_answers_and_a_new_one_ends_the_last() {
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let _device = data_device(&mut client);
    client.roundtrip();
    let (x, y) = at(&only_window(&seat), 10, 10);

    assert!(seat.with(move |compositor| compositor.drop_files(x, y, URIS)));
    client.roundtrip();
    // A new drop before the app answered: the first leaves, unfinished.
    assert!(seat.with(move |compositor| compositor.drop_files(x, y, URIS)));
    client.roundtrip();
    let entered = |drag: &[DragEvent]| {
        drag.iter()
            .filter(|event| matches!(event, DragEvent::Enter(..)))
            .count()
    };
    assert_eq!(entered(&client.app.drag), 2);
    assert!(client.app.drag.contains(&DragEvent::Leave));
    assert!(!client.app.drag.contains(&DragEvent::Drop));

    // Silence from the app: the drop lands anyway, shortly.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !client.app.drag.contains(&DragEvent::Drop) {
        assert!(Instant::now() < deadline, "the drop never landed");
        thread::sleep(Duration::from_millis(20));
        seat.with(|_| ());
        client.roundtrip();
    }
    let offer = client.app.drag_offer.clone().expect("a drag offer");
    assert_eq!(paste(&mut client, &offer, "text/uri-list"), URIS);
}

/// A subsurface over the top-left corner of `parent`, drawn from a
/// `width` by `height` buffer of `bgra` pixels at `scale` and `transform`.
fn mapped_subsurface(
    client: &mut Client,
    parent: &wl_surface::WlSurface,
    (width, height, bgra): (i32, i32, &[u8]),
    scale: i32,
    transform: wl_output::Transform,
) -> wl_surface::WlSurface {
    let qh = client.queue.handle();
    let subcompositor: wl_subcompositor::WlSubcompositor =
        client.globals.bind(&qh, 1..=1, ()).expect("subcompositor");
    let child = client.compositor.create_surface(&qh, ());
    subcompositor.get_subsurface(&child, parent, &qh, ());
    child.set_buffer_scale(scale);
    child.set_buffer_transform(transform);
    let buffer = client.buffer_of(width, height, bgra);
    child.attach(Some(&buffer), 0, 0);
    child.damage_buffer(0, 0, width, height);
    child.commit();
    parent.commit();
    client.roundtrip();
    child
}

/// `width` by `height` BGRA pixels: `left` in columns before `split`, and
/// `right` from it.
fn halves(width: i32, height: i32, split: i32, left: [u8; 4], right: [u8; 4]) -> Vec<u8> {
    (0..width * height)
        .flat_map(|index| if index % width < split { left } else { right })
        .collect()
}

#[test]
fn a_window_of_several_surfaces_shows_what_changed_with_its_subsurfaces_still_over_it() {
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const YELLOW: [u8; 4] = [255, 255, 0, 255];
    let bgra = |[red, green, blue, alpha]: [u8; 4]| [blue, green, red, alpha];
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    let child = mapped_subsurface(
        &mut client,
        &parent,
        (100, 100, &bgra(GREEN).repeat(100 * 100)),
        1,
        wl_output::Transform::Normal,
    );
    let shown = |x, y| {
        let (width, rgba) = screen(&seat);
        let (x, y) = at(&window, x, y);
        pixel(&rgba, width, x.into(), y.into())
    };

    // The app paints its window blue, changing only a square across the
    // subsurface's corner.
    let (width, height) = client.app.configured.expect("configured");
    let blue = client.buffer_of(
        width,
        height,
        &bgra(BLUE).repeat(usize::try_from(width * height).expect("size")),
    );
    parent.attach(Some(&blue), 0, 0);
    parent.damage_buffer(50, 50, 100, 100);
    parent.commit();
    client.roundtrip();
    assert_eq!(shown(120, 120), BLUE, "what changed");
    assert_eq!(shown(60, 60), GREEN, "the subsurface stays over it");
    assert_eq!(shown(10, 10), GREEN);
    assert_eq!(shown(200, 200), RED, "what didn't change keeps its pixels");

    // The subsurface changes in part, over the window as it is now.
    let yellow = client.buffer_of(100, 100, &bgra(YELLOW).repeat(100 * 100));
    child.attach(Some(&yellow), 0, 0);
    child.damage_buffer(0, 0, 30, 30);
    child.commit();
    client.roundtrip();
    assert_eq!(shown(10, 10), YELLOW);
    assert_eq!(shown(60, 60), GREEN);
    assert_eq!(shown(120, 120), BLUE);
    assert_eq!(shown(200, 200), RED);
}

#[test]
fn a_subsurface_takes_the_pointer_only_inside_its_input_region() {
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    let child = mapped_subsurface(
        &mut client,
        &parent,
        (100, 100, &GREEN.repeat(100 * 100)),
        1,
        wl_output::Transform::Normal,
    );
    let qh = client.queue.handle();
    // Where the pointer goes in at a point of the window, coming from far
    // off it, so each point is entered anew.
    let entered = |client: &mut Client, x: i32, y: i32| {
        let (fx, fy) = at(&window, 300, 300);
        seat.input(InputEvent::PointerMove { x: fx, y: fy });
        let (x, y) = at(&window, x, y);
        seat.input(InputEvent::PointerMove { x, y });
        client.roundtrip();
        client.app.entered.clone().expect("entered")
    };
    assert_eq!(entered(&mut client, 50, 50), child, "all of it by default");

    // An empty region lets every press through to the window under it.
    let empty = client.compositor.create_region(&qh, ());
    child.set_input_region(Some(&empty));
    child.commit();
    client.roundtrip();
    assert_eq!(entered(&mut client, 50, 50), parent);
    let (x, y) = at(&window, 50, 50);
    client.app.pointer.clear();
    seat.input(InputEvent::PointerDown {
        x,
        y,
        button: MouseButton::Left,
    });
    client.roundtrip();
    assert_eq!(client.app.entered.as_ref(), Some(&parent));
    assert!(
        client
            .app
            .pointer
            .contains(&PointerEvent::Button(0x110, true)),
        "{:?}",
        client.app.pointer
    );
    seat.input(InputEvent::PointerUp {
        x,
        y,
        button: MouseButton::Left,
    });

    // The left half, with a hole carved in it, takes the pointer; the rest
    // passes it through.
    let half = client.compositor.create_region(&qh, ());
    half.add(0, 0, 50, 100);
    half.subtract(10, 10, 10, 10);
    child.set_input_region(Some(&half));
    child.commit();
    // Changed after it was set, the region changes no surface.
    half.add(50, 0, 50, 100);
    client.roundtrip();
    assert_eq!(entered(&mut client, 25, 50), child);
    assert_eq!(entered(&mut client, 75, 50), parent, "outside the region");
    assert_eq!(entered(&mut client, 15, 15), parent, "in the hole");
    assert_eq!(entered(&mut client, 150, 50), parent, "outside the surface");

    // No region again: all of it.
    child.set_input_region(None);
    child.commit();
    client.roundtrip();
    assert_eq!(entered(&mut client, 75, 50), child);
    assert_eq!(entered(&mut client, 15, 15), child);
}

#[test]
fn a_scaled_buffer_is_drawn_and_pointed_at_in_surface_pixels() {
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    // 200 by 200 buffer pixels at scale 2: a 100 by 100 surface.
    let child = mapped_subsurface(
        &mut client,
        &parent,
        (200, 200, &GREEN.repeat(200 * 200)),
        2,
        wl_output::Transform::Normal,
    );
    let (width, rgba) = screen(&seat);
    let shown = |x, y| {
        let (x, y) = at(&window, x, y);
        pixel(&rgba, width, x.into(), y.into())
    };
    assert_eq!(shown(10, 10), [0, 255, 0, 255]);
    assert_eq!(shown(99, 99), [0, 255, 0, 255]);
    assert_eq!(shown(100, 50), [255, 0, 0, 255], "the surface is 100 wide");
    assert_eq!(shown(50, 100), [255, 0, 0, 255], "and 100 high");
    assert_eq!(shown(150, 150), [255, 0, 0, 255]);

    // The pointer is on it up to its edge, in surface pixels, and on the
    // window beyond.
    let (x, y) = at(&window, 99, 99);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();
    assert_eq!(client.app.entered.as_ref(), Some(&child));
    assert!(
        client.app.pointer.ends_with(&[
            PointerEvent::Enter(99.0, 99.0),
            PointerEvent::Motion(99.0, 99.0)
        ]),
        "{:?}",
        client.app.pointer
    );
    let (x, y) = at(&window, 150, 40);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();
    assert_eq!(client.app.entered.as_ref(), Some(&parent));
    assert!(
        client.app.pointer.ends_with(&[
            PointerEvent::Enter(150.0, 40.0),
            PointerEvent::Motion(150.0, 40.0)
        ]),
        "{:?}",
        client.app.pointer
    );

    // A buffer whose sides aren't multiples of its scale is refused.
    let mut bad = Client::connect(&seat.socket);
    let qh = bad.queue.handle();
    let surface = bad.compositor.create_surface(&qh, ());
    surface.set_buffer_scale(2);
    let buffer = bad.buffer(201, 200, GREEN);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    assert!(bad.queue.roundtrip(&mut bad.app).is_err());
    let error = bad.conn.protocol_error().expect("protocol error");
    assert_eq!(error.code, wl_surface::Error::InvalidSize as u32);
    assert_eq!(error.object_interface, "wl_surface");
}

#[test]
fn a_turned_buffer_is_drawn_turned_with_its_damage_in_place() {
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    // A 40 by 20 buffer, blue then green, turned a quarter: a 20 by 40
    // surface, blue on top.
    let child = mapped_subsurface(
        &mut client,
        &parent,
        (40, 20, &halves(40, 20, 20, BLUE, GREEN)),
        1,
        wl_output::Transform::_90,
    );
    let shown = |seat: &Seat, x, y| {
        let (width, rgba) = screen(seat);
        let (x, y) = at(&window, x, y);
        pixel(&rgba, width, x.into(), y.into())
    };
    assert_eq!(shown(&seat, 10, 10), [0, 0, 255, 255]);
    assert_eq!(shown(&seat, 10, 30), [0, 255, 0, 255]);
    assert_eq!(
        shown(&seat, 30, 10),
        [255, 0, 0, 255],
        "the surface is 20 wide"
    );
    assert_eq!(shown(&seat, 10, 45), [255, 0, 0, 255], "and 40 high");

    // The buffer's right half turns white, damaged in buffer pixels: the
    // surface's bottom half is redrawn.
    let buffer = client.buffer_of(40, 20, &halves(40, 20, 20, BLUE, WHITE));
    child.attach(Some(&buffer), 0, 0);
    child.damage_buffer(20, 0, 20, 20);
    child.commit();
    client.roundtrip();
    assert_eq!(shown(&seat, 10, 30), [255, 255, 255, 255]);
    assert_eq!(shown(&seat, 10, 10), [0, 0, 255, 255]);

    // The pointer's coordinates are the surface's.
    let (x, y) = at(&window, 15, 35);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();
    assert_eq!(client.app.entered.as_ref(), Some(&child));
    assert!(
        client.app.pointer.ends_with(&[
            PointerEvent::Enter(15.0, 35.0),
            PointerEvent::Motion(15.0, 35.0)
        ]),
        "{:?}",
        client.app.pointer
    );
}

#[test]
fn an_apps_damage_alone_is_redrawn_and_the_rest_keeps_its_pixels() {
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];
    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    let window = only_window(&seat);
    let (width, height) = client.app.configured.expect("configured");
    let shown = |seat: &Seat, x, y| {
        let (screen_width, rgba) = screen(seat);
        let (x, y) = at(&window, x, y);
        pixel(&rgba, screen_width, x.into(), y.into())
    };
    // The left half turns white, damaged alone; then a corner of it red
    // again, twice, as an app's caret or scroll redraws a part.
    let buffer = client.buffer_of(width, height, &halves(width, height, 40, WHITE, RED));
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, 40, height);
    surface.commit();
    client.roundtrip();
    assert_eq!(shown(&seat, 10, 10), [255, 255, 255, 255]);
    assert_eq!(shown(&seat, 60, 10), [255, 0, 0, 255]);
    for _ in 0..2 {
        let buffer = client.buffer_of(width, height, &halves(width, height, 20, RED, WHITE));
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 20, 20);
        surface.commit();
        client.roundtrip();
    }
    assert_eq!(shown(&seat, 10, 10), [255, 0, 0, 255], "the damage");
    assert_eq!(shown(&seat, 30, 10), [255, 255, 255, 255], "beside it");
    assert_eq!(shown(&seat, 10, 30), [255, 255, 255, 255], "below it");
    assert_eq!(shown(&seat, 60, 10), [255, 0, 0, 255], "the untouched half");
}

#[test]
fn a_2x_screen_takes_2x_buffers_and_streams_every_pixel_of_them() {
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];
    // Asked at 1.75, the screen is drawn at 2x (640x400 -> 1280x800 buffer).
    let seat = Seat::start(Viewport {
        width: 640,
        height: 400,
        dpr: 1.75,
    });
    let StreamFrame::Config { viewport, .. } = seat.with(|compositor| compositor.config_frame())
    else {
        panic!("not a config");
    };
    assert_eq!((viewport.width, viewport.height), (640, 400));
    assert!((viewport.dpr - 2.0).abs() < f32::EPSILON, "{viewport:?}");
    let mut client = Client::connect(&seat.socket);
    assert_eq!(client.app.output, Some((1280, 800)), "a mode in pixels");
    assert_eq!(client.app.output_scale, Some(2));

    let qh = client.queue.handle();
    let surface = client.compositor.create_surface(&qh, ());
    client.roundtrip();
    assert_eq!(
        client.app.preferred_scale,
        Some(2),
        "every surface hears preferred_buffer_scale on creation"
    );
    let xdg = client.wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    surface.commit();
    client.roundtrip();
    let (width, height) = client.app.configured.expect("configured");
    assert!(width <= 640 && height <= 400, "configured in screen pixels");
    // Buffer columns alternate green and red: drawn 1:1, each stays apart.
    let (buffer_width, buffer_height) = (2 * width, 2 * height);
    let stripes: Vec<u8> = (0..buffer_width * buffer_height)
        .flat_map(|index| if index % 2 == 0 { GREEN } else { RED })
        .collect();
    let buffer = client.buffer_of(buffer_width, buffer_height, &stripes);
    surface.set_buffer_scale(2);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, buffer_width, buffer_height);
    surface.commit();
    client.roundtrip();
    assert_eq!(client.app.preferred_scale, Some(2));
    let window = only_window(&seat);
    assert_eq!(
        (window.width, window.height),
        (
            u32::try_from(width).expect("w"),
            u32::try_from(height).expect("h")
        ),
        "windows are placed in screen pixels, unframed as the app asked for no decoration"
    );

    // A lossless tile, in the frame's pixels, shows both columns of every
    // screen pixel.
    let (left, top) = (2 * (window.x + 20), 2 * (window.y + 20));
    let stripe = [[0, 255, 0, 255], [255, 0, 0, 255]];
    assert_eq!(
        streamed(&seat, &[(left, top), (left + 1, top)], &stripe),
        stripe,
        "the buffer's own pixels reach the viewer"
    );

    // Damage in buffer pixels is redrawn whole: its last pixel too.
    let blue = [255, 0, 0, 255].repeat(usize::try_from(buffer_width * buffer_height).expect("len"));
    let buffer = client.buffer_of(buffer_width, buffer_height, &blue);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, 40, 40);
    surface.commit();
    client.roundtrip();
    let corner = (2 * window.x + 39, 2 * window.y + 39);
    let shown = [[0, 0, 255, 255]];
    assert_eq!(streamed(&seat, &[corner], &shown), shown, "the far corner");
    drop((toplevel, xdg, surface));
}

#[test]
fn a_resized_screen_changes_its_scale_with_its_size() {
    let size = |width, height, dpr| Viewport { width, height, dpr };
    // Too large for 2x, the screen is drawn at 1x.
    let seat = Seat::start(size(3000, 2000, 2.0));
    let mut client = Client::connect(&seat.socket);
    let surface = open_red_window(&mut client);
    assert_eq!(client.app.output, Some((3000, 2000)));
    assert_eq!(client.app.output_scale, Some(1));
    assert_eq!(client.app.preferred_scale, Some(1));
    for (viewport, mode, scale) in [
        (size(1280, 800, 2.0), (2560, 1600), 2),
        // Equal physical pixels across a 2x -> 1x transition still rescales cleanly.
        (size(2560, 1600, 1.0), (2560, 1600), 1),
        (size(1280, 800, 2.0), (2560, 1600), 2),
        (size(1280, 800, 1.0), (1280, 800), 1),
    ] {
        assert!(seat.with(move |compositor| compositor.resize(viewport)));
        client.roundtrip();
        assert_eq!(client.app.output, Some(mode), "{viewport:?}");
        assert_eq!(client.app.output_scale, Some(scale), "{viewport:?}");
        assert_eq!(client.app.preferred_scale, Some(scale), "{viewport:?}");
    }
    drop(surface);
}

/// The colors at `points`, in the frame's pixels, of the first tile
/// streamed within 20 seconds that covers them all and shows `expected`,
/// or else of the last that covers them.
fn streamed<const N: usize>(
    seat: &Seat,
    points: &[(i32, i32); N],
    expected: &[[u8; 4]; N],
) -> [[u8; 4]; N] {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut shown = [[0; 4]; N];
    while shown != *expected && Instant::now() < deadline {
        let Ok(StreamFrame::Tile {
            x,
            y,
            width,
            height,
            webp,
        }) = seat.stream.recv_timeout(Duration::from_millis(500))
        else {
            continue;
        };
        let inside = |&(px, py): &(i32, i32)| {
            let (tx, ty) = (px - i32::from(x), py - i32::from(y));
            (0..i32::from(width)).contains(&tx) && (0..i32::from(height)).contains(&ty)
        };
        if points.iter().all(inside) {
            let (tile_width, _, rgba) = decode_webp(&webp);
            shown = points
                .map(|(px, py)| pixel(&rgba, tile_width, px - i32::from(x), py - i32::from(y)));
        }
    }
    shown
}

/// Whether a tile streamed within 10 seconds shows `strip`, in the frame's
/// pixels, with a step between pixels side by side of over 3/4 of its
/// range of light: a buffer stretched to twice its size steps by half of
/// it at most.
fn steps_sharply(seat: &Seat, (columns, rows): &(Range<i32>, Range<i32>)) -> bool {
    let luma = |[r, g, b, _]: [u8; 4]| 3 * i32::from(r) + 6 * i32::from(g) + i32::from(b);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let Ok(StreamFrame::Tile {
            x,
            y,
            width,
            height,
            webp,
        }) = seat.stream.recv_timeout(Duration::from_millis(200))
        else {
            continue;
        };
        let (x, y) = (i32::from(x), i32::from(y));
        let covers = x <= columns.start
            && y <= rows.start
            && x + i32::from(width) >= columns.end
            && y + i32::from(height) >= rows.end;
        if !covers {
            continue;
        }
        let (tile_width, _, rgba) = decode_webp(&webp);
        let shade = |px: i32, py: i32| luma(pixel(&rgba, tile_width, px - x, py - y));
        let (mut low, mut high, mut step) = (i32::MAX, 0, 0);
        for py in rows.clone() {
            for px in columns.clone() {
                let here = shade(px, py);
                low = low.min(here);
                high = high.max(here);
                step = step.max((shade(px + 1, py) - here).abs());
            }
        }
        if 4 * step > 3 * (high - low) {
            return true;
        }
    }
    false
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
        seat.input(InputEvent::Wheel {
            x,
            y,
            dx: 1,
            dy: 1,
            continuous: true,
        });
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

#[test]
fn an_app_names_a_standard_cursor_and_viewers_get_its_css_name() {
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;

    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    open_red_window(&mut client);
    let window = only_window(&seat);
    let (x, y) = at(&window, 30, 30);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();

    let qh = client.queue.handle();
    let manager: WpCursorShapeManagerV1 = client
        .globals
        .bind(&qh, 1..=1, ())
        .expect("wp_cursor_shape_manager_v1");
    let pointer = client.seat.get_pointer(&qh, ());
    let device = manager.get_pointer(&pointer, &qh, ());
    let css_cursors = |seat: &Seat| {
        seat.with(|_| ());
        seat.messages
            .try_iter()
            .filter_map(|message| match message {
                GuestMessage::Stream(StreamFrame::Cursor {
                    image: CursorImage::Css(name),
                    ..
                }) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    css_cursors(&seat);
    device.set_shape(client.app.enter_serial, Shape::Pointer);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["pointer"]);
    device.set_shape(client.app.enter_serial, Shape::Text);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["text"]);
    // The same shape again sends nothing.
    device.set_shape(client.app.enter_serial, Shape::Text);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), Vec::<String>::new());
    // Off the app, the shell's cursor shows again.
    seat.input(InputEvent::PointerMove { x: 1, y: 1 });
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["default"]);
}

#[test]
fn only_the_live_pointer_naming_its_enter_sets_a_shape_and_it_goes_with_its_surface() {
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;

    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let parent = open_red_window(&mut client);
    let window = only_window(&seat);
    // The pointer over a subsurface in the window's corner.
    let child = mapped_subsurface(
        &mut client,
        &parent,
        (40, 40, &[0, 255, 0, 255].repeat(40 * 40)),
        1,
        wl_output::Transform::Normal,
    );
    let (x, y) = at(&window, 10, 10);
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();
    assert_eq!(client.app.entered.as_ref(), Some(&child));
    let serial = client.app.enter_serial;

    let qh = client.queue.handle();
    let manager: WpCursorShapeManagerV1 = client
        .globals
        .bind(&qh, 1..=1, ())
        .expect("wp_cursor_shape_manager_v1");
    let pointer = client.seat.get_pointer(&qh, ());
    let device = manager.get_pointer(&pointer, &qh, ());
    let released = client.seat.get_pointer(&qh, ());
    let inert = manager.get_pointer(&released, &qh, ());
    released.release();
    let css_cursors = |seat: &Seat| {
        seat.with(|_| ());
        seat.messages
            .try_iter()
            .filter_map(|message| match message {
                GuestMessage::Stream(StreamFrame::Cursor {
                    image: CursorImage::Css(name),
                    ..
                }) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    css_cursors(&seat);

    // A stale serial, or a device whose pointer is released, sets nothing.
    device.set_shape(serial.wrapping_sub(1), Shape::Wait);
    inert.set_shape(serial, Shape::Wait);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), Vec::<String>::new());
    // The pointer seen, with its enter, does.
    device.set_shape(serial, Shape::Pointer);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["pointer"]);

    // The surface under the pointer goes: its shape goes with it.
    child.destroy();
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["default"]);
}

/// A built-in app opens a decorated window, draws it, redraws it when
/// clicked, and exits when the window is closed.
#[test]
fn a_built_in_app_draws_redraws_on_a_click_and_exits_on_close() {
    // At 1x, and at 2x in buffers of twice its size, placed and clicked in
    // screen pixels.
    let plain = Viewport {
        width: 900,
        height: 640,
        dpr: 1.0,
    };
    let dense = Viewport {
        width: 900,
        height: 640,
        dpr: 2.0,
    };
    let mut sizes = Vec::new();
    for viewport in [plain, dense] {
        let seat = Seat::start(viewport);
        let socket = seat.socket.clone();
        let app = thread::spawn(move || {
            let stream = UnixStream::connect(&socket).expect("connects");
            let conn = wayland_client::Connection::from_socket(stream).expect("connection");
            let info = ShellInfo {
                theme: Theme::Mode(ColorScheme::Light),
                scheme: ColorScheme::Light,
                locked: hotseat_guest::shell::LockedTheme::default(),
                viewport: Viewport::default(),
                xwayland_active: false,
                files_dir: PathBuf::from("/home/seat"),
                apps_count: 0,
                browser: String::new(),
                version: "0.0.0".to_owned(),
            };
            let view = SettingsView::new(info, "seat".to_owned());
            window::run_on(&conn, view, (780, 540)).map_err(|error| error.to_string())
        });

        // The sidebar is transparent, over the window's glass; its first entry
        // is highlighted, a shade darker than the one under it. Probes sit at
        // the right end of a row, clear of its label.
        let luma = |[r, g, b, _]: [u8; 4]| 3 * i32::from(r) + 6 * i32::from(g) + i32::from(b);
        let wait_for = |what: &str, check: &dyn Fn(&WindowInfo, u32, &[u8]) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let windows = seat.with(|compositor| compositor.windows());
                if let Some(window) = windows.iter().find(|window| window.title == "Settings") {
                    let (width, rgba) = screen(&seat);
                    if check(window, width, &rgba) {
                        return window.clone();
                    }
                }
                assert!(Instant::now() < deadline, "{what}");
                thread::sleep(Duration::from_millis(20));
            }
        };
        let pixel_at = |window: &WindowInfo, width: u32, rgba: &[u8], x: i32, y: i32| {
            let (x, y) = at(window, x, y);
            pixel(rgba, width, x.into(), y.into())
        };
        let highlighted =
            |window: &WindowInfo, width: u32, rgba: &[u8], (row, other): (i32, i32)| {
                let shade = |y| luma(pixel_at(window, width, rgba, 170, y));
                shade(row) + 60 < shade(other)
            };
        let window = wait_for("Settings never drew", &|window, width, rgba| {
            highlighted(window, width, rgba, (25, 61))
        });
        assert_eq!(window.app_id, "hotseat-settings");
        sizes.push((window.width, window.height));
        if viewport.dpr > 1.0 {
            // The app's own pixels reach the screen: the first entry's label
            // steps from its text to the glass in one pixel, as no 1x buffer
            // stretched to twice its size could.
            let (left, top) = at(&window, 40, 25);
            let strip = (
                2 * i32::from(left)..2 * (i32::from(left) + 100),
                2 * (i32::from(top) - 6)..2 * (i32::from(top) + 6),
            );
            assert!(steps_sharply(&seat, &strip), "the label is sharp at 2x");
        }

        let (x, y) = at(&window, 100, 61);
        seat.input(InputEvent::PointerMove { x, y });
        let button = MouseButton::Left;
        seat.input(InputEvent::PointerDown { x, y, button });
        seat.input(InputEvent::PointerUp { x, y, button });
        wait_for(
            "the click never redrew the sidebar",
            &|window, width, rgba| highlighted(window, width, rgba, (61, 25)),
        );

        seat.with(|compositor| assert!(compositor.press_chord("Alt+F4")));
        assert_eq!(app.join().expect("no panic"), Ok(()));
    }
    assert_eq!(sizes[0], sizes[1], "the same window in screen pixels");
}

/// The screenshots saved on `home`'s desktop, by name.
fn screenshots(home: &DesktopHome) -> Vec<(String, Vec<u8>)> {
    let mut shots: Vec<(String, Vec<u8>)> = std::fs::read_dir(home.0.join("Desktop"))
        .expect("desktop")
        .map(|entry| entry.expect("entry").path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            let shot = name.starts_with("Screenshot ")
                && path.extension().is_some_and(|extension| extension == "png");
            shot.then(|| (name, std::fs::read(&path).expect("reads")))
        })
        .collect();
    shots.sort();
    shots
}

/// The image the host heard was copied, waiting a little for it.
fn copied_image(seat: &Seat) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        seat.with(|_| ());
        let copied = seat.messages.try_iter().find_map(|message| match message {
            GuestMessage::Stream(StreamFrame::Clipboard { mime, data }) if mime == "image/png" => {
                Some(data)
            }
            _ => None,
        });
        if copied.is_some() {
            return copied;
        }
        thread::sleep(Duration::from_millis(20));
    }
    None
}

#[test]
fn print_screen_saves_the_whole_screen_to_the_desktop_and_copies_it() {
    let viewport = Viewport::default();
    let seat = Seat::start(viewport);
    let home = DesktopHome::new();
    home.show(&seat);
    key(&seat, "PrintScreen", true);
    key(&seat, "PrintScreen", false);

    let shots = screenshots(&home);
    let [(name, png)] = shots.as_slice() else {
        panic!("one screenshot: {shots:?}");
    };
    assert_eq!(
        name.len(),
        "Screenshot 2026-12-11 at 14.05.09.png".len(),
        "{name}"
    );
    let image = tiny_skia::Pixmap::decode_png(png).expect("a PNG");
    assert_eq!(
        (image.width(), image.height()),
        (u32::from(viewport.width), u32::from(viewport.height))
    );
    assert!(image.pixels().iter().all(|pixel| pixel.alpha() == 255));
    assert_eq!(copied_image(&seat).as_ref(), Some(png));
    assert_eq!(toast(&seat).as_deref(), Some("Saved screenshot to Desktop"));
    // The desktop shows it at once, and a paste in an app pastes it.
    assert_eq!(
        seat.with(|compositor| compositor.clipboard()),
        None,
        "an image"
    );
}

#[test]
fn a_region_screenshot_is_the_screen_without_its_overlay_at_the_screens_full_scale() {
    let viewport = Viewport {
        width: 800,
        height: 600,
        dpr: 2.0,
    };
    let seat = Seat::start(viewport);
    let home = DesktopHome::new();
    home.show(&seat);
    // The whole screen first, with no overlay at all.
    key(&seat, "PrintScreen", true);
    key(&seat, "PrintScreen", false);
    let shots = screenshots(&home);
    let [(_, whole)] = shots.as_slice() else {
        panic!("one screenshot: {shots:?}");
    };
    let whole = tiny_skia::Pixmap::decode_png(whole).expect("a PNG");
    assert_eq!((whole.width(), whole.height()), (1600, 1200), "at 2x");

    // A region with no room for its size badge over or under it, which so
    // shows inside it, over the taskbar.
    key(&seat, "ControlLeft", true);
    key(&seat, "ShiftLeft", true);
    key(&seat, "Digit4", true);
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerDown {
        x: 200,
        y: 10,
        button,
    });
    seat.input(InputEvent::PointerMove { x: 450, y: 300 });
    seat.input(InputEvent::PointerMove { x: 700, y: 590 });
    // The screen is drawn with the overlay before it is let go.
    seat.with(|compositor| compositor.screenshot().map(drop))
        .expect("drawn");
    seat.input(InputEvent::PointerUp {
        x: 700,
        y: 590,
        button,
    });
    key(&seat, "Digit4", false);
    key(&seat, "ShiftLeft", false);
    key(&seat, "ControlLeft", false);
    let shots = screenshots(&home);
    let taken = shots
        .iter()
        .map(|(_, png)| tiny_skia::Pixmap::decode_png(png).expect("a PNG"))
        .find(|image| image.width() != whole.width())
        .expect("the region");
    assert_eq!(
        (taken.width(), taken.height()),
        (1000, 1160),
        "every pixel at 2x"
    );

    // Where the badge showed, at the selection's bottom-right corner along
    // the taskbar, clear of the first one's toast and its shadow: as the
    // whole screen showed it.
    let band = |image: &tiny_skia::Pixmap, (x, y): (i32, i32)| {
        let area = tiny_skia::IntRect::from_xywh(2 * x, 2 * y, 2 * 140, 2 * 40).expect("area");
        image.clone_rect(area).expect("inside").data().to_vec()
    };
    assert!(
        band(&taken, (560 - 200, 548 - 10)) == band(&whole, (560, 548)),
        "no scrim, border or badge in the screenshot"
    );
}

#[test]
fn a_tiny_drag_or_escape_saves_no_screenshot() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    let button = MouseButton::Left;
    for cancel in [true, false] {
        key(&seat, "ControlLeft", true);
        key(&seat, "ShiftLeft", true);
        key(&seat, "Digit4", true);
        seat.input(InputEvent::PointerDown {
            x: 300,
            y: 300,
            button,
        });
        seat.input(InputEvent::PointerMove { x: 302, y: 400 });
        if cancel {
            key(&seat, "Escape", true);
        }
        seat.input(InputEvent::PointerUp {
            x: 302,
            y: 400,
            button,
        });
        key(&seat, "ShiftLeft", false);
        key(&seat, "ControlLeft", false);
    }
    assert_eq!(screenshots(&home), []);
    assert_eq!(copied_image(&seat), None);
    assert_eq!(toast(&seat), None);
}

/// Clicks the middle of `rect` on the Seat.
fn click_rect(seat: &Seat, rect: Rect) {
    let x = u16::try_from(rect.x() + rect.width() / 2).expect("x");
    let y = u16::try_from(rect.y() + rect.height() / 2).expect("y");
    let button = MouseButton::Left;
    seat.input(InputEvent::PointerMove { x, y });
    seat.input(InputEvent::PointerDown { x, y, button });
    seat.input(InputEvent::PointerUp { x, y, button });
}

#[test]
fn the_control_centers_sound_reaches_the_speaker_and_it_switches_the_scheme() {
    let viewport = Viewport::default();
    let seat = Seat::start(viewport);
    // Where the guest draws the taskbar and its Control Center.
    let mut desk = WindowManager::new(
        viewport.width,
        viewport.height,
        Theme::default(),
        SeatMode::Agent,
    );
    let clock = desk
        .taskbar_layout()
        .expect("taskbar")
        .clock
        .expect("clock");
    desk.handle_input(
        &InputEvent::PointerDown {
            x: u16::try_from(clock.x() + 1).expect("x"),
            y: u16::try_from(clock.y() + 1).expect("y"),
            button: MouseButton::Left,
        },
        Instant::now(),
    );
    let center = desk.control_center_layout().expect("open");
    let volume = center.volume;

    let speaker = seat.with(|compositor| compositor.audio_control());
    click_rect(&seat, clock);
    click_rect(&seat, volume.mute);
    assert!(speaker.is_muted(), "the speaker is muted at once");
    click_rect(&seat, volume.mute);
    assert!(!speaker.is_muted());
    let track = volume.track;
    let middle = Rect::new_clamped(track.x() + track.width() / 2, track.y(), 1, track.height());
    click_rect(&seat, middle);
    assert_eq!(speaker.volume(), 50, "heard at half at once");

    click_rect(&seat, center.part(ControlPart::Appearance));
    assert_eq!(
        seat.with(Compositor::take_theme_choice),
        Some(Theme::Mode(ColorScheme::Dark)),
        "for the session to show and save, as Settings' choice is"
    );
}

#[test]
fn ctrl_shift_4_over_an_app_switches_cursor_to_crosshair_immediately() {
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;

    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let _surface = open_red_window(&mut client);
    let window = only_window(&seat);
    let (x, y) = at(&window, 20, 20);

    let qh = client.queue.handle();
    let manager: WpCursorShapeManagerV1 = client
        .globals
        .bind(&qh, 1..=1, ())
        .expect("wp_cursor_shape_manager_v1");
    let pointer = client.seat.get_pointer(&qh, ());
    let device = manager.get_pointer(&pointer, &qh, ());
    let css_cursors = |seat: &Seat| {
        seat.with(|_| ());
        seat.messages
            .try_iter()
            .filter_map(|message| match message {
                GuestMessage::Stream(StreamFrame::Cursor {
                    image: CursorImage::Css(name),
                    ..
                }) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    // Pointer enters the app, which sets a text I-beam cursor shape.
    seat.input(InputEvent::PointerMove { x, y });
    client.roundtrip();
    css_cursors(&seat);
    device.set_shape(client.app.enter_serial, Shape::Text);
    client.roundtrip();
    assert_eq!(css_cursors(&seat), ["text"]);

    // Pressing Ctrl+Shift+4 leaves the app immediately so crosshair shows before moving.
    client.app.pointer.clear();
    key(&seat, "ControlLeft", true);
    key(&seat, "ShiftLeft", true);
    key(&seat, "Digit4", true);
    client.roundtrip();
    assert!(
        !client.app.pointer.is_empty()
            && client
                .app
                .pointer
                .iter()
                .all(|event| matches!(event, PointerEvent::Leave)),
        "pointer left the app: {:?}",
        client.app.pointer
    );
    assert_eq!(css_cursors(&seat), ["crosshair"]);

    key(&seat, "Escape", true);
    key(&seat, "Escape", false);
    key(&seat, "Digit4", false);
    key(&seat, "ShiftLeft", false);
    key(&seat, "ControlLeft", false);
}

/// How many of the screen's pixels are pure green.
fn green_pixels(seat: &Seat) -> usize {
    let ActionData::Screenshot { data, .. } =
        seat.with(|compositor| compositor.screenshot().expect("screenshot"))
    else {
        panic!("not a screenshot");
    };
    let (_, _, rgba) = decode_webp(&data);
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|&&pixel| pixel == [0, 255, 0, 255])
        .count()
}

#[test]
fn a_window_shows_the_icon_its_app_gives_it_until_it_takes_it_back() {
    use wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1;

    let seat = Seat::start(Viewport::default());
    let mut client = Client::connect(&seat.socket);
    let (surface, _xdg, toplevel) = open_red_toplevel(&mut client);
    let qh = client.queue.handle();
    let manager: XdgToplevelIconManagerV1 = client
        .globals
        .bind(&qh, 1..=1, ())
        .expect("xdg_toplevel_icon_manager_v1");
    client.roundtrip();
    assert_eq!(client.app.asked_icon_sizes, Some(vec![24, 32, 48, 64]));
    assert_eq!(green_pixels(&seat), 0);

    // Its pixels in two sizes: the shell shows them once the window
    // commits, on its titlebar and taskbar button.
    let icon = manager.create_icon(&qh, ());
    let small = client.buffer(16, 16, [0, 255, 0, 255]);
    let large = client.buffer(64, 64, [0, 255, 0, 255]);
    icon.add_buffer(&small, 1);
    icon.add_buffer(&large, 1);
    icon.set_name("no-such-icon-anywhere".to_owned());
    manager.set_icon(&toplevel, Some(&icon));
    icon.destroy();
    client.roundtrip();
    assert_eq!(green_pixels(&seat), 0, "not before the commit");
    surface.commit();
    client.roundtrip();
    assert!(green_pixels(&seat) > 0);

    // Taken back, the window shows its app's again.
    manager.set_icon(&toplevel, None);
    surface.commit();
    client.roundtrip();
    assert_eq!(green_pixels(&seat), 0);
}

#[test]
fn an_icon_refuses_changes_once_given_and_buffers_that_arent_square() {
    use wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1;

    let seat = Seat::start(Viewport::default());
    let bind = |client: &mut Client| -> XdgToplevelIconManagerV1 {
        let qh = client.queue.handle();
        client.globals.bind(&qh, 1..=1, ()).expect("manager")
    };

    let mut given = Client::connect(&seat.socket);
    let (_surface, _xdg, toplevel) = open_red_toplevel(&mut given);
    let manager = bind(&mut given);
    let qh = given.queue.handle();
    let icon = manager.create_icon(&qh, ());
    icon.set_name("folder".to_owned());
    manager.set_icon(&toplevel, Some(&icon));
    icon.set_name("other".to_owned());
    assert!(given.queue.roundtrip(&mut given.app).is_err());

    let mut oblong = Client::connect(&seat.socket);
    let manager = bind(&mut oblong);
    let qh = oblong.queue.handle();
    let icon = manager.create_icon(&qh, ());
    let buffer = oblong.buffer(32, 16, [0, 255, 0, 255]);
    icon.add_buffer(&buffer, 1);
    assert!(oblong.queue.roundtrip(&mut oblong.app).is_err());

    let mut bad_scale = Client::connect(&seat.socket);
    let manager = bind(&mut bad_scale);
    let qh = bad_scale.queue.handle();
    let icon = manager.create_icon(&qh, ());
    let buffer = bad_scale.buffer(24, 24, [0, 255, 0, 255]);
    icon.add_buffer(&buffer, 0);
    assert!(bad_scale.queue.roundtrip(&mut bad_scale.app).is_err());

    let mut indivisible = Client::connect(&seat.socket);
    let manager = bind(&mut indivisible);
    let qh = indivisible.queue.handle();
    let icon = manager.create_icon(&qh, ());
    let buffer = indivisible.buffer(30, 30, [0, 255, 0, 255]);
    icon.add_buffer(&buffer, 4);
    assert!(indivisible.queue.roundtrip(&mut indivisible.app).is_err());

    // Other apps carry on.
    let mut other = Client::connect(&seat.socket);
    open_red_window(&mut other);
    assert_eq!(seat.with(|compositor| compositor.windows()).len(), 1);
}

#[test]
fn deleting_or_trashing_desktop_icons_is_done_off_the_compositor_thread() {
    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    let notes = home.0.join("Desktop/notes.md");
    home.show(&seat);
    let (jobs_out, jobs) = unbounded();
    seat.with(move |compositor| {
        compositor.set_desktop_jobs(Box::new(move |job| {
            jobs_out.send(job).err().map(SendError::into_inner)
        }));
    });
    let select_notes = || {
        // The Trash, then `notes.md`, down the first column.
        let (x, y) = desktop_icon(1);
        let button = MouseButton::Left;
        seat.input(InputEvent::PointerDown { x, y, button });
        seat.input(InputEvent::PointerUp { x, y, button });
    };

    select_notes();
    tap(&seat, "Delete");
    let job = jobs.try_recv().expect("handed off");
    assert!(notes.is_file(), "nothing moved on the compositor's thread");
    let done = job.run();
    assert!(!notes.exists());
    assert!(home.0.join(".local/share/Trash/files/notes.md").is_file());
    seat.with(move |compositor| compositor.finish_desktop_job(done));
    assert_eq!(toast(&seat), None);

    // Gone before its delete runs, the desktop says it couldn't.
    std::fs::write(&notes, "again").expect("writes");
    seat.with(Compositor::refresh_desktop);
    select_notes();
    chord(&seat, "ShiftLeft", "Delete");
    let job = jobs.try_recv().expect("handed off");
    assert!(notes.is_file());
    std::fs::remove_file(&notes).expect("removes");
    let done = job.run();
    seat.with(move |compositor| compositor.finish_desktop_job(done));
    assert!(
        toast(&seat).is_some_and(|text| text.starts_with("Couldn't delete")),
        "{:?}",
        toast(&seat)
    );
}

#[test]
fn the_desktop_shows_when_a_file_changed_in_the_seats_time_zone() {
    use hotseat_guest::time_zone::TimeZone;

    let seat = Seat::start(Viewport::default());
    let home = DesktopHome::new();
    home.show(&seat);
    // The minutes past midnight the Properties card of `notes.md`, the
    // first icon after the Trash, says it changed at.
    let modified_minutes = || {
        let (x, y) = desktop_icon(1);
        let button = MouseButton::Left;
        seat.input(InputEvent::PointerDown { x, y, button });
        seat.input(InputEvent::PointerUp { x, y, button });
        chord(&seat, "AltLeft", "Enter");
        let modified = seat
            .with(|compositor| {
                compositor
                    .desktop_properties()
                    .map(|card| card.modified.clone())
            })
            .expect("the card");
        tap(&seat, "Escape");
        let (_, time) = modified.rsplit_once(", ").expect("a date and a time");
        let (hours, minutes) = time.split_once(':').expect("hours and minutes");
        hours.parse::<i32>().expect("hours") * 60 + minutes.parse::<i32>().expect("minutes")
    };

    seat.with(|compositor| compositor.set_time_zone(TimeZone::load("", Some(0))));
    let utc = modified_minutes();
    seat.with(|compositor| compositor.set_time_zone(TimeZone::load("", Some(330))));
    assert_eq!(modified_minutes(), (utc + 330) % (24 * 60));
}

#[test]
fn wayland_fullscreen_covers_the_screen_and_restores_including_before_first_commit() {
    use wayland_protocols::xdg::shell::client::xdg_toplevel::State as ToplevelState;

    let viewport = Viewport::default();
    let seat = Seat::start(viewport);
    let mut client = Client::connect(&seat.socket);
    let qh = client.queue.handle();
    let surface = client.compositor.create_surface(&qh, ());
    let xdg = client.wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    // Request full screen before the initial commit.
    toplevel.set_fullscreen(None);
    surface.commit();
    client.roundtrip();

    let buffer = client.buffer(320, 200, [20, 40, 200, 255]);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip();

    let windows = seat.with(|compositor| compositor.windows());
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].x, 0);
    assert_eq!(windows[0].y, 0);
    assert_eq!(windows[0].width, u32::from(viewport.width));
    assert_eq!(windows[0].height, u32::from(viewport.height));
    assert!(
        client
            .app
            .states
            .contains(&(ToplevelState::Fullscreen as u32))
    );

    // Unsetting full screen returns the window to normal placement.
    toplevel.unset_fullscreen();
    client.roundtrip();
    let restored = seat.with(|compositor| compositor.windows());
    assert_eq!(restored.len(), 1);
    assert!(restored[0].height < u32::from(viewport.height));
    assert!(
        !client
            .app
            .states
            .contains(&(ToplevelState::Fullscreen as u32))
    );
}

#[test]
fn transparent_toplevel_passes_clicks_through_to_window_underneath() {
    let seat = Seat::start(Viewport::default());
    let mut bottom = Client::connect(&seat.socket);
    open_red_window(&mut bottom);
    let bottom_info = seat.with(|compositor| compositor.windows()).remove(0);

    let mut top = Client::connect(&seat.socket);
    let (surface, _xdg, _toplevel) = open_red_toplevel(&mut top);
    // Give the top window an empty input region so clicks pass through it.
    let qh = top.queue.handle();
    let empty = top.compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty));
    surface.commit();
    top.roundtrip();

    // Move top window directly over bottom window's client area.
    let windows = seat.with(|compositor| compositor.windows());
    assert_eq!(windows.len(), 2);
    let top_info = windows
        .iter()
        .find(|w| w.id != bottom_info.id)
        .expect("top");
    let overlap_x = u16::try_from(bottom_info.x.max(top_info.x) + 30).expect("x");
    let overlap_y = u16::try_from(bottom_info.y.max(top_info.y) + 50).expect("y");
    let before = bottom.app.button_serial;
    seat.input(InputEvent::PointerMove {
        x: overlap_x,
        y: overlap_y,
    });
    seat.input(InputEvent::PointerDown {
        x: overlap_x,
        y: overlap_y,
        button: MouseButton::Left,
    });
    seat.input(InputEvent::PointerUp {
        x: overlap_x,
        y: overlap_y,
        button: MouseButton::Left,
    });
    bottom.roundtrip();
    top.roundtrip();
    assert!(
        bottom.app.button_serial > before,
        "bottom window should receive click through transparent top window"
    );
    assert_eq!(
        top.app.button_serial, 0,
        "transparent top window must not receive clicks outside its input region"
    );
}
