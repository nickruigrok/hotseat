//! A host driving the whole guest over its control socket: the session,
//! the arbiter, the compositor and a real Wayland app behind it.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hotseat_guest::a11y::{A11yBackend, A11yError, Accessible, RawA11yNode};
use hotseat_guest::apps::{Trust, discover_apps};
use hotseat_guest::control::{self, Endpoint, GuestConfig, GuestError};
use hotseat_guest::damage::Rect;
use hotseat_guest::egress::Upstream;
use hotseat_guest::shell::wm::{ControlPart, WindowManager};
use hotseat_guest::shell_ipc::{self, ShellClient, ShellRequest};
use hotseat_guest::ui::tokens::TITLEBAR_HEIGHT;
use hotseat_guest::xwayland::XWaylandConfig;
use hotseat_proto::{
    A11yBounds, ActionData, ActionOutcome, ClickAction, ClickCount, ClickTarget, ColorScheme,
    ControlAction, GuestMessage, HostMessage, InputEvent, Launch, MouseButton, Point, RpcError,
    SeatEvent, SeatMode, SeatSpec, SecretString, StreamFrame, TaskbarPosition, Theme, ThemeConfig,
    ThemePalette, UpdateSeatSpec, Viewport, WaitMs, Wallpaper, WallpaperPreset, WindowChrome,
    WindowInfo, decode_guest_message, encode_host_message,
};

use openh264::formats::YUVSource;
use wayland_client::protocol::wl_data_device_manager;

use crate::app::{Client, PointerEvent, decode_webp, open_red_toplevel, open_red_window, pixel};

/// How long the guest may take to answer.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The guest on its own thread, and the host's end of its socket.
struct Guest {
    dir: PathBuf,
    host: UnixStream,
    received: Vec<u8>,
    wayland: PathBuf,
    thread: Option<JoinHandle<Result<(), GuestError>>>,
    next_id: u64,
}

/// A fresh directory for one guest's sockets and files.
fn test_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "hotseat-control-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

impl Guest {
    fn start(viewport: Viewport) -> Self {
        Self::start_in(test_dir(), viewport, |_| {})
    }

    /// Starts the guest in `dir`, with whatever `configure` changes.
    fn start_in(
        dir: PathBuf,
        viewport: Viewport,
        configure: impl FnOnce(&mut GuestConfig),
    ) -> Self {
        let socket = dir.join("host.sock");
        let runtime_dir = dir.join("run");
        // A crashed run's sockets would pass for this guest's.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        let wayland = control::wayland_socket(&runtime_dir);
        let mut config = GuestConfig {
            endpoint: Endpoint::Unix(socket.clone()),
            runtime_dir,
            viewport,
            browser: "true".into(),
            browser_args: Vec::new(),
            egress: None,
            user: None,
            reap_children: false,
            contain_apps: false,
            xwayland: None,
            files_dir: Some(dir.join("files")),
            home: dir.join("home"),
            cdp_port: hotseat_guest::cdp::DEFAULT_CDP_PORT,
            apps_dirs: Vec::new(),
            icon_dirs: Vec::new(),
            dbus_daemon: None,
            a11y: None,
        };
        configure(&mut config);
        let thread = thread::spawn(move || control::run(&config));
        let deadline = Instant::now() + TIMEOUT;
        // The compositor's socket is bound after the host's: once it is,
        // both host and apps can connect.
        while !wayland.exists() {
            assert!(Instant::now() < deadline, "the guest never listened");
            thread::sleep(Duration::from_millis(10));
        }
        let host = UnixStream::connect(&socket).expect("connects");
        host.set_read_timeout(Some(TIMEOUT)).expect("timeout");
        Self {
            dir,
            host,
            received: Vec::new(),
            wayland,
            thread: Some(thread),
            next_id: 0,
        }
    }

    /// Connects again as a new host, after the guest hung up.
    fn reconnect(&mut self) {
        self.host = UnixStream::connect(self.dir.join("host.sock")).expect("connects");
        self.host.set_read_timeout(Some(TIMEOUT)).expect("timeout");
        self.received.clear();
    }

    fn send(&mut self, message: &HostMessage) {
        let bytes = encode_host_message(message).expect("encodes");
        self.host.write_all(&bytes).expect("sends");
    }

    /// The next message, in order.
    fn recv(&mut self) -> GuestMessage {
        loop {
            match decode_guest_message(&self.received) {
                Ok((message, used)) => {
                    self.received.drain(..used);
                    return message;
                }
                Err(RpcError::Incomplete { .. }) => {}
                Err(error) => panic!("the guest sent a bad message: {error}"),
            }
            let mut chunk = [0; 16 * 1024];
            let read = self
                .host
                .read(&mut chunk)
                .expect("the guest answers in time");
            assert_ne!(read, 0, "the guest hung up");
            self.received.extend_from_slice(&chunk[..read]);
        }
    }

    /// Skips messages until `pick` takes one.
    fn until<T>(&mut self, mut pick: impl FnMut(GuestMessage) -> Option<T>) -> T {
        loop {
            if let Some(found) = pick(self.recv()) {
                return found;
            }
        }
    }

    /// Runs an agent action and returns its outcome.
    fn act(&mut self, action: ControlAction) -> ActionOutcome {
        let id = self.start_action(action);
        self.result(id)
    }

    /// Sends an agent action, not waiting for it: returns its id.
    fn start_action(&mut self, action: ControlAction) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&HostMessage::Action { id, action });
        id
    }

    /// The outcome of action `id`.
    fn result(&mut self, id: u64) -> ActionOutcome {
        self.until(|message| match message {
            GuestMessage::ActionResult { id: done, result } if done == id => Some(result),
            _ => None,
        })
    }

    fn ok(&mut self, action: ControlAction) -> ActionData {
        match self.act(action) {
            ActionOutcome::Ok { data } => data,
            ActionOutcome::Err { code, message } => panic!("{code}: {message}"),
        }
    }

    fn windows(&mut self) -> Vec<WindowInfo> {
        match self.ok(ControlAction::Windows) {
            ActionData::Windows { windows } => windows,
            other => panic!("not windows: {other:?}"),
        }
    }

    /// Switches who drives and waits for the guest to say so.
    fn set_mode(&mut self, mode: SeatMode, actor_id: &str) -> SeatEvent {
        self.send(&HostMessage::SetMode {
            mode,
            actor_id: actor_id.to_owned(),
            note: None,
        });
        self.until(|message| match message {
            GuestMessage::Event {
                event: event @ SeatEvent::ModeChanged { .. },
            } => Some(event),
            _ => None,
        })
    }

    /// Stops the guest and returns how it ended.
    fn shut_down(mut self) -> Result<(), GuestError> {
        self.send(&HostMessage::Shutdown);
        self.thread
            .take()
            .expect("running")
            .join()
            .expect("no panic")
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let give_up = Instant::now() + TIMEOUT;
            if let Ok(bytes) = encode_host_message(&HostMessage::Shutdown) {
                let drain = |host: &mut UnixStream| {
                    let _ = host.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut sink = [0_u8; 4096];
                    while !thread.is_finished() && Instant::now() < give_up {
                        match host.read(&mut sink) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    ErrorKind::WouldBlock
                                        | ErrorKind::TimedOut
                                        | ErrorKind::Interrupted
                                ) => {}
                            Err(_) => break,
                        }
                    }
                };
                if self.host.write_all(&bytes).is_ok() {
                    drain(&mut self.host);
                }
                // A guest that hung up on this host waits for the next. Keep
                // the reconnect socket open until EOF so `write_guest` cannot
                // hit EPIPE on `Ready` before `read_host` reads `Shutdown`.
                let socket = self.dir.join("host.sock");
                while !thread.is_finished() && Instant::now() < give_up {
                    if let Ok(mut host) = UnixStream::connect(&socket) {
                        if host.write_all(&bytes).is_ok() {
                            drain(&mut host);
                        }
                    } else {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn point(window: &WindowInfo, x: i32, y: i32) -> Point {
    Point {
        x: u16::try_from(window.x + x).expect("x"),
        y: u16::try_from(window.y + TITLEBAR_HEIGHT + y).expect("y"),
    }
}

fn click_at(at: Point) -> ControlAction {
    ControlAction::Click(ClickAction::left(ClickTarget::Point(at)))
}

fn type_text(text: &str) -> ControlAction {
    ControlAction::Type {
        text: text.to_owned(),
        expected_window_id: None,
    }
}

fn a11y_tree(window_id: Option<&str>) -> ControlAction {
    ControlAction::A11yTree {
        window_id: window_id.map(str::to_owned),
        max_depth: None,
        roles: None,
    }
}

/// The error code of an action that must fail.
fn refused(outcome: ActionOutcome) -> String {
    match outcome {
        ActionOutcome::Err { code, .. } => code,
        ActionOutcome::Ok { data } => panic!("ran: {data:?}"),
    }
}

#[test]
fn the_host_configures_the_seat_and_the_agent_drives_an_app() {
    let mut guest = Guest::start(Viewport {
        width: 1280,
        height: 800,
        dpr: 1.0,
    });
    // `Ready` comes first, then the stream's configuration.
    let GuestMessage::Ready { viewport, mode } = guest.recv() else {
        panic!("the guest didn't start with ready");
    };
    assert_eq!((viewport.width, viewport.height), (1280, 800));
    assert_eq!(mode, SeatMode::Agent);
    let streamed = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Config { viewport, .. }) => Some(viewport.width),
        _ => None,
    });
    assert_eq!(streamed, 1280);

    guest.send(&HostMessage::ConfigureSeat {
        spec: SeatSpec {
            viewport: Viewport {
                width: 1024,
                height: 768,
                dpr: 1.0,
            },
            ..SeatSpec::default()
        },
    });
    let configured = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Config { viewport, mode, .. }) => {
            Some((viewport.width, viewport.height, mode))
        }
        _ => None,
    });
    assert_eq!(configured, (1024, 768, SeatMode::Agent));

    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let windows = guest.windows();
    assert_eq!(windows.len(), 1, "{windows:?}");
    let window = windows[0].clone();
    assert_eq!(window.title, "Inbox");
    assert_eq!(window.app_id, "test.mail");
    assert!(window.focused);

    let ActionData::Screenshot {
        width,
        height,
        mime,
        data,
    } = guest.ok(ControlAction::Screenshot)
    else {
        panic!("not a screenshot");
    };
    assert_eq!((width, height, mime.as_str()), (1024, 768, "image/webp"));
    let (decoded_width, _, rgba) = decode_webp(&data);
    let inside = point(&window, 20, 20);
    let red = pixel(&rgba, decoded_width, inside.x.into(), inside.y.into());
    assert_eq!(red, [255, 0, 0, 255]);

    assert_eq!(
        guest.ok(click_at(point(&window, 30, 40))),
        ActionData::Empty
    );
    let performed = guest.until(|message| match message {
        GuestMessage::Event {
            event: SeatEvent::ActionPerformed { actor_id, action },
        } => Some((actor_id, action)),
        _ => None,
    });
    assert_eq!(
        performed,
        ("agent".to_owned(), click_at(point(&window, 30, 40)))
    );
    app.roundtrip();
    assert!(
        app.app.pointer.ends_with(&[
            PointerEvent::Button(0x110, true),
            PointerEvent::Motion(30.0, 40.0),
            PointerEvent::Button(0x110, false),
        ]),
        "{:?}",
        app.app.pointer
    );

    assert_eq!(guest.ok(type_text("hi")), ActionData::Empty);
    app.roundtrip();
    assert_eq!(
        app.app.keys,
        [(35, true), (35, false), (23, true), (23, false)]
    );

    assert!(guest.shut_down().is_ok());
}

