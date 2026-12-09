//! A host driving the whole guest over its control socket: the session,
//! the arbiter, the compositor and a real Wayland app behind it.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hotseat_guest::apps::discover_apps;
use hotseat_guest::control::{self, Endpoint, GuestConfig, GuestError};
use hotseat_guest::egress::Upstream;
use hotseat_guest::shell::wm::{TITLEBAR_HEIGHT, WindowManager};
use hotseat_guest::xwayland::XWaylandConfig;
use hotseat_proto::{
    ActionData, ActionOutcome, ClickAction, ClickTarget, ControlAction, GuestMessage, HostMessage,
    InputEvent, Launch, MouseButton, Point, RpcError, SeatEvent, SeatMode, SeatSpec, StreamFrame,
    Theme, Viewport, WindowInfo, decode_guest_message, encode_host_message,
};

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
            xwayland: None,
            files_dir: Some(dir.join("files")),
            cdp_port: hotseat_guest::cdp::DEFAULT_CDP_PORT,
            apps_dirs: Vec::new(),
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
        self.next_id += 1;
        let id = self.next_id;
        self.send(&HostMessage::Action { id, action });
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
            if let Ok(bytes) = encode_host_message(&HostMessage::Shutdown) {
                // A guest that hung up on this host waits for the next.
                if self.host.write_all(&bytes).is_err()
                    && let Ok(mut host) = UnixStream::connect(self.dir.join("host.sock"))
                {
                    let _ = host.write_all(&bytes);
                }
            }
            let _ = thread.join();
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
    ControlAction::Click(ClickAction {
        target: ClickTarget::Point(at),
        button: MouseButton::Left,
    })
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

    let text = ControlAction::Type {
        text: "hi".to_owned(),
    };
    assert_eq!(guest.ok(text), ActionData::Empty);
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
    let ActionOutcome::Err { code, .. } = guest.act(ControlAction::A11yTree) else {
        panic!("the accessibility tree isn't served yet");
    };
    assert_eq!(code, "unsupported");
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
    // Viewers hear of the handover before the agent hears back.
    let mut frame = None;
    let result = guest.until(|message| match message {
        GuestMessage::Stream(StreamFrame::Mode {
            mode,
            actor_id,
            reason,
        }) => {
            frame = Some((mode, actor_id, reason));
            None
        }
        GuestMessage::ActionResult { result, .. } => Some(result),
        _ => None,
    });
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
    let ActionOutcome::Err { code, .. } = guest.act(ControlAction::Type {
        text: "123456".to_owned(),
    }) else {
        panic!("the agent typed after handing over");
    };
    assert_eq!(code, "seat_in_human_mode");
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
        // Wait for the red window's crisp full-screen refresh tile BEFORE
        // calling `guest.windows()` (which discards earlier stream frames).
        // Receiving that tile proves the encoder finished both the window's
        // initial video frame and its post-motion refresh, even when debug
        // OpenH264 takes > 1 s on a busy CI runner.
        guest.until(|message| match message {
            GuestMessage::Stream(StreamFrame::Tile {
                x: 0,
                y: 0,
                width,
                height,
                webp,
            }) if width == viewport.width && height == viewport.height => {
                let (_, _, rgba) = decode_webp(&webp);
                rgba.as_chunks::<4>()
                    .0
                    .contains(&[255, 0, 0, 255])
                    .then_some(())
            }
            _ => None,
        });
        assert_eq!(guest.windows().len(), 1);
        // Past the 1-second motion rate window before the single small update.
        thread::sleep(Duration::from_millis(1100));

        let buffer = app.buffer(width, height, [0, 255, 0, 255]);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 8, 8);
        surface.commit();
        app.roundtrip();
        let picture = guest.until(|message| match message {
            GuestMessage::Stream(
                frame @ (StreamFrame::Video { .. } | StreamFrame::Tile { .. }),
            ) => Some(frame),
            _ => None,
        });
        match (record, picture) {
            (true, StreamFrame::Video { .. }) => {}
            (false, StreamFrame::Tile { width, height, .. }) => {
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
    guest.ok(ControlAction::Launch(Launch {
        url: "https://example.test/".to_owned(),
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
        hotseat_guest::init::seat_home(None)
            .join(".config/hotseat-chromium")
            .display()
    );
    assert_eq!(
        lines.get(1..6),
        Some(
            &[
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
    guest.ok(ControlAction::Launch(Launch {
        url: "https://example.test/".to_owned(),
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
fn middle(rect: hotseat_guest::damage::Rect) -> Point {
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
    desk.set_apps(discover_apps(&[apps], std::ffi::OsStr::new("/bin/sh")));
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
            .row(1)
            .expect("listed"),
    );

    // Clicking the launcher opens the menu; clicking an app starts it,
    // with its own arguments.
    guest.ok(click_at(launcher));
    guest.ok(click_at(notes_row));
    assert_eq!(written(&notes_out), "--new-note\n");

    // Searching and pressing Enter starts the browser with the Seat's
    // flags.
    guest.ok(click_at(launcher));
    guest.ok(ControlAction::Type {
        text: "web".to_owned(),
    });
    guest.ok(ControlAction::Key {
        chord: "Enter".to_owned(),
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
