//! The X11 display: bound at start, Xwayland started only when an X11 app
//! connects, here a script standing in for it.

use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hotseat_guest::xwayland::{X11Socket, XWayland};
use hotseat_proto::Viewport;

use crate::compositor::Seat;

const WAIT: Duration = Duration::from_secs(5);

/// A new empty directory.
fn scratch() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "hotseat-x11-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).expect("scratch dir");
    dir
}

/// A stand-in for Xwayland that writes what it got into `out` and exits
/// at once, before it says it is ready.
fn fake_xwayland(dir: &Path, out: &Path) -> PathBuf {
    let path = dir.join("Xwayland");
    let script = format!(
        r#"#!/bin/sh
out='{out}'
echo "$@" > "$out/args"
env > "$out/env"
open=yes
for fd in "$5" "$7" "$9" "$WAYLAND_SOCKET"; do
  [ -e "/dev/fd/$fd" ] || [ -L "/dev/fd/$fd" ] || open=no
done
echo "$open" > "$out/fds"
echo started >> "$out/runs"
"#,
        out = out.display()
    );
    {
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&path)
            .expect("script");
        std::io::Write::write_all(&mut file, script.as_bytes()).expect("write script");
    }
    path
}

/// How many times the stand-in started.
fn runs(out: &Path) -> usize {
    fs::read_to_string(out.join("runs")).map_or(0, |runs| runs.lines().count())
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Connects as an X11 app and waits to be hung up on.
fn connect_and_get_turned_away(socket: &Path) {
    let mut app = UnixStream::connect(socket).expect("connect to the X11 display");
    app.set_read_timeout(Some(WAIT)).expect("timeout");
    let mut byte = [0; 1];
    match app.read(&mut byte) {
        Ok(0) => {}
        Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
        other => panic!("the app wasn't turned away: {other:?}"),
    }
}

fn start_seat(xwayland: XWayland) -> Seat {
    let seat = Seat::start(Viewport {
        width: 1280,
        height: 800,
        dpr: 1.0,
    });
    seat.with(move |compositor| compositor.enable_xwayland(xwayland));
    seat
}

#[test]
fn an_x11_app_starts_xwayland_and_only_then() {
    let dir = scratch();
    let out = dir.join("out");
    fs::create_dir(&out).expect("out dir");
    let socket_dir = dir.join(".X11-unix");
    let socket = X11Socket::bind(&socket_dir, None).expect("bind");
    assert_eq!(socket.display(), ":0");
    let socket_path = socket.path().to_path_buf();
    let lock = dir.join(".X0-lock");
    assert_eq!(socket_path, socket_dir.join("X0"));
    let mode = |path: &Path| {
        fs::symlink_metadata(path)
            .expect("exists")
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!(
        mode(&socket_dir),
        0o1777,
        "sticky and open, as X servers make it"
    );
    assert_eq!(mode(&socket_path), 0o700, "the Seat user's alone");
    let pid = fs::read_to_string(&lock).expect("lock");
    assert_eq!(pid.trim(), std::process::id().to_string());

    let runtime = dir.join("runtime");
    let xwayland = XWayland::new(
        socket,
        fake_xwayland(&dir, &out).into_os_string(),
        None,
        &runtime,
    );
    assert_eq!(xwayland.display(), ":0");
    let seat = start_seat(xwayland);

    // An idle Seat runs no X server.
    thread::sleep(Duration::from_millis(200));
    assert_eq!(runs(&out), 0);

    // The first app starts it; this one exits before it is ready, so the
    // app is turned away rather than left waiting.
    connect_and_get_turned_away(&socket_path);
    assert_eq!(runs(&out), 1);
    let args = fs::read_to_string(out.join("args")).expect("args");
    let args: Vec<&str> = args.split_whitespace().collect();
    assert_eq!(args.len(), 9, "{args:?}");
    assert_eq!(args[..4], [":0", "-rootless", "-terminate", "-listenfd"]);
    assert_eq!((args[5], args[7]), ("-wm", "-displayfd"));
    for fd in [args[4], args[6], args[8]] {
        assert!(fd.parse::<u32>().is_ok(), "{args:?}");
    }
    assert_eq!(
        fs::read_to_string(out.join("fds")).expect("fds").trim(),
        "yes"
    );
    let env = fs::read_to_string(out.join("env")).expect("env");
    let var = |name: &str| {
        env.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .map(str::to_owned)
    };
    assert_eq!(var("XDG_RUNTIME_DIR"), Some(runtime.display().to_string()));
    assert!(var("WAYLAND_SOCKET").is_some_and(|fd| fd.parse::<u32>().is_ok()));
    assert!(var("PATH").is_some());
    assert_eq!(
        var("CARGO_MANIFEST_DIR"),
        None,
        "the environment is cleared"
    );

    // No restart loop: nothing starts it again until an app connects.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(runs(&out), 1);
    connect_and_get_turned_away(&socket_path);
    eventually("a second start", || runs(&out) == 2);

    // The display goes with the Seat.
    drop(seat);
    assert!(fs::symlink_metadata(&socket_path).is_err());
    assert!(fs::symlink_metadata(&lock).is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_xwayland_turns_x11_apps_away() {
    let dir = scratch();
    let socket = X11Socket::bind(&dir.join(".X11-unix"), None).expect("bind");
    let socket_path = socket.path().to_path_buf();
    let missing = OsString::from(dir.join("no-such-xwayland"));
    let seat = start_seat(XWayland::new(socket, missing, None, &dir));
    connect_and_get_turned_away(&socket_path);
    connect_and_get_turned_away(&socket_path);
    assert_eq!(
        seat.with(|compositor| compositor.windows()),
        Vec::<hotseat_proto::WindowInfo>::new()
    );
    drop(seat);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn x11_displays_take_the_first_free_number() {
    let dir = scratch();
    let first = X11Socket::bind(&dir, None).expect("first");
    let second = X11Socket::bind(&dir, None).expect("second");
    assert_eq!(
        (first.display(), second.display()),
        (":0".into(), ":1".into())
    );
    // Outside `.X11-unix`, the lock goes beside the socket.
    assert!(dir.join(".X1-lock").exists());
    // A lock another server left, or a symlink planted there, takes the
    // number.
    symlink(dir.join("elsewhere"), dir.join(".X2-lock")).expect("symlink");
    let third = X11Socket::bind(&dir, None).expect("third");
    assert_eq!(third.display(), ":3");
    assert!(
        !dir.join("elsewhere").exists(),
        "the symlink isn't followed"
    );
    drop((first, second, third));
    assert!(!dir.join("X0").exists());
    assert!(!dir.join(".X0-lock").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_x11_socket_dir_that_isnt_a_real_directory_is_refused() {
    let dir = scratch();
    let real = dir.join("real");
    fs::create_dir(&real).expect("real dir");
    let link = dir.join("link");
    symlink(&real, &link).expect("symlink");
    assert!(X11Socket::bind(&link, None).is_err());
    let file = dir.join("file");
    fs::write(&file, b"").expect("file");
    assert!(X11Socket::bind(&file, None).is_err());
    assert!(fs::read_dir(&real).expect("real").next().is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_world_writable_x11_socket_dir_that_isnt_sticky_is_refused() {
    let dir = scratch();
    let open = dir.join("open");
    fs::create_dir(&open).expect("dir");
    // Anybody could unlink the socket there and plant their own.
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).expect("chmod");
    assert!(X11Socket::bind(&open, None).is_err());
    assert!(fs::read_dir(&open).expect("open").next().is_none());
    // Sticky, as X servers make it, it serves.
    fs::set_permissions(&open, fs::Permissions::from_mode(0o1777)).expect("chmod");
    drop(X11Socket::bind(&open, None).expect("sticky"));
    let _ = fs::remove_dir_all(&dir);
}