#[test]
fn a_person_takes_over_and_hands_back() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let window = guest.windows().remove(0);
    let key = |code: &str, down: bool| {
        let code = code.to_owned();
        let event = if down {
            InputEvent::KeyDown { keysym: 0, code }
        } else {
            InputEvent::KeyUp { keysym: 0, code }
        };
        HostMessage::Stream(StreamFrame::Input(event))
    };

    // While the agent drives, a viewer's keys go nowhere.
    guest.send(&key("KeyA", true));
    guest.send(&key("KeyA", false));
    guest.windows();
    app.roundtrip();
    assert_eq!(app.app.keys, []);

    let event = guest.set_mode(SeatMode::Human, "person-1");
    assert_eq!(
        event,
        SeatEvent::ModeChanged {
            from: SeatMode::Agent,
            to: SeatMode::Human,
            actor_id: "person-1".to_owned(),
            note: None,
        }
    );
    let frame = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Mode { mode, actor_id, .. }) => Some((mode, actor_id)),
        _ => None,
    });
    assert_eq!(frame, (SeatMode::Human, "person-1".to_owned()));

    // The agent is refused, with nothing reaching the app.
    let refused = guest.act(click_at(point(&window, 10, 10)));
    let ActionOutcome::Err { code, .. } = refused else {
        panic!("the agent clicked while a person drives");
    };
    assert_eq!(code, "seat_in_human_mode");
    // The person's keys reach the app.
    guest.send(&key("KeyA", true));
    guest.send(&key("KeyA", false));
    guest.windows();
    app.roundtrip();
    assert_eq!(app.app.keys, [(30, true), (30, false)]);
    assert!(
        !app.app.pointer.contains(&PointerEvent::Button(0x110, true)),
        "{:?}",
        app.app.pointer
    );

    // Holding a key across the hand back: the app sees it released.
    guest.send(&key("ShiftLeft", true));
    let event = guest.set_mode(SeatMode::Agent, "person-1");
    assert_eq!(
        event,
        SeatEvent::ModeChanged {
            from: SeatMode::Human,
            to: SeatMode::Agent,
            actor_id: "person-1".to_owned(),
            note: None,
        }
    );
    guest.windows();
    app.roundtrip();
    assert_eq!(app.app.keys[2..], [(42, true), (42, false)]);

    assert_eq!(
        guest.ok(click_at(point(&window, 10, 10))),
        ActionData::Empty
    );
    // Reading the accessibility tree is allowed whoever drives.
    guest.set_mode(SeatMode::Human, "person-1");
    let ActionData::A11yTree { tree } = guest.ok(a11y_tree(None)) else {
        panic!("not a tree");
    };
    assert_eq!(tree.window_id, window.id);
}

#[test]
fn the_agent_asks_for_a_person_and_stops_driving() {
    let mut guest = Guest::start(Viewport::default());
    let request = ControlAction::RequestHuman {
        reason: "MFA code needed".to_owned(),
    };
    guest.send(&HostMessage::Action {
        id: 1,
        action: request,
    });
    // Viewers and listeners hear of the handover before the agent hears
    // back.
    let mut frame = None;
    let mut requested = None;
    let result = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Mode {
            mode,
            actor_id,
            reason,
        }) => {
            frame = Some((mode, actor_id, reason));
            None
        }
        GuestMessage::Event {
            event: SeatEvent::HumanRequested { reason },
        } => {
            requested = Some(reason);
            None
        }
        GuestMessage::ActionResult { result, .. } => Some(result),
        _ => None,
    });
    assert_eq!(requested.as_deref(), Some("MFA code needed"));
    assert_eq!(
        result,
        ActionOutcome::Ok {
            data: ActionData::Empty
        }
    );
    assert_eq!(
        frame,
        Some((
            SeatMode::Human,
            "agent".to_owned(),
            Some("MFA code needed".to_owned())
        ))
    );
    assert_eq!(
        refused(guest.act(type_text("123456"))),
        "seat_in_human_mode"
    );
    // So is a secret.
    let secret = ControlAction::TypeSecret {
        secret: SecretString::new("hunter2"),
        expected_window_id: None,
    };
    assert_eq!(refused(guest.act(secret)), "seat_in_human_mode");
    // Looking stays allowed.
    assert_eq!(guest.windows(), []);
}

#[test]
fn a_screen_the_seat_cant_show_keeps_the_one_it_has() {
    let mut guest = Guest::start(Viewport::default());
    let size = |width, height, dpr| Viewport { width, height, dpr };
    let config = |guest: &mut Guest| {
        guest.until(|message| match message {
            GuestMessage::Stream(StreamFrame::Config { viewport, .. }) => Some(viewport),
            _ => None,
        })
    };
    assert_eq!(config(&mut guest), Viewport::default());
    for viewport in [
        size(0, 0, 1.0),
        size(20_000, 20_000, 1.0),
        size(800, 600, 0.0),
        size(800, 600, -1.0),
        size(800, 600, 100.0),
    ] {
        guest.send(&HostMessage::ConfigureSeat {
            spec: SeatSpec {
                viewport,
                ..SeatSpec::default()
            },
        });
        assert_eq!(config(&mut guest), Viewport::default(), "{viewport:?}");
    }
    // A viewer's resize is held to the same bounds.
    for viewport in [size(0, 0, 1.0), size(20_000, 20_000, 1.0)] {
        guest.send(&HostMessage::Stream(StreamFrame::Resize(viewport)));
        assert_eq!(config(&mut guest), Viewport::default(), "{viewport:?}");
    }
    let ActionData::Screenshot { width, height, .. } = guest.ok(ControlAction::Screenshot) else {
        panic!("not a screenshot");
    };
    assert_eq!((width, height), (1440, 900));

    guest.send(&HostMessage::Stream(StreamFrame::Resize(size(
        800, 600, 2.0,
    ))));
    assert_eq!(config(&mut guest), size(800, 600, 2.0));
}

#[test]
fn an_agent_on_a_read_only_seat_cant_hand_it_to_a_person() {
    let mut guest = Guest::start(Viewport::default());
    let event = guest.set_mode(SeatMode::Observe, "host");
    assert!(matches!(
        event,
        SeatEvent::ModeChanged {
            to: SeatMode::Observe,
            ..
        }
    ));
    let ActionOutcome::Err { code, .. } = guest.act(ControlAction::RequestHuman {
        reason: "let me in".to_owned(),
    }) else {
        panic!("an observed Seat was handed to a person");
    };
    assert_eq!(code, "seat_in_observe_mode");
    // Still read-only: a viewer's input goes nowhere, and the agent is
    // refused as before.
    let ActionOutcome::Err { code, .. } = guest.act(ControlAction::Type {
        expected_window_id: None,
        text: "x".to_owned(),
    }) else {
        panic!("the agent typed on a read-only Seat");
    };
    assert_eq!(code, "seat_in_observe_mode");
}

#[test]
fn a_result_too_large_to_send_is_answered_not_dropped() {
    let mut guest = Guest::start(Viewport::default());
    guest.set_mode(SeatMode::Human, "person-1");
    // Control characters grow sixfold as JSON escapes: this clipboard fits
    // a stream frame, but not a control message.
    guest.send(&HostMessage::Stream(StreamFrame::Clipboard {
        mime: "text/plain;charset=utf-8".to_owned(),
        data: vec![1; 4 << 20],
    }));
    let ActionOutcome::Err { code, .. } = guest.act(ControlAction::ClipboardGet) else {
        panic!("the oversized clipboard was sent");
    };
    assert_eq!(code, "payload_too_large");
    // The connection carries on.
    assert_eq!(guest.windows(), []);
}

#[test]
fn a_burst_of_actions_gets_every_result() {
    const ACTIONS: u64 = 3000;
    let mut guest = Guest::start(Viewport::default());
    // The host sends the burst while reading nothing: far more results
    // than the guest queues for a host that isn't reading.
    let mut writer = guest.host.try_clone().expect("clone");
    let sending = thread::spawn(move || {
        for id in 1..=ACTIONS {
            let action = HostMessage::Action {
                id,
                action: ControlAction::Windows,
            };
            writer
                .write_all(&encode_host_message(&action).expect("encodes"))
                .expect("sends");
        }
    });
    thread::sleep(Duration::from_millis(500));

    let mut answered = Vec::new();
    while answered.len() < usize::try_from(ACTIONS).expect("count") {
        if let GuestMessage::ActionResult { id, result } = guest.recv() {
            assert!(matches!(result, ActionOutcome::Ok { .. }), "{result:?}");
            answered.push(id);
        }
    }
    sending.join().expect("sent");
    assert_eq!(answered, (1..=ACTIONS).collect::<Vec<_>>());
    guest.next_id = ACTIONS;
    assert_eq!(guest.windows(), []);
}

#[test]
fn a_host_that_stops_reading_is_disconnected_rather_than_lose_a_result() {
    let mut guest = Guest::start(Viewport::default());
    // The host reads up to the first result, then stops. What comes next
    // is far larger than the socket holds, the event echoing this text and
    // the clipboard's: the guest's writer stays on it, so nothing behind it
    // leaves the queue.
    let text = "a".repeat(2 << 20);
    guest.send(&HostMessage::Action {
        id: 1,
        action: ControlAction::ClipboardSet { text },
    });
    guest.send(&HostMessage::Action {
        id: 2,
        action: ControlAction::ClipboardGet,
    });
    guest
        .until(|message| matches!(message, GuestMessage::ActionResult { id: 1, .. }).then_some(()));
    // A viewer's resizes each answer with a config frame, which overflow
    // the queue before the last action's result comes.
    let resize = encode_host_message(&HostMessage::Stream(StreamFrame::Resize(
        Viewport::default(),
    )))
    .expect("encodes");
    for _ in 0..5_000 {
        guest.host.write_all(&resize).expect("sends");
    }
    guest.send(&HostMessage::Action {
        id: 3,
        action: ControlAction::Windows,
    });

    // The guest hangs up while the host still reads nothing: writing to it
    // fails once it has.
    let deadline = Instant::now() + TIMEOUT;
    let hung_up = loop {
        if let Err(error) = guest.host.write_all(&resize) {
            break error;
        }
        assert!(Instant::now() < deadline, "the guest never hung up");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(
        matches!(
            hung_up.kind(),
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
        ),
        "{hung_up}"
    );

    // What it sent before never holds the result.
    let mut received = std::mem::take(&mut guest.received);
    loop {
        let mut chunk = [0; 16 * 1024];
        match guest.host.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => received.extend_from_slice(&chunk[..read]),
            // Linux resets a socket closed with unread data, once the data
            // that came before is read.
            Err(error) if error.kind() == ErrorKind::ConnectionReset => break,
            Err(error) => panic!("reading what the guest sent failed: {error}"),
        }
    }
    let mut answered = false;
    loop {
        match decode_guest_message(&received) {
            Ok((message, used)) => {
                received.drain(..used);
                answered |= matches!(message, GuestMessage::ActionResult { id: 3, .. });
            }
            Err(RpcError::Incomplete { .. }) => break,
            Err(error) => panic!("the guest sent a bad message: {error}"),
        }
    }
    assert!(!answered, "the result came after all");

    // A new connection starts clean.
    guest.reconnect();
    assert!(matches!(guest.recv(), GuestMessage::Ready { .. }));
    assert_eq!(guest.windows(), []);
}

/// A small change after the screen has been still for a while, as typing
/// one key is: on a recorded Seat it streams as H.264, so the replay, made
/// of the video alone, has it, whether or not anyone watches. Otherwise it
/// is a sharp tile of just what changed.
#[test]
fn a_recorded_seat_streams_a_small_change_as_video_with_no_viewer() {
    for record in [true, false] {
        let viewport = Viewport::default();
        let mut guest = Guest::start(viewport);
        // Wait for the initial handshake and `ConfigureSeat` to take effect
        // before opening the window, so `set_theme` can't queue a second
        // full-screen red frame behind `open_red_toplevel`.
        assert!(matches!(guest.recv(), GuestMessage::Ready { .. }));
        guest.until(|message| {
            matches!(message, GuestMessage::Stream(StreamFrame::Config { .. })).then_some(())
        });
        guest.send(&HostMessage::ConfigureSeat {
            spec: SeatSpec {
                record,
                ..SeatSpec::default()
            },
        });
        guest.until(|message| {
            matches!(message, GuestMessage::Stream(StreamFrame::Config { .. })).then_some(())
        });

        let mut app = Client::connect(&guest.wayland);
        let (surface, ..) = open_red_toplevel(&mut app);
        let (width, height) = app.app.configured.expect("configured");
        // Wait for the red window's crisp full-screen refresh, in bands
        // across the screen, to end BEFORE calling `guest.windows()` (which
        // discards earlier stream frames). Its last band proves the encoder
        // finished both the window's initial video frame and its
        // post-motion refresh, even when debug OpenH264 takes > 1 s on a
        // busy CI runner.
        let mut red = false;
        guest.until(|message| match message {
            GuestMessage::Stream(StreamFrame::Tile {
                x: 0,
                y,
                width,
                height,
                webp,
            }) if width == viewport.width => {
                let (_, _, rgba) = decode_webp(&webp);
                red |= rgba.as_chunks::<4>().0.contains(&[255, 0, 0, 255]);
                (red && y + height == viewport.height).then_some(())
            }
            _ => None,
        });
        assert_eq!(guest.windows().len(), 1);
        // Past the motion rate window before the single small update.
        thread::sleep(Duration::from_millis(1100));

        let buffer = app.buffer(width, height, [0, 255, 0, 255]);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 8, 8);
        surface.commit();
        app.roundtrip();
        // The taskbar's clock may tick meanwhile, as a tile of its own:
        // only a tile showing the green update is the one sent for it.
        // Video carries no size: `None`.
        let picture = guest.until(|message| match message {
            GuestMessage::Stream(StreamFrame::Video { .. }) => Some(None),
            GuestMessage::Stream(StreamFrame::Tile {
                width,
                height,
                webp,
                ..
            }) => {
                let (_, _, rgba) = decode_webp(&webp);
                let green = rgba.as_chunks::<4>().0.contains(&[0, 255, 0, 255]);
                green.then_some(Some((width, height)))
            }
            _ => None,
        });
        match (record, picture) {
            (true, None) => {}
            (false, Some((width, height))) => {
                assert!(width <= 16 && height <= 16, "{width}x{height}");
            }
            (record, picture) => panic!("recorded {record}: {picture:?}"),
        }
        assert!(guest.shut_down().is_ok());
    }
}

#[test]
fn a_host_asks_for_the_whole_screen_again_for_a_new_viewer() {
    let mut guest = Guest::start(Viewport::default());
    // The cursor goes out once a host connects, and again only when it
    // changes or the host asks for the whole screen.
    let first_cursor =
        |message| matches!(message, GuestMessage::Stream(StreamFrame::Cursor { .. }));
    guest.until(|message| first_cursor(message).then_some(()));

    guest.send(&HostMessage::Refresh);
    let (mut cursor, mut screen) = (false, false);
    while !(cursor && screen) {
        match guest.recv() {
            GuestMessage::Stream(StreamFrame::Cursor { .. }) => cursor = true,
            GuestMessage::Stream(StreamFrame::Video { keyframe: true, .. }) => screen = true,
            GuestMessage::Stream(StreamFrame::Tile {
                x: 0,
                y: 0,
                width,
                height,
                ..
            }) if (width, height) == (1440, 900) => screen = true,
            _ => {}
        }
    }
    assert!(guest.shut_down().is_ok());
}

/// Follows a Seat's stream as a viewer shows it, to tell whether a picture
/// streamed shows a red pixel.
struct Shown {
    video: openh264::decoder::Decoder,
}

impl Shown {
    fn new() -> Self {
        Self {
            video: openh264::decoder::Decoder::new().expect("decoder"),
        }
    }

    /// Whether `frame` is a picture over `at` showing red there: every
    /// video frame goes to the decoder, as a viewer's would.
    fn red_at(&mut self, frame: &StreamFrame, at: Point) -> bool {
        let (px, py) = (i32::from(at.x), i32::from(at.y));
        match frame {
            StreamFrame::Video { h264, .. } => {
                let Ok(Some(picture)) = self.video.decode(h264) else {
                    return false;
                };
                let (luma, _, chroma) = picture.strides();
                let (x, y) = (usize::from(at.x), usize::from(at.y));
                // Red in BT.709: dark luma, chroma far towards red.
                picture.y()[y * luma + x] < 110 && picture.v()[y / 2 * chroma + x / 2] > 200
            }
            StreamFrame::Tile {
                x,
                y,
                width,
                height,
                webp,
            } => {
                let (tx, ty) = (px - i32::from(*x), py - i32::from(*y));
                if !(0..i32::from(*width)).contains(&tx) || !(0..i32::from(*height)).contains(&ty) {
                    return false;
                }
                let (tile_width, _, rgba) = decode_webp(webp);
                let [red, green, blue, _] = pixel(&rgba, tile_width, tx, ty);
                red > 200 && green < 60 && blue < 60
            }
            _ => false,
        }
    }
}

/// Whether `frame` shows the whole 1440 by 900 screen.
fn whole_screen(frame: &StreamFrame) -> bool {
    matches!(
        frame,
        StreamFrame::Video { keyframe: true, .. }
            | StreamFrame::Tile {
                x: 0,
                y: 0,
                width: 1440,
                height: 900,
                ..
            }
    )
}

#[test]
fn a_seat_nobody_watches_streams_no_picture_yet_screenshots_and_shows_all_once_watched() {
    let mut guest = Guest::start(Viewport::default());
    // Every frame streamed, in order: what a viewer would have shown.
    let mut streamed = Vec::new();
    loop {
        let message = guest.recv();
        if let GuestMessage::Stream(frame) = message {
            let cursor = matches!(frame, StreamFrame::Cursor { .. });
            streamed.push(frame);
            if cursor {
                break;
            }
        }
    }
    guest.send(&HostMessage::SetWatched { watched: false });
    // Answered in order: the guest has heard it before the app draws.
    let settled = guest.start_action(ControlAction::Windows);
    loop {
        match guest.recv() {
            GuestMessage::Stream(frame) => streamed.push(frame),
            GuestMessage::ActionResult { id, .. } if id == settled => break,
            _ => {}
        }
    }

    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let listed = guest.start_action(ControlAction::Windows);
    let shot = guest.start_action(ControlAction::Screenshot);
    let (mut windows, mut screenshot) = (None, None);
    while windows.is_none() || screenshot.is_none() {
        match guest.recv() {
            GuestMessage::Stream(frame) => streamed.push(frame),
            GuestMessage::ActionResult { id, result } if id == listed => windows = Some(result),
            GuestMessage::ActionResult { id, result } if id == shot => screenshot = Some(result),
            _ => {}
        }
    }
    let Some(ActionOutcome::Ok {
        data: ActionData::Windows { windows },
    }) = windows
    else {
        panic!("no windows: {windows:?}");
    };
    let inside = point(&windows[0], 20, 20);
    let Some(ActionOutcome::Ok {
        data: ActionData::Screenshot { data, .. },
    }) = screenshot
    else {
        panic!("not a screenshot: {screenshot:?}");
    };
    let (width, _, rgba) = decode_webp(&data);
    assert_eq!(
        pixel(&rgba, width, inside.x.into(), inside.y.into()),
        [255, 0, 0, 255],
        "a screenshot shows what nobody watches"
    );
    // Pictures already on their way may still have come, but none
    // showed the window.
    let mut shown = Shown::new();
    for frame in &streamed {
        assert!(
            !shown.red_at(frame, inside),
            "streamed unwatched: {frame:?}"
        );
    }

    // Watched again, the whole screen goes out, window and all.
    guest.send(&HostMessage::SetWatched { watched: true });
    loop {
        if let GuestMessage::Stream(frame) = guest.recv()
            && shown.red_at(&frame, inside)
        {
            assert!(whole_screen(&frame), "first shown in part: {frame:?}");
            break;
        }
    }
    assert!(guest.shut_down().is_ok());
}

#[test]
fn apps_reach_the_hosts_egress_proxy_through_the_seats_loopback() {
    // The host's side, apart from the guest's own directory.
    let host_dir = test_dir();
    let _ = std::fs::remove_dir_all(&host_dir);
    std::fs::create_dir_all(&host_dir).expect("test dir");
    // The host's proxy, as gVisor bind-mounts it.
    let egress = host_dir.join("egress.sock");
    let host_proxy = std::os::unix::net::UnixListener::bind(&egress).expect("binds");
    // The browser, which writes down how it was started.
    let started = host_dir.join("browser.txt");
    let script = format!(
        "{{ printf '%s\\n' \"$@\"; env; }} > {0}.tmp && mv {0}.tmp {0}",
        started.display()
    );
    let mut guest = Guest::start_in(test_dir(), Viewport::default(), |config| {
        config.browser = "/bin/sh".into();
        config.browser_args = vec!["-c".into(), script.into(), "sh".into()];
        config.egress = Some(Upstream::Unix(egress));
    });
    guest.ok(ControlAction::Launch(Launch::Browser {
        url: Some("https://example.test/".to_owned()),
    }));
    let deadline = Instant::now() + TIMEOUT;
    let started = loop {
        if let Ok(started) = std::fs::read_to_string(&started) {
            break started;
        }
        assert!(Instant::now() < deadline, "the browser never started");
        thread::sleep(Duration::from_millis(20));
    };
    let lines: Vec<&str> = started.lines().collect();
    let proxy = lines
        .first()
        .and_then(|flag| flag.strip_prefix("--proxy-server="))
        .expect("the browser is told of the proxy")
        .to_owned();
    // Its DevTools listen on the Seat's loopback alone, on a profile in the
    // Seat's home, as Chromium 136 and later need for remote debugging.
    let profile = format!(
        "--user-data-dir={}",
        guest.dir.join("home/.config/hotseat-chromium").display()
    );
    assert_eq!(
        lines.get(1..7),
        Some(
            &[
                "--force-renderer-accessibility",
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=9222",
                profile.as_str(),
                "--",
                "https://example.test/"
            ][..]
        )
    );
    let address = proxy
        .strip_prefix("http://127.0.0.1:")
        .expect("on loopback");
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        assert!(
            lines.contains(&format!("{name}={proxy}").as_str()),
            "{name}: {started}"
        );
    }
    for name in ["NO_PROXY", "no_proxy"] {
        assert!(
            lines.contains(&format!("{name}=localhost,127.0.0.1,::1").as_str()),
            "{name}: {started}"
        );
    }
    assert!(
        !lines.iter().any(|line| line.starts_with("DISPLAY=")),
        "no X11 display without Xwayland: {started}"
    );

    // What an app sends there reaches the host's proxy, and back.
    let mut app = std::net::TcpStream::connect(format!("127.0.0.1:{address}")).expect("connects");
    app.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    let request = b"CONNECT example.test:443 HTTP/1.1\r\n\r\n";
    app.write_all(request).expect("writes");
    let (mut host, _) = host_proxy
        .accept()
        .expect("the guest dials the host's proxy");
    host.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    let mut received = vec![0; request.len()];
    host.read_exact(&mut received).expect("reads");
    assert_eq!(received, request);
    let answer = b"HTTP/1.1 200 OK\r\n\r\n";
    host.write_all(answer).expect("answers");
    let mut answered = vec![0; answer.len()];
    app.read_exact(&mut answered).expect("reads");
    assert_eq!(answered, answer);
    assert!(guest.shut_down().is_ok());
    let _ = std::fs::remove_dir_all(&host_dir);
}

#[test]
fn apps_find_the_x11_display_when_x11_apps_may_run() {
    let dir = test_dir();
    let socket_dir = dir.join(".X11-unix");
    let started = dir.join("browser.txt");
    let script = format!("env > {0}.tmp && mv {0}.tmp {0}", started.display());
    let configured = socket_dir.clone();
    let mut guest = Guest::start_in(dir, Viewport::default(), move |config| {
        config.browser = "/bin/sh".into();
        config.browser_args = vec!["-c".into(), script.into(), "sh".into()];
        // Never started here: no X11 app connects.
        config.xwayland = Some(XWaylandConfig {
            binary: "no-such-xwayland".into(),
            socket_dir: configured,
        });
    });
    guest.ok(ControlAction::Launch(Launch::Browser {
        url: Some("https://example.test/".to_owned()),
    }));
    let deadline = Instant::now() + TIMEOUT;
    let env = loop {
        if let Ok(env) = std::fs::read_to_string(&started) {
            break env;
        }
        assert!(Instant::now() < deadline, "the browser never started");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(env.lines().any(|line| line == "DISPLAY=:0"), "{env}");
    assert!(socket_dir.join("X0").exists());
    assert!(guest.shut_down().is_ok());
    assert!(
        !socket_dir.join("X0").exists(),
        "the display goes with the guest"
    );
}

/// Waits for the file at `path`, and returns what it holds.
fn written(path: &std::path::Path) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            break text;
        }
        assert!(Instant::now() < deadline, "{} never came", path.display());
        thread::sleep(Duration::from_millis(20));
    }
}

/// The middle of `rect`, as a point to click.
fn middle(rect: Rect) -> Point {
    Point {
        x: u16::try_from(rect.x() + rect.width() / 2).expect("x"),
        y: u16::try_from(rect.y() + rect.height() / 2).expect("y"),
    }
}

#[test]
fn the_start_menu_starts_an_app_or_the_browser_with_its_flags() {
    let dir = test_dir();
    let apps = dir.join("applications");
    let notes_out = dir.join("notes.txt");
    let browser_out = dir.join("browser.txt");
    let record = |out: &std::path::Path| {
        format!(
            "printf '%s\\n' \"$@\" > {0}.tmp && mv {0}.tmp {0}",
            out.display()
        )
    };
    let notes_script = format!("#!/bin/sh\n{}\n", record(&notes_out));
    let browser_script = record(&browser_out);
    let configured = apps.clone();
    let mut guest = Guest::start_in(dir, Viewport::default(), move |config| {
        std::fs::create_dir_all(&configured).expect("mkdir");
        let notes = configured.join("notes-app");
        std::fs::write(&notes, notes_script).expect("writes");
        std::fs::set_permissions(&notes, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
        std::fs::write(
            configured.join("notes.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Notes\nComment=Jot things down\n\
                 Exec=\"{}\" --new-note %U\n",
                notes.display()
            ),
        )
        .expect("writes");
        config.browser = "/bin/sh".into();
        config.browser_args = vec!["-c".into(), browser_script.into(), "sh".into()];
        config.apps_dirs = vec![configured];
    });

    // Where the guest draws the launcher and the menu's apps.
    let viewport = Viewport::default();
    let mut desk = WindowManager::new(
        viewport.width,
        viewport.height,
        Theme::default(),
        SeatMode::Agent,
    );
    desk.set_apps(discover_apps(
        &[apps],
        &[],
        std::ffi::OsStr::new("/bin/sh"),
        &Trust::default(),
    ));
    let launcher = middle(desk.taskbar_layout().expect("taskbar").launcher);
    for event in [
        InputEvent::PointerDown {
            x: launcher.x,
            y: launcher.y,
            button: MouseButton::Left,
        },
        InputEvent::PointerUp {
            x: launcher.x,
            y: launcher.y,
            button: MouseButton::Left,
        },
    ] {
        desk.handle_input(&event, Instant::now());
    }
    let names: Vec<&str> = desk
        .launcher_matches()
        .map(|app| app.name.as_str())
        .collect();
    assert_eq!(names, ["Web Browser", "Notes"]);
    let notes_row = middle(
        desk.launcher_menu_layout()
            .expect("open")
            .item(1)
            .expect("shown"),
    );

    // Clicking the launcher opens the menu; clicking an app starts it,
    // with its own arguments.
    guest.ok(click_at(launcher));
    guest.ok(click_at(notes_row));
    assert_eq!(written(&notes_out), "--new-note\n");

    // Searching and pressing Enter starts the browser with the Seat's
    // flags.
    guest.ok(click_at(launcher));
    guest.ok(type_text("web"));
    guest.ok(ControlAction::Key {
        chord: "Enter".to_owned(),
        expected_window_id: None,
    });
    let started = written(&browser_out);
    assert!(
        started
            .lines()
            .any(|line| line == "--remote-debugging-port=9222"),
        "{started}"
    );
    assert!(guest.shut_down().is_ok());
}

/// The pointer events `app` got, once the compositor's are in.
fn pointer(app: &mut Client) -> Vec<PointerEvent> {
    app.roundtrip();
    app.app.pointer.clone()
}

fn presses(events: &[PointerEvent]) -> usize {
    events
        .iter()
        .filter(|event| **event == PointerEvent::Button(0x110, true))
        .count()
}

#[test]
fn the_agent_clicks_an_element_by_its_ref_until_the_ref_goes_stale() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let window = guest.until(|message| match message {
        GuestMessage::Event {
            event: SeatEvent::WindowChanged { windows },
        } if windows.len() == 1 => windows.into_iter().next(),
        _ => None,
    });
    assert!(window.focused);

    // An app that exposes nothing is still its window's own element.
    let ActionData::A11yTree { tree } = guest.ok(a11y_tree(None)) else {
        panic!("not a tree");
    };
    assert_eq!(tree.window_id, window.id);
    let [element] = tree.nodes.as_slice() else {
        panic!("one element: {tree:?}");
    };
    assert_eq!(
        (
            element.element_ref.as_str(),
            element.role.as_str(),
            element.name.as_str()
        ),
        ("e1", "window", "Inbox")
    );
    let bounds = element.bounds.expect("on the screen");
    assert_eq!(
        bounds,
        A11yBounds {
            x: u16::try_from(window.x).expect("x"),
            y: u16::try_from(window.y).expect("y"),
            width: u16::try_from(window.width).expect("width"),
            height: u16::try_from(window.height).expect("height"),
        }
    );

    // The click lands in its middle, in the app's own coordinates.
    let by_ref = |clicks, expected: Option<&str>| {
        ControlAction::Click(ClickAction {
            target: ClickTarget::Ref("e1".to_owned()),
            button: MouseButton::Left,
            clicks,
            expected_window_id: expected.map(str::to_owned),
        })
    };
    let before = presses(&pointer(&mut app));
    assert_eq!(
        guest.ok(by_ref(ClickCount::Single, Some(&window.id))),
        ActionData::Empty
    );
    let middle = (
        f64::from(bounds.width / 2),
        f64::from(bounds.y + bounds.height / 2) - f64::from(window.y + TITLEBAR_HEIGHT),
    );
    let events = pointer(&mut app);
    assert!(
        events.contains(&PointerEvent::Motion(middle.0, middle.1)),
        "{events:?}"
    );
    assert_eq!(presses(&events), before + 1);
    assert_eq!(
        guest.ok(by_ref(ClickCount::Double, None)),
        ActionData::Empty
    );
    assert_eq!(presses(&pointer(&mut app)), before + 3);

    // Guarded by another window's focus, nothing reaches the app.
    assert_eq!(
        refused(guest.act(by_ref(ClickCount::Single, Some("999")))),
        "window_focus_mismatch"
    );
    let guarded = ControlAction::Type {
        text: "x".to_owned(),
        expected_window_id: Some("999".to_owned()),
    };
    assert_eq!(refused(guest.act(guarded)), "window_focus_mismatch");
    assert_eq!(presses(&pointer(&mut app)), before + 3);
    assert_eq!(app.app.keys, []);

    // A ref the last tree didn't give is no element.
    let missing = ControlAction::Click(ClickAction::left(ClickTarget::Ref("e2".to_owned())));
    assert_eq!(refused(guest.act(missing)), "element_not_found");

    // Once its window closes, the ref clicks nothing.
    drop(app);
    let deadline = Instant::now() + TIMEOUT;
    while !guest.windows().is_empty() {
        assert!(Instant::now() < deadline, "the window never closed");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        refused(guest.act(by_ref(ClickCount::Single, None))),
        "stale_ref"
    );
    assert_eq!(refused(guest.act(a11y_tree(None))), "window_not_found");
    assert_eq!(
        refused(guest.act(a11y_tree(Some(&window.id)))),
        "window_not_found"
    );
}

#[test]
fn a_ref_whose_window_is_minimized_clicks_nothing_beneath_it() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    let (_surface, _xdg, toplevel) = open_red_toplevel(&mut app);
    let ActionData::A11yTree { tree } = guest.ok(a11y_tree(None)) else {
        panic!("not a tree");
    };
    assert_eq!(tree.nodes[0].element_ref, "e1");

    toplevel.set_minimized();
    app.roundtrip();
    let deadline = Instant::now() + TIMEOUT;
    while !guest.windows().iter().all(|window| window.minimized) {
        assert!(Instant::now() < deadline, "the window never minimized");
        thread::sleep(Duration::from_millis(20));
    }
    let before = presses(&pointer(&mut app));
    let by_ref = ControlAction::Click(ClickAction::left(ClickTarget::Ref("e1".to_owned())));
    assert_eq!(refused(guest.act(by_ref)), "stale_ref");
    assert_eq!(presses(&pointer(&mut app)), before);
    assert!(guest.windows().iter().all(|window| window.minimized));
}

#[test]
fn a_ref_whose_window_moved_or_resized_is_stale() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    let (_surface, _xdg, toplevel) = open_red_toplevel(&mut app);
    let ActionData::A11yTree { tree } = guest.ok(a11y_tree(None)) else {
        panic!("not a tree");
    };
    assert_eq!(tree.nodes[0].element_ref, "e1");
    let before = presses(&pointer(&mut app));

    // Maximizing resizes/moves the window without refreshing `a11y_tree`.
    toplevel.set_maximized();
    app.roundtrip();
    let by_ref = ControlAction::Click(ClickAction::left(ClickTarget::Ref("e1".to_owned())));
    assert_eq!(refused(guest.act(by_ref)), "stale_ref");
    assert_eq!(presses(&pointer(&mut app)), before);
}

/// An app exposing one button far below its window's client area. Asked
/// to scroll it into view, it tells `entered` and waits on `release` for
/// where the button comes to rest in the window, or `None` to refuse.
#[derive(Debug)]
struct Scroller {
    entered: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<Option<Rect>>>,
    extents: Mutex<Option<Rect>>,
}

impl A11yBackend for Scroller {
    fn snapshot(&self, _: &str, _: u8) -> Result<Vec<RawA11yNode>, A11yError> {
        Ok(vec![RawA11yNode {
            role: "push button".to_owned(),
            name: "Send".to_owned(),
            bounds: *self.extents.lock().expect("lock"),
            object: Some((":1.7".to_owned(), "/send".to_owned())),
            children: Vec::new(),
        }])
    }

    fn scroll_to(&self, _: &Accessible) -> Result<(), A11yError> {
        self.entered.lock().expect("lock").send(()).expect("told");
        let rest = self.release.lock().expect("lock").recv().ok().flatten();
        let Some(rest) = rest else {
            return Err(A11yError("can't scroll".to_owned()));
        };
        *self.extents.lock().expect("lock") = Some(rest);
        Ok(())
    }

    fn extents(&self, _: &Accessible) -> Result<Option<Rect>, A11yError> {
        Ok(*self.extents.lock().expect("lock"))
    }
}

/// A guest whose one window's button, `e2`, must scroll into view, and
/// the test's ends of its [`Scroller`].
struct Unscrolled {
    guest: Guest,
    app: Client,
    toplevel: wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel,
    window: WindowInfo,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<Option<Rect>>,
}

impl Unscrolled {
    fn start() -> Self {
        let (told, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let scroller = Arc::new(Scroller {
            entered: Mutex::new(told),
            release: Mutex::new(released),
            extents: Mutex::new(Rect::new(10, 5000, 40, 20)),
        });
        let mut guest = Guest::start_in(test_dir(), Viewport::default(), |config| {
            config.a11y = Some(scroller);
        });
        let mut app = Client::connect(&guest.wayland);
        let (_surface, _xdg, toplevel) = open_red_toplevel(&mut app);
        let window = guest.windows().remove(0);
        let ActionData::A11yTree { tree } = guest.ok(a11y_tree(None)) else {
            panic!("not a tree");
        };
        let button = &tree.nodes[0].children[0];
        assert_eq!((button.element_ref.as_str(), button.bounds), ("e2", None));
        Self {
            guest,
            app,
            toplevel,
            window,
            entered,
            release,
        }
    }

    /// Clicks `e2`, guarded by its window's focus when `guarded`, and
    /// waits for the app to be asked to scroll it: returns the click's id.
    fn click(&mut self, guarded: bool) -> u64 {
        let id = self.guest.start_action(ControlAction::Click(ClickAction {
            target: ClickTarget::Ref("e2".to_owned()),
            button: MouseButton::Left,
            clicks: ClickCount::Single,
            expected_window_id: guarded.then(|| self.window.id.clone()),
        }));
        self.entered.recv_timeout(TIMEOUT).expect("asked to scroll");
        id
    }

    /// Lets the app scroll the button to `rest`, or refuse, then answers
    /// the click `id`.
    fn release(&mut self, id: u64, rest: Option<Rect>) -> ActionOutcome {
        self.release.send(rest).expect("released");
        self.guest.result(id)
    }

    fn presses(&mut self) -> usize {
        presses(&pointer(&mut self.app))
    }
}

#[test]
fn a_ref_below_the_fold_is_scrolled_into_view_and_clicked_where_it_rests() {
    let mut seat = Unscrolled::start();
    let id = seat.click(true);
    let clicked = seat.release(id, Rect::new(10, 20, 40, 20));
    assert_eq!(
        clicked,
        ActionOutcome::Ok {
            data: ActionData::Empty
        }
    );
    // The button's middle, in the app's own coordinates.
    let events = pointer(&mut seat.app);
    assert!(
        events.contains(&PointerEvent::Motion(30.0, 30.0)),
        "{events:?}"
    );
    assert_eq!(presses(&events), 1);
    let reported = seat.guest.until(|message| match message {
        GuestMessage::Event {
            event: SeatEvent::ActionPerformed { action, .. },
        } => Some(action),
        _ => None,
    });
    assert!(matches!(reported, ControlAction::Click(_)), "{reported:?}");
    // Scrolling invalidates other cached pre-scroll refs in the window so a
    // subsequent click cannot hit shifted coordinates.
    let stale = seat.guest.act(ControlAction::Click(ClickAction {
        target: ClickTarget::Ref("e1".to_owned()),
        button: MouseButton::Left,
        clicks: ClickCount::Single,
        expected_window_id: None,
    }));
    assert_eq!(refused(stale), "element_not_found");
}

#[test]
fn a_ref_that_stays_below_the_fold_or_wont_scroll_clicks_nothing() {
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    let still = seat.release(id, Rect::new(10, 4000, 40, 20));
    assert_eq!(refused(still), "element_offscreen");
    // Refresh the accessibility tree before retrying, as the first scroll
    // invalidated pre-scroll refs.
    let _ = seat.guest.ok(a11y_tree(None));
    let id = seat.click(false);
    assert_eq!(refused(seat.release(id, None)), "element_offscreen");
    assert_eq!(seat.presses(), 0);
}

#[test]
fn a_person_taking_over_while_it_scrolls_gets_no_click() {
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    seat.guest.set_mode(SeatMode::Human, "person");
    let refused_click = seat.release(id, Rect::new(10, 20, 40, 20));
    assert_eq!(refused(refused_click), "seat_in_human_mode");
    assert_eq!(seat.presses(), 0);
}

#[test]
fn a_window_that_moves_or_loses_focus_while_it_scrolls_gets_no_click() {
    // Maximized: moved and resized under the button.
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    seat.toplevel.set_maximized();
    seat.app.roundtrip();
    let deadline = Instant::now() + TIMEOUT;
    while seat.guest.windows()[0].width == seat.window.width {
        assert!(Instant::now() < deadline, "the window never maximized");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        refused(seat.release(id, Rect::new(10, 20, 40, 20))),
        "stale_ref"
    );
    assert_eq!(seat.presses(), 0);

    // Minimized.
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    seat.toplevel.set_minimized();
    seat.app.roundtrip();
    let deadline = Instant::now() + TIMEOUT;
    while !seat.guest.windows()[0].minimized {
        assert!(Instant::now() < deadline, "the window never minimized");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        refused(seat.release(id, Rect::new(10, 20, 40, 20))),
        "stale_ref"
    );
    assert_eq!(seat.presses(), 0);

    // Another window takes the focus a guarded click names.
    let mut seat = Unscrolled::start();
    let id = seat.click(true);
    let mut other = Client::connect(&seat.guest.wayland);
    open_red_window(&mut other);
    let deadline = Instant::now() + TIMEOUT;
    while seat
        .guest
        .windows()
        .iter()
        .any(|window| window.id == seat.window.id && window.focused)
    {
        assert!(Instant::now() < deadline, "the focus never moved");
        thread::sleep(Duration::from_millis(20));
    }
    let refused_click = seat.release(id, Rect::new(10, 20, 40, 20));
    assert_eq!(refused(refused_click), "window_focus_mismatch");
    assert_eq!(seat.presses(), 0);

    // Closed.
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    seat.toplevel.destroy();
    seat.app.roundtrip();
    let deadline = Instant::now() + TIMEOUT;
    while !seat.guest.windows().is_empty() {
        assert!(Instant::now() < deadline, "the window never closed");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        refused(seat.release(id, Rect::new(10, 20, 40, 20))),
        "stale_ref"
    );
}

#[test]
fn a_click_scrolled_for_a_host_that_left_is_dropped() {
    let mut seat = Unscrolled::start();
    let id = seat.click(false);
    seat.guest
        .host
        .shutdown(std::net::Shutdown::Both)
        .expect("hung up");
    seat.guest.reconnect();
    assert!(matches!(seat.guest.recv(), GuestMessage::Ready { .. }));
    seat.release
        .send(Rect::new(10, 20, 40, 20))
        .expect("released");
    // Long past the scroll settling: then nothing of it reaches the new
    // host, and the app got no click.
    thread::sleep(Duration::from_millis(750));
    let windows = seat.guest.start_action(ControlAction::Windows);
    seat.guest.until(|message| match message {
        GuestMessage::ActionResult { id: stale, .. } if stale == id => {
            panic!("the old host's click was answered to the new one")
        }
        GuestMessage::ActionResult { id: done, .. } => (done == windows).then_some(()),
        _ => None,
    });
    assert_eq!(seat.presses(), 0);
}

#[test]
fn a_secret_is_typed_but_reported_redacted() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let window = guest.windows().remove(0);
    let secret = ControlAction::TypeSecret {
        secret: SecretString::new("hi"),
        expected_window_id: Some(window.id),
    };
    assert_eq!(guest.ok(secret), ActionData::Empty);
    let reported = guest.until(|message| match message {
        GuestMessage::Event {
            event: SeatEvent::ActionPerformed { action, .. },
        } => Some(action),
        _ => None,
    });
    let ControlAction::TypeSecret { secret, .. } = reported else {
        panic!("not the secret: {reported:?}");
    };
    assert_eq!(secret.expose(), SecretString::REDACTED);
    app.roundtrip();
    assert_eq!(
        app.app.keys,
        [(35, true), (35, false), (23, true), (23, false)]
    );

    // A character no key types is refused without naming it.
    let untypable = ControlAction::TypeSecret {
        secret: SecretString::new("pass\u{1F511}"),
        expected_window_id: None,
    };
    let ActionOutcome::Err { code, message } = guest.act(untypable) else {
        panic!("typed the untypable");
    };
    assert_eq!(code, "invalid_input");
    assert!(
        !message.contains('\u{1F511}') && !message.contains("pass"),
        "{message}"
    );
}

#[test]
fn a_wait_answers_after_its_time_while_other_actions_carry_on() {
    let mut guest = Guest::start(Viewport::default());
    // Let the first desktop frame finish before timing the concurrent Wait.
    assert_eq!(guest.windows(), []);
    let started = Instant::now();
    guest.send(&HostMessage::Action {
        id: 100,
        action: ControlAction::Wait {
            ms: WaitMs::try_from(300).expect("valid"),
        },
    });
    // The desktop answers meanwhile.
    assert_eq!(guest.windows(), []);
    assert!(started.elapsed() < Duration::from_millis(300));
    let result = guest.until(|message| match message {
        GuestMessage::ActionResult { id: 100, result } => Some(result),
        _ => None,
    });
    assert_eq!(
        result,
        ActionOutcome::Ok {
            data: ActionData::Empty
        }
    );
    assert!(started.elapsed() >= Duration::from_millis(300));
    // Reported once it ran, as every action is.
    let reported = guest.until(|message| match message {
        GuestMessage::Event {
            event: SeatEvent::ActionPerformed { action, .. },
        } => Some(action),
        _ => None,
    });
    assert_eq!(
        reported,
        ControlAction::Wait {
            ms: WaitMs::try_from(300).expect("valid"),
        }
    );
}

#[test]
fn a_program_launches_directly_with_its_arguments() {
    let mut guest = Guest::start(Viewport::default());
    let out = guest.dir.join("launched");
    let script = format!(
        "printf '%s\\n' \"$@\" > {0}.tmp && mv {0}.tmp {0}",
        out.display()
    );
    guest.ok(ControlAction::Launch(Launch::Program {
        program: "/bin/sh".to_owned(),
        args: vec![
            "-c".to_owned(),
            script,
            "sh".to_owned(),
            "a b".to_owned(),
            "$HOME;".to_owned(),
        ],
    }));
    let deadline = Instant::now() + TIMEOUT;
    let launched = loop {
        if let Ok(launched) = std::fs::read_to_string(&out) {
            break launched;
        }
        assert!(Instant::now() < deadline, "the program never started");
        thread::sleep(Duration::from_millis(20));
    };
    // Each argument as given, with no shell between.
    assert_eq!(launched, "a b\n$HOME;\n");
    let missing = ControlAction::Launch(Launch::Program {
        program: "/no/such/program".to_owned(),
        args: Vec::new(),
    });
    assert_eq!(refused(guest.act(missing)), "launch_failed");
}

/// What a person chooses in Settings switches the desktop at once, wins
/// over the theme the host configures, and is there again after a reboot;
/// a request that isn't a theme is refused.
#[test]
fn a_persons_theme_outlasts_the_hosts_and_a_reboot() {
    let home = test_dir();
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("home");
    let start = || {
        let dir = test_dir();
        let socket = shell_ipc::socket_path(&dir.join("run"));
        let files = dir.join("files");
        let home = home.clone();
        let guest = Guest::start_in(dir, Viewport::default(), move |config| {
            config.home = home;
        });
        (guest, socket, files)
    };
    let (mut guest, socket, files) = start();
    let mut settings = ShellClient::connect(&socket).expect("connects");
    let info = settings.request(&ShellRequest::GetInfo).expect("info");
    assert_eq!(info.scheme, ColorScheme::Light);
    assert_eq!(info.files_dir, files);
    assert_eq!((info.viewport.width, info.viewport.height), (1440, 900));

    let dunes = Some(Wallpaper::Preset(WallpaperPreset::Dunes));
    let chosen = Theme::Config(Box::new(ThemeConfig {
        mode: Some(ColorScheme::Dark),
        dark: Some(ThemePalette {
            wallpaper: dunes.clone(),
            ..ThemePalette::default()
        }),
        ..ThemeConfig::default()
    }));
    let info = settings
        .request(&ShellRequest::SetTheme {
            theme: chosen.clone(),
        })
        .expect("sets");
    assert_eq!(info.scheme, ColorScheme::Dark);

    guest.send(&HostMessage::ConfigureSeat {
        spec: SeatSpec::default(),
    });
    guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Config { .. }) => Some(()),
        _ => None,
    });
    let info = settings.request(&ShellRequest::GetInfo).expect("info");
    assert_eq!(info.scheme, ColorScheme::Dark, "the person's choice wins");
    let Theme::Config(config) = info.theme else {
        panic!("a full theme");
    };
    assert_eq!(config.dark.and_then(|palette| palette.wallpaper), dunes);

    let mut raw = UnixStream::connect(&socket).expect("connects");
    raw.write_all(b"{\"type\":\"set_egress\"}\n")
        .expect("sends");
    let mut answer = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&raw), &mut answer).expect("answers");
    assert!(answer.starts_with("{\"error\":"), "{answer}");

    let deadline = Instant::now() + TIMEOUT;
    while shell_ipc::load_theme(&home, None).is_none() {
        assert!(Instant::now() < deadline, "the theme was never saved");
        thread::sleep(Duration::from_millis(10));
    }
    drop(settings);
    assert!(guest.shut_down().is_ok());

    let (_guest, socket, _) = start();
    let mut settings = ShellClient::connect(&socket).expect("connects");
    let info = settings.request(&ShellRequest::GetInfo).expect("info");
    assert_eq!(info.scheme, ColorScheme::Dark, "after a reboot");
    std::fs::remove_dir_all(&home).expect("cleans up");
}

/// The configuration the guest shows, after the host's last message.
/// Files a person drops reach the app under the point as `file:` URIs where
/// they were staged for the drop, never outside it, and only while a person
/// drives.
#[test]
fn a_persons_dropped_files_reach_the_app_under_them() {
    let mut guest = Guest::start(Viewport::default());
    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let qh = app.queue.handle();
    let manager: wl_data_device_manager::WlDataDeviceManager = app
        .globals
        .bind(&qh, 3..=3, ())
        .expect("data device manager");
    let _device = manager.get_data_device(&app.seat, &qh, ());
    app.roundtrip();
    let at = point(&guest.windows().remove(0), 5, 5);
    let drop_at = |paths: &[&str]| {
        HostMessage::Stream(StreamFrame::FileDrop {
            x: at.x,
            y: at.y,
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        })
    };

    // While the agent drives, a viewer's drop goes nowhere.
    guest.send(&drop_at(&["q1 report.pdf"]));
    guest.windows();
    app.roundtrip();
    assert_eq!(app.app.drag_offer, None);

    guest.set_mode(SeatMode::Human, "person-1");
    // Paths that climb out of the drop folder are left out; none left,
    // nothing is dropped.
    guest.send(&drop_at(&["../escape", "/etc/passwd"]));
    guest.windows();
    app.roundtrip();
    assert_eq!(app.app.drag_offer, None);
    guest.send(&drop_at(&["../escape", "q1 report.pdf", "drops/ü.png"]));
    guest.windows();
    app.roundtrip();
    let offer = app
        .app
        .drag_offer
        .clone()
        .expect("the drop reached the app");
    let (mut ours, theirs) = UnixStream::pair().expect("pair");
    offer.receive(
        "text/uri-list".to_owned(),
        std::os::fd::AsFd::as_fd(&theirs),
    );
    drop(theirs);
    app.roundtrip();
    let mut uris = String::new();
    ours.read_to_string(&mut uris).expect("reads");
    let drops = guest.dir.join("files/.cache/hotseat-drops");
    let drops = drops.to_str().expect("a UTF-8 test path");
    assert_eq!(
        uris,
        format!("file://{drops}/q1%20report.pdf\r\nfile://{drops}/drops/%C3%BC.png\r\n")
    );
}

/// Files a person drops on the empty desktop are moved onto it from where
/// they were staged and show as icons; a drop on a window stays the window's, even one that takes no
/// drops.
#[test]
fn a_persons_files_dropped_on_the_desktop_land_on_it() {
    let dir = test_dir();
    let mut guest = Guest::start_in(dir.clone(), Viewport::default(), |_| {});
    let drops = dir.join("files/.cache/hotseat-drops");
    std::fs::create_dir_all(drops.join("drops")).expect("files");
    std::fs::create_dir_all(dir.join("home")).expect("home");
    std::fs::write(drops.join("q1 report.pdf"), b"%PDF").expect("a file");
    std::fs::write(drops.join("drops/notes.md"), b"# notes").expect("a file");
    guest.set_mode(SeatMode::Human, "person-1");
    // The Trash takes the first tile, so the first file the second, below.
    let first_icon = |guest: &mut Guest| {
        let ActionData::Screenshot { data, .. } = guest.ok(ControlAction::Screenshot) else {
            panic!("not a screenshot");
        };
        let (width, _, rgba) = decode_webp(&data);
        (116..204)
            .step_by(4)
            .flat_map(|y| (12..100).step_by(4).map(move |x| (x, y)))
            .map(|(x, y)| pixel(&rgba, width, x, y))
            .collect::<Vec<_>>()
    };
    let bare = first_icon(&mut guest);

    guest.send(&HostMessage::Stream(StreamFrame::FileDrop {
        x: 600,
        y: 300,
        paths: vec!["q1 report.pdf".to_owned(), "drops/notes.md".to_owned()],
    }));
    let desktop = dir.join("home/Desktop");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if desktop.join("q1 report.pdf").is_file()
            && desktop.join("notes.md").is_file()
            && first_icon(&mut guest) != bare
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        std::fs::read(desktop.join("q1 report.pdf")).expect("moved"),
        b"%PDF"
    );
    assert_eq!(
        std::fs::read(desktop.join("notes.md")).expect("moved"),
        b"# notes"
    );
    assert!(
        !drops.join("q1 report.pdf").exists(),
        "nothing stays staged"
    );
    assert_ne!(first_icon(&mut guest), bare, "the icons show");

    let mut app = Client::connect(&guest.wayland);
    open_red_window(&mut app);
    let at = point(&guest.windows().remove(0), 5, 5);
    guest.send(&HostMessage::Stream(StreamFrame::FileDrop {
        x: at.x,
        y: at.y,
        paths: vec!["q1 report.pdf".to_owned()],
    }));
    guest.windows();
    let mut names: Vec<_> = std::fs::read_dir(&desktop)
        .expect("the desktop")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["notes.md", "q1 report.pdf"]);
}

/// A built-in app hands a file to the viewer of the person driving, only
/// from the files directory, and one the host could get.
#[test]
fn an_app_downloads_only_a_file_in_the_files_directory() {
    let dir = test_dir();
    let socket = shell_ipc::socket_path(&dir.join("run"));
    let files = dir.join("files");
    let mut guest = Guest::start_in(dir, Viewport::default(), |_| {});
    std::fs::create_dir_all(files.join("reports")).expect("files");
    std::fs::write(files.join("reports/q1.pdf"), b"%PDF").expect("a file");
    let mut app = ShellClient::connect(&socket).expect("connects");

    let download = |path: &str| ShellRequest::Download {
        path: path.to_owned(),
    };
    // While the agent drives, nobody's viewer gets it.
    let error = app
        .request(&download("reports/q1.pdf"))
        .expect_err("the agent drives");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    guest.set_mode(SeatMode::Human, "person-1");
    app.request(&download("reports/q1.pdf")).expect("downloads");
    let path = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::FileDownload { path }) => Some(path),
        _ => None,
    });
    assert_eq!(path, "reports/q1.pdf");

    for refused in ["../host.sock", "/etc/passwd", "reports", "missing.pdf"] {
        let error = app.request(&download(refused)).expect_err(refused);
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{refused}");
    }
    // None of them reached the viewer: the next stream frame is the
    // cursor the host asks for again.
    guest.send(&HostMessage::Refresh);
    guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::FileDownload { path }) => panic!("downloaded {path}"),
        GuestMessage::Stream(StreamFrame::Cursor { .. }) => Some(()),
        _ => None,
    });
}

/// A built-in app opens a file by its absolute path in the Seat's browser,
/// as a `file:` URI.
#[test]
fn an_app_opens_a_file_in_the_browser() {
    let dir = test_dir();
    let socket = shell_ipc::socket_path(&dir.join("run"));
    let started = dir.join("browser.txt");
    let script = format!(
        "printf '%s\\n' \"$@\" > {0}.tmp && mv {0}.tmp {0}",
        started.display()
    );
    let _guest = Guest::start_in(dir, Viewport::default(), |config| {
        config.browser = "/bin/sh".into();
        config.browser_args = vec!["-c".into(), script.into(), "sh".into()];
    });
    let mut app = ShellClient::connect(&socket).expect("connects");
    let open = |path: &str| ShellRequest::Open {
        path: path.into(),
        app_id: None,
    };

    let error = app.request(&open("notes.md")).expect_err("a relative path");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    app.request(&open("/home/seat/Documents/Q4 Summary.pdf"))
        .expect("opens");
    let deadline = Instant::now() + TIMEOUT;
    let started = loop {
        if let Ok(started) = std::fs::read_to_string(&started) {
            break started;
        }
        assert!(Instant::now() < deadline, "the browser never started");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        started.lines().last(),
        Some("file:///home/seat/Documents/Q4%20Summary.pdf")
    );
}

/// A script at `path` that writes its arguments, one per line, to
/// `path.out` once it ran.
fn recorder(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let out = path.with_extension("out");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.tmp' && mv '{0}.tmp' '{0}'\n",
        out.display()
    );
    std::fs::write(path, script).expect("writes");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// The arguments the [`recorder`] at `path` ran with, once it ran; the
/// record is taken, so the next run writes a new one.
fn recorded(path: &std::path::Path) -> Vec<String> {
    let out = path.with_extension("out");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(&out) {
            std::fs::remove_file(&out).expect("takes the record");
            return text.lines().map(str::to_owned).collect();
        }
        assert!(Instant::now() < deadline, "{} never ran", path.display());
        thread::sleep(Duration::from_millis(20));
    }
}

/// In `bin`, a [`recorder`] for a viewer, a reader, an editor and a
/// browser, and an applications directory whose entries say which files
/// the first three open and whose `mimeapps.list` makes the viewer PDFs'
/// default app.
fn handler_apps(bin: &std::path::Path) -> (PathBuf, [PathBuf; 4]) {
    let _ = std::fs::remove_dir_all(bin);
    let apps = bin.join("applications");
    std::fs::create_dir_all(&apps).expect("apps");
    let scripts = ["viewer", "reader", "editor", "browser"].map(|name| bin.join(name));
    for script in &scripts {
        recorder(script);
    }
    for (script, name, args, types) in [
        (&scripts[0], "Viewer", " --view %f", "application/pdf;"),
        (
            &scripts[1],
            "Reader",
            " %U",
            "application/pdf;text/markdown;",
        ),
        (&scripts[2], "Editor", "", "text/plain;"),
    ] {
        let text = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=\"{}\"{args}\nMimeType={types}\n",
            script.display()
        );
        let id = name.to_lowercase();
        std::fs::write(apps.join(format!("{id}.desktop")), text).expect("writes");
    }
    std::fs::write(
        apps.join("mimeapps.list"),
        "[Default Applications]\napplication/pdf=viewer.desktop\n",
    )
    .expect("writes");
    (apps, scripts)
}

/// A built-in app opens a file with the app the XDG MIME specifications
/// pick, by the desktop entries' `MimeType` and `mimeapps.list`, with the
/// file as one argument; or with one it chose of those that open it; and
/// the browser opens what nothing else does.
#[test]
fn an_app_opens_a_file_with_its_default_app_or_one_it_chose() {
    let dir = test_dir();
    let socket = shell_ipc::socket_path(&dir.join("run"));
    let bin = test_dir();
    let (apps, [viewer, reader, editor, browser]) = handler_apps(&bin);
    let browser_program = browser.clone();
    let _guest = Guest::start_in(dir, Viewport::default(), move |config| {
        config.browser = browser_program.into();
        config.apps_dirs = vec![apps];
    });
    let mut app = ShellClient::connect(&socket).expect("connects");
    let pdf = std::path::Path::new("/home/seat/Documents/Q4 Summary $HOME.pdf");

    let handlers: Vec<(String, String)> = app
        .handlers(pdf)
        .expect("lists")
        .into_iter()
        .map(|handler| (handler.id, handler.name))
        .collect();
    let named = |id: &str, name: &str| (id.to_owned(), name.to_owned());
    assert_eq!(
        handlers,
        [
            named("viewer", "Viewer"),
            named("reader", "Reader"),
            named("hotseat-browser", "Web Browser"),
        ]
    );
    let error = app
        .handlers(std::path::Path::new("notes.md"))
        .expect_err("a relative path");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);

    app.open_with(pdf, None).expect("opens");
    assert_eq!(
        recorded(&viewer),
        ["--view", "/home/seat/Documents/Q4 Summary $HOME.pdf"]
    );
    app.open_with(pdf, Some("reader"))
        .expect("opens with the reader");
    assert_eq!(
        recorded(&reader),
        ["file:///home/seat/Documents/Q4%20Summary%20%24HOME.pdf"]
    );
    app.open_with(pdf, Some("hotseat-browser"))
        .expect("opens in the browser");
    assert_eq!(
        recorded(&browser).last().map(String::as_str),
        Some("file:///home/seat/Documents/Q4%20Summary%20%24HOME.pdf")
    );
    let error = app
        .open_with(pdf, Some("editor"))
        .expect_err("the editor doesn't open PDFs");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);

    // Markdown is text: the editor opens it too, the path appended to an
    // `Exec` without a field code.
    let notes = std::path::Path::new("/home/seat/Documents/notes.md");
    app.open_with(notes, Some("editor")).expect("opens");
    assert_eq!(recorded(&editor), ["/home/seat/Documents/notes.md"]);
    // Nothing but the browser opens an archive.
    app.open_with(std::path::Path::new("/home/seat/Documents/a.zip"), None)
        .expect("opens");
    assert_eq!(
        recorded(&browser).last().map(String::as_str),
        Some("file:///home/seat/Documents/a.zip")
    );
    std::fs::remove_dir_all(&bin).expect("cleans up");
}

/// An app makes one of the apps that open a file in the home its type's
/// default: the choice goes to the user's own `mimeapps.list`, over the
/// system's, and the next file of the type opens with it at once; a path
/// outside the home, a file of no type and an app that doesn't open it
/// are refused, writing nothing.
#[test]
fn an_app_makes_a_files_default_app_in_the_users_list_at_once() {
    let dir = test_dir();
    let socket = shell_ipc::socket_path(&dir.join("run"));
    let home = test_dir();
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("home");
    let bin = test_dir();
    let (apps, [viewer, reader, _, browser]) = handler_apps(&bin);
    let (browser_program, apps_home) = (browser.clone(), home.clone());
    let _guest = Guest::start_in(dir, Viewport::default(), move |config| {
        config.browser = browser_program.into();
        config.apps_dirs = vec![apps];
        config.home = apps_home;
    });
    let mut app = ShellClient::connect(&socket).expect("connects");
    let pdf = home.join("files/report.pdf");
    let mut set_default = |path: PathBuf, app_id: &str| {
        app.request(&ShellRequest::SetDefaultHandler {
            path,
            app_id: app_id.to_owned(),
        })
    };

    let outside = home.parent().expect("a parent").join("report.pdf");
    for (path, app_id) in [
        (outside, "reader"),
        (home.join("files/../../report.pdf"), "reader"),
        (PathBuf::from("files/report.pdf"), "reader"),
        (home.join("files/README"), "reader"),
        (pdf.clone(), "no-such-app"),
        (pdf.clone(), "editor"),
        (pdf.clone(), "../reader"),
    ] {
        let error = set_default(path.clone(), app_id).expect_err("refused");
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{path:?} {app_id}");
    }
    let list = home.join(".config/mimeapps.list");
    assert!(!list.exists(), "nothing was written");

    set_default(pdf.clone(), "reader").expect("chosen");
    assert_eq!(
        std::fs::read_to_string(&list).expect("written"),
        "[Default Applications]\napplication/pdf=reader.desktop;\n"
    );
    let handlers: Vec<String> = app
        .handlers(&pdf)
        .expect("lists")
        .into_iter()
        .map(|handler| handler.id)
        .collect();
    assert_eq!(handlers, ["reader", "viewer", "hotseat-browser"]);
    let other = home.join("files/other.pdf");
    app.open_with(&other, None).expect("opens");
    assert_eq!(recorded(&reader), [format!("file://{}", other.display())]);
    // Choosing again changes it back, as live.
    app.request(&ShellRequest::SetDefaultHandler {
        path: other.clone(),
        app_id: "viewer".to_owned(),
    })
    .expect("chosen");
    app.open_with(&pdf, None).expect("opens");
    assert_eq!(
        recorded(&viewer),
        ["--view".to_owned(), pdf.display().to_string()]
    );
    std::fs::remove_dir_all(&bin).expect("cleans up");
    std::fs::remove_dir_all(&home).expect("cleans up");
}

fn configured(guest: &mut Guest, spec: SeatSpec) {
    guest.send(&HostMessage::ConfigureSeat { spec });
    guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Config { .. }) => Some(()),
        _ => None,
    });
}

fn color(hex: &str) -> hotseat_proto::HexColor {
    hex.parse().expect("a color")
}

/// A guest the host configured with `theme`, which saves a person's
/// choices in a new home, and an app connected to its shell socket.
fn personalized(theme: Theme) -> (Guest, ShellClient, PathBuf) {
    let home = test_dir();
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("home");
    let dir = test_dir();
    let socket = shell_ipc::socket_path(&dir.join("run"));
    let saved_home = home.clone();
    let mut guest = Guest::start_in(dir, Viewport::default(), move |config| {
        config.home = saved_home;
    });
    configured(
        &mut guest,
        SeatSpec {
            theme,
            ..SeatSpec::default()
        },
    );
    let app = ShellClient::connect(&socket).expect("connects");
    (guest, app, home)
}

/// The person's choices saved in `home`, once `done` holds for them.
fn saved_choices(home: &std::path::Path, done: impl Fn(&str) -> bool) -> String {
    let file = home.join(".config/hotseat/settings.json");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let saved = std::fs::read_to_string(&file).unwrap_or_default();
        if done(&saved) {
            return saved;
        }
        assert!(Instant::now() < deadline, "never saved: {saved}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// An app may choose only the desktop's look: the host's chrome, font,
/// launcher icon and colors stay, live and in the saved file.
#[test]
fn an_app_chooses_only_the_desktops_look() {
    let host = Theme::Config(Box::new(ThemeConfig {
        chrome: Some(WindowChrome::Windowed),
        font: Some("Inter".to_owned()),
        light: Some(ThemePalette {
            surface: Some(color("#FAFAFA")),
            wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Mesh)),
            ..ThemePalette::default()
        }),
        ..ThemeConfig::default()
    }));
    let (guest, mut app, home) = personalized(host);
    let tampered = Theme::Config(Box::new(ThemeConfig {
        chrome: Some(WindowChrome::Borderless),
        font: Some("/root/evil.ttf".to_owned()),
        launcher_icon: Some("/etc/shadow".to_owned()),
        taskbar: Some(TaskbarPosition::Top),
        clock: Some(false),
        light: Some(ThemePalette {
            accent: Some(color("#E11D48")),
            surface: Some(color("#000000")),
            border: Some(color("#000000")),
            text: Some(color("#000000")),
            ..ThemePalette::default()
        }),
        ..ThemeConfig::default()
    }));
    let info = app
        .request(&ShellRequest::SetTheme { theme: tampered })
        .expect("sets");
    let config = shell_ipc::theme_config(&info.theme);
    assert_eq!(config.chrome, Some(WindowChrome::Windowed));
    assert_eq!(config.font.as_deref(), Some("Inter"));
    assert_eq!(config.launcher_icon, None);
    let light = config.light.expect("a light palette");
    assert_eq!(
        (light.surface, light.border, light.text),
        (Some(color("#FAFAFA")), None, None)
    );
    assert_eq!(config.taskbar, Some(TaskbarPosition::Top));
    assert_eq!(config.clock, Some(false));
    assert_eq!(light.accent, Some(color("#E11D48")));
    assert_eq!(
        light.wallpaper,
        Some(Wallpaper::Preset(WallpaperPreset::Mesh)),
        "never chosen, so the host's"
    );

    let saved = saved_choices(&home, |saved| saved.contains("clock"));
    for host_only in [
        "chrome",
        "font",
        "launcherIcon",
        "surface",
        "border",
        "text",
    ] {
        assert!(!saved.contains(host_only), "{host_only} in {saved}");
    }
    drop(app);
    assert!(guest.shut_down().is_ok());
    std::fs::remove_dir_all(&home).expect("cleans up");
}

/// A live update from the host wins over the person's choices it
/// overlaps, also when the host configures the Seat again; what the
/// person never chose stays the host's, and what else they chose stays
/// theirs.
#[test]
fn the_hosts_live_update_holds_over_the_choices_it_overlaps() {
    let host = Theme::Config(Box::new(ThemeConfig {
        accent: Some(color("#112233")),
        ..ThemeConfig::default()
    }));
    let (mut guest, mut app, home) = personalized(host);
    // As Settings sends each change: only what was touched.
    for choice in [
        ThemeConfig {
            taskbar: Some(TaskbarPosition::Top),
            ..ThemeConfig::default()
        },
        ThemeConfig {
            clock: Some(false),
            ..ThemeConfig::default()
        },
    ] {
        app.request(&ShellRequest::SetTheme {
            theme: Theme::Config(Box::new(choice)),
        })
        .expect("sets");
    }

    let update = Theme::Config(Box::new(ThemeConfig {
        accent: Some(color("#445566")),
        taskbar: Some(TaskbarPosition::Bottom),
        light: Some(ThemePalette {
            wallpaper: Some(Wallpaper::Preset(WallpaperPreset::Dunes)),
            ..ThemePalette::default()
        }),
        ..ThemeConfig::default()
    }));
    guest.send(&HostMessage::UpdateSeat {
        update: UpdateSeatSpec {
            theme: Some(update.clone()),
            ..UpdateSeatSpec::default()
        },
    });
    let shows_update = |info: &shell_ipc::ShellInfo| {
        let config = shell_ipc::theme_config(&info.theme);
        let light = config.light.unwrap_or_default();
        config.taskbar == Some(TaskbarPosition::Bottom)
            && config.clock == Some(false)
            && config.accent == Some(color("#445566"))
            && light.wallpaper == Some(Wallpaper::Preset(WallpaperPreset::Dunes))
    };
    let deadline = Instant::now() + TIMEOUT;
    while !shows_update(&app.request(&ShellRequest::GetInfo).expect("info")) {
        assert!(Instant::now() < deadline, "the host's update never showed");
        thread::sleep(Duration::from_millis(10));
    }
    // The host keeps its spec updated, and sends it when it connects again.
    configured(
        &mut guest,
        SeatSpec {
            theme: update,
            ..SeatSpec::default()
        },
    );
    let info = app.request(&ShellRequest::GetInfo).expect("info");
    assert!(shows_update(&info), "the update holds: {:?}", info.theme);
    // The clock stays chosen; the taskbar is the host's again.
    saved_choices(&home, |saved| {
        saved.contains("clock") && !saved.contains("taskbar")
    });
    drop(app);
    assert!(guest.shut_down().is_ok());
    std::fs::remove_dir_all(&home).expect("cleans up");
}

/// Locked host settings cannot be overridden over the shell socket or saved
/// to `settings.json`, while unset fields stay editable; live host updates
/// can change locked values, flip the mode while keeping locks, and unlock.
#[test]
fn locked_host_settings_reject_shell_overrides_and_follow_live_updates() {
    let host = Theme::Config(Box::new(ThemeConfig {
        locked: Some(true),
        mode: Some(ColorScheme::Dark),
        reduced_motion: Some(true),
        accent: Some(color("#635BFF")),
        ..ThemeConfig::default()
    }));
    let (mut guest, mut app, home) = personalized(host);

    let initial = app.request(&ShellRequest::GetInfo).expect("info");
    assert!(initial.locked.mode);
    assert!(initial.locked.reduced_motion);
    assert!(initial.locked.accent);
    assert!(!initial.locked.clock);
    assert!(!initial.locked.taskbar);

    // Attempt to override locked fields alongside an unlocked `clock: false`.
    let after = app
        .request(&ShellRequest::SetTheme {
            theme: Theme::Config(Box::new(ThemeConfig {
                locked: Some(false),
                mode: Some(ColorScheme::Light),
                reduced_motion: Some(false),
                accent: Some(color("#E11D48")),
                clock: Some(false),
                ..ThemeConfig::default()
            })),
        })
        .expect("answers");
    let config = shell_ipc::theme_config(&after.theme);
    assert_eq!(config.mode, Some(ColorScheme::Dark), "mode stays locked");
    assert_eq!(config.reduced_motion, Some(true), "motion stays locked");
    assert_eq!(config.accent, Some(color("#635BFF")), "accent stays locked");
    assert_eq!(config.clock, Some(false), "unlocked clock applies");
    assert!(after.locked.mode && after.locked.reduced_motion && after.locked.accent);
    saved_choices(&home, |saved| {
        saved.contains("clock")
            && !saved.contains("mode")
            && !saved.contains("reducedMotion")
            && !saved.contains("accent")
            && !saved.contains("locked")
    });

    // Live `Theme::Mode(Light)` flips mode while preserving existing locks.
    guest.send(&HostMessage::UpdateSeat {
        update: UpdateSeatSpec {
            theme: Some(Theme::Mode(ColorScheme::Light)),
            ..UpdateSeatSpec::default()
        },
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let info = app.request(&ShellRequest::GetInfo).expect("info");
        if info.scheme == ColorScheme::Light {
            assert!(info.locked.mode, "mode remains locked after live mode flip");
            assert!(info.locked.reduced_motion);
            assert!(info.locked.accent);
            break;
        }
        assert!(Instant::now() < deadline, "live mode update never arrived");
        thread::sleep(Duration::from_millis(10));
    }

    // Live unlock clears the lock mask and lets the user edit reducedMotion.
    guest.send(&HostMessage::UpdateSeat {
        update: UpdateSeatSpec {
            theme: Some(Theme::Config(Box::new(ThemeConfig {
                locked: Some(false),
                mode: Some(ColorScheme::Light),
                reduced_motion: Some(false),
                ..ThemeConfig::default()
            }))),
            ..UpdateSeatSpec::default()
        },
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let info = app.request(&ShellRequest::GetInfo).expect("info");
        if !info.locked.mode && !info.locked.reduced_motion {
            assert_eq!(
                shell_ipc::theme_config(&info.theme).reduced_motion,
                Some(false)
            );
            break;
        }
        assert!(Instant::now() < deadline, "live unlock never arrived");
        thread::sleep(Duration::from_millis(10));
    }

    let edited = app
        .request(&ShellRequest::SetTheme {
            theme: Theme::Config(Box::new(ThemeConfig {
                reduced_motion: Some(true),
                ..ThemeConfig::default()
            })),
        })
        .expect("sets after unlock");
    assert_eq!(
        shell_ipc::theme_config(&edited.theme).reduced_motion,
        Some(true)
    );

    drop(app);
    assert!(guest.shut_down().is_ok());
    std::fs::remove_dir_all(&home).expect("cleans up");
}

/// Switching to dark in the clock's Control Center is a choice as
/// Settings makes it: shown at once, and saved for the next boot.
#[test]
fn the_control_centers_appearance_switch_is_saved_as_settings_saves_it() {
    let (mut guest, mut app, home) = personalized(Theme::default());
    let viewport = Viewport::default();
    let mut desk = WindowManager::new(
        viewport.width,
        viewport.height,
        Theme::default(),
        SeatMode::Agent,
    );
    let clock = desk
        .taskbar_layout()
        .and_then(|layout| layout.clock)
        .expect("clock");
    let middle = |rect: Rect| Point {
        x: u16::try_from(rect.x() + rect.width() / 2).expect("x"),
        y: u16::try_from(rect.y() + rect.height() / 2).expect("y"),
    };
    let at = middle(clock);
    desk.handle_input(
        &InputEvent::PointerDown {
            x: at.x,
            y: at.y,
            button: MouseButton::Left,
        },
        Instant::now(),
    );
    let appearance = desk
        .control_center_layout()
        .expect("open")
        .part(ControlPart::Appearance);
    for target in [clock, appearance] {
        guest.ok(ControlAction::Click(ClickAction::left(ClickTarget::Point(
            middle(target),
        ))));
    }
    let info = app.request(&ShellRequest::GetInfo).expect("info");
    assert_eq!(info.scheme, ColorScheme::Dark);
    saved_choices(&home, |saved| saved.contains("dark"));
    drop(app);
    assert!(guest.shut_down().is_ok());
    std::fs::remove_dir_all(&home).expect("cleans up");
}

/// Moving the taskbar from its own menu is a choice as Settings makes
/// it: shown, and saved for the next boot.
#[test]
fn the_taskbars_menu_moves_it_as_settings_does() {
    let (mut guest, mut app, home) = personalized(Theme::default());
    let viewport = Viewport::default();
    let desk = WindowManager::new(
        viewport.width,
        viewport.height,
        Theme::default(),
        SeatMode::Agent,
    );
    let bar = desk.taskbar_layout().expect("taskbar").bar;
    let empty = Point {
        x: u16::try_from(bar.x() + bar.width() / 2).expect("x"),
        y: u16::try_from(bar.y() + bar.height() / 2).expect("y"),
    };
    guest.ok(ControlAction::Click(ClickAction {
        button: MouseButton::Right,
        ..ClickAction::left(ClickTarget::Point(empty))
    }));
    // `Taskbar position`, its submenu, `Top`.
    for chord in ["ArrowDown", "ArrowRight", "ArrowDown", "Enter"] {
        guest.ok(ControlAction::Key {
            chord: chord.to_owned(),
            expected_window_id: None,
        });
    }
    let info = app.request(&ShellRequest::GetInfo).expect("info");
    assert_eq!(
        shell_ipc::theme_config(&info.theme).taskbar,
        Some(TaskbarPosition::Top)
    );
    saved_choices(&home, |saved| saved.contains("taskbar"));
    drop(app);
    assert!(guest.shut_down().is_ok());
    std::fs::remove_dir_all(&home).expect("cleans up");
}
