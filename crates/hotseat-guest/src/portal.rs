//! The desktop portal's settings on the apps' session bus: the desktop's
//! light or dark color scheme and reduced-motion preference, with a signal
//! whenever either changes, so the browser's own look and its pages'
//! `prefers-color-scheme` and `prefers-reduced-motion` follow the desktop's.
//!
//! It serves each preference twice: as the portal's own
//! `org.freedesktop.appearance` `color-scheme` and `reduced-motion`, and as
//! GNOME's `org.gnome.desktop.interface` `color-scheme`, `gtk-theme`, and
//! `enable-animations`, which GTK 3 (and so Chromium) reads through the portal
//! instead when `GTK_USE_PORTAL=1`. Beside them, GNOME's font and cursor
//! settings, which never change: GTK 3 reads them through the portal too. A
//! call to any other interface, such as the file chooser's, is an unknown
//! interface, so an app falls back to its own.
//!
//! It serves on a thread of its own, asleep in `poll` until a call comes
//! from the bus or the compositor changes a setting.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hotseat_proto::ColorScheme;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::a11y::dbus::{Connection, DbusError, Kind, Message, Reader, Writer};

/// The portal's bus name and object.
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const PEER: &str = "org.freedesktop.DBus.Peer";
/// The namespaces and keys served.
const APPEARANCE: &str = "org.freedesktop.appearance";
const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
const COLOR_SCHEME: &str = "color-scheme";
const REDUCED_MOTION: &str = "reduced-motion";
const GTK_THEME: &str = "gtk-theme";
const ENABLE_ANIMATIONS: &str = "enable-animations";
const FONT_ANTIALIASING: &str = "font-antialiasing";
const FONT_HINTING: &str = "font-hinting";
const FONT_RGBA_ORDER: &str = "font-rgba-order";
const CURSOR_THEME: &str = "cursor-theme";
const CURSOR_SIZE: &str = "cursor-size";
/// The pointer's look apps draw over their windows: the image's cursor
/// theme and size, as the portal serves them and `XCURSOR_THEME` and
/// `XCURSOR_SIZE` say ([`crate::init`]).
pub(crate) const CURSOR_THEME_NAME: &str = "Adwaita";
pub(crate) const CURSOR_SIZE_PIXELS: i32 = 24;
/// The version of the settings interface served: `ReadOne` came in 2.
const VERSION: u32 = 2;
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";
const INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
/// How long the bus, started just before, has to come up and take the
/// portal's name.
const CONNECT_TIME: Duration = Duration::from_secs(5);
/// How long to wait between tries while the bus isn't listening yet.
const CONNECT_RETRY: Duration = Duration::from_millis(20);
/// How long a write to the bus may block before the portal gives up.
const WRITE_TIME: Duration = Duration::from_secs(2);

/// A setting's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Bool(bool),
    U32(u32),
    I32(i32),
    Str(&'static str),
}

impl Value {
    /// Writes it as a `v`.
    fn write(self, out: &mut Writer) {
        match self {
            Self::Bool(value) => out.variant("b", |out| out.u32(u32::from(value))),
            Self::U32(value) => out.variant("u", |out| out.u32(value)),
            Self::I32(value) => out.variant("i", |out| out.i32(value)),
            Self::Str(value) => out.variant_string("s", value),
        }
    }
}

/// One setting: its namespace, key and value.
type Setting = (&'static str, &'static str, Value);

/// The settings that follow the scheme, while it is `dark`.
const fn scheme_settings(dark: bool) -> [Setting; 3] {
    [
        // 1 prefers dark, 2 prefers light.
        (
            APPEARANCE,
            COLOR_SCHEME,
            Value::U32(if dark { 1 } else { 2 }),
        ),
        (
            GNOME_INTERFACE,
            COLOR_SCHEME,
            Value::Str(if dark { "prefer-dark" } else { "default" }),
        ),
        (
            GNOME_INTERFACE,
            GTK_THEME,
            Value::Str(if dark { "Adwaita-dark" } else { "Adwaita" }),
        ),
    ]
}

/// The settings that follow whether motion is reduced.
const fn motion_settings(reduced_motion: bool) -> [Setting; 2] {
    [
        // 0 no preference, 1 reduced motion.
        (
            APPEARANCE,
            REDUCED_MOTION,
            Value::U32(if reduced_motion { 1 } else { 0 }),
        ),
        (
            GNOME_INTERFACE,
            ENABLE_ANIMATIONS,
            Value::Bool(!reduced_motion),
        ),
    ]
}

/// How text is drawn and the pointer looks, whatever the scheme:
/// grayscale antialiasing and slight hinting, as the system's fontconfig
/// sets, and the image's cursor theme. GTK 3 on Wayland takes these from
/// GNOME's namespace through the portal, and hints `medium` where they are
/// missing, over fontconfig's `slight`, which leaves thin strokes jagged
/// at 1x.
const FIXED_SETTINGS: [Setting; 5] = [
    (GNOME_INTERFACE, FONT_ANTIALIASING, Value::Str("grayscale")),
    (GNOME_INTERFACE, FONT_HINTING, Value::Str("slight")),
    (GNOME_INTERFACE, FONT_RGBA_ORDER, Value::Str("none")),
    (GNOME_INTERFACE, CURSOR_THEME, Value::Str(CURSOR_THEME_NAME)),
    (GNOME_INTERFACE, CURSOR_SIZE, Value::I32(CURSOR_SIZE_PIXELS)),
];

/// Every setting served for `dark` and `reduced_motion`, grouped by namespace.
const fn settings(dark: bool, reduced_motion: bool) -> [Setting; 10] {
    let [appearance, gnome_scheme, gtk_theme] = scheme_settings(dark);
    let [reduced, enable_animations] = motion_settings(reduced_motion);
    let [antialiasing, hinting, rgba_order, cursor_theme, cursor_size] = FIXED_SETTINGS;
    [
        appearance,
        reduced,
        gnome_scheme,
        gtk_theme,
        enable_animations,
        antialiasing,
        hinting,
        rgba_order,
        cursor_theme,
        cursor_size,
    ]
}

/// The value of `namespace`'s `key` while `dark` and `reduced_motion` hold.
fn setting(dark: bool, reduced_motion: bool, namespace: &str, key: &str) -> Option<Value> {
    settings(dark, reduced_motion)
        .into_iter()
        .find(|(served, name, _)| *served == namespace && *name == key)
        .map(|(_, _, value)| value)
}

/// The portal's live settings, shared between the compositor and the portal thread.
#[derive(Debug)]
struct State {
    dark: AtomicBool,
    reduced_motion: AtomicBool,
}

/// The portal, serving while this is held; dropping it stops the thread.
#[derive(Debug)]
pub struct PortalHandle {
    state: Arc<State>,
    /// Wakes the thread to tell apps of a new setting, and closes to stop it.
    wake: UnixStream,
}

impl PortalHandle {
    /// Serves the portal's settings on the session bus whose socket is at
    /// `bus`, from `scheme` and `reduced_motion`, on a thread of its own. A
    /// bus that can't be reached leaves apps with their own defaults.
    ///
    /// # Errors
    ///
    /// When the thread can't start.
    pub fn start(bus: PathBuf, scheme: ColorScheme, reduced_motion: bool) -> io::Result<Self> {
        Self::spawn(scheme, reduced_motion, move |woken| connect(&bus, woken))
    }

    /// Serves on the bus `connect` joins, which gives `None` when the
    /// handle was dropped first.
    fn spawn(
        scheme: ColorScheme,
        reduced_motion: bool,
        connect: impl FnOnce(&UnixStream) -> Result<Option<Bus>, DbusError> + Send + 'static,
    ) -> io::Result<Self> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        let state = Arc::new(State {
            dark: AtomicBool::new(scheme == ColorScheme::Dark),
            reduced_motion: AtomicBool::new(reduced_motion),
        });
        let shared = Arc::clone(&state);
        thread::Builder::new()
            .name("hotseat-portal".to_owned())
            .spawn(move || {
                let served = connect(&woken).and_then(|bus| match bus {
                    Some(bus) => serve(bus, &woken, &shared),
                    None => Ok(()),
                });
                if let Err(error) = served {
                    tracing::warn!(%error, "the desktop portal stopped; apps keep their own defaults");
                }
            })?;
        Ok(Self { state, wake })
    }

    /// Serves `scheme` from now on, and tells apps when it changed.
    pub fn set_scheme(&self, scheme: ColorScheme) {
        let dark = scheme == ColorScheme::Dark;
        if self.state.dark.swap(dark, Ordering::Relaxed) != dark {
            // A full socket already holds a wake-up; a thread that stopped
            // needs none.
            let _ = (&self.wake).write(&[1]);
        }
    }

    /// Serves `reduced_motion` from now on, and tells apps when it changed.
    pub fn set_reduced_motion(&self, reduced_motion: bool) {
        if self
            .state
            .reduced_motion
            .swap(reduced_motion, Ordering::Relaxed)
            != reduced_motion
        {
            let _ = (&self.wake).write(&[1]);
        }
    }
}

/// The portal's connection to the bus, serving calls.
#[derive(Debug)]
struct Bus {
    stream: UnixStream,
    /// What was read and not yet taken as messages.
    received: Vec<u8>,
    next_serial: u32,
}

impl Bus {
    fn send(&mut self, mut message: Message) -> io::Result<()> {
        message.serial = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        self.stream.write_all(&message.encode())
    }
}

/// Waits up to `timeout` for `woken` to say something, and takes what it
/// says: whether the handle was dropped.
fn dropped(mut woken: &UnixStream, timeout: Duration) -> io::Result<bool> {
    let timeout =
        Timespec::try_from(timeout).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut fds = [PollFd::new(&woken, PollFlags::IN)];
    match poll(&mut fds, Some(&timeout)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(false),
        Ok(_) => {}
        Err(errno) => return Err(errno.into()),
    }
    let mut drain = [0; 64];
    match woken.read(&mut drain) {
        Ok(read) => Ok(read == 0),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
        Err(error) => Err(error),
    }
}

/// Joins the bus at `path` and takes the portal's name, trying again while
/// the bus, started just before, isn't listening yet: `None` when the
/// handle is dropped meanwhile (`woken` closes).
fn connect(path: &std::path::Path, woken: &UnixStream) -> Result<Option<Bus>, DbusError> {
    let deadline = Instant::now() + CONNECT_TIME;
    let mut connection = loop {
        match Connection::open(path, deadline) {
            Err(DbusError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) && Instant::now() + CONNECT_RETRY < deadline =>
            {
                if dropped(woken, CONNECT_RETRY)? {
                    return Ok(None);
                }
            }
            opened => break opened?,
        }
    };
    connection.request_name(PORTAL_NAME)?;
    let (stream, received, next_serial) = connection.into_parts();
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(WRITE_TIME))?;
    Ok(Some(Bus {
        stream,
        received,
        next_serial,
    }))
}

/// Answers calls on `bus` and signals each changed setting, until the handle
/// is dropped (`woken` closes) or the bus hangs up.
fn serve(mut bus: Bus, woken: &UnixStream, state: &State) -> Result<(), DbusError> {
    let mut told_dark = state.dark.load(Ordering::Relaxed);
    let mut told_reduced = state.reduced_motion.load(Ordering::Relaxed);
    loop {
        while let Some((message, used)) = Message::decode(&bus.received)? {
            bus.received.drain(..used);
            if let Some(answer) = answer(
                &message,
                state.dark.load(Ordering::Relaxed),
                state.reduced_motion.load(Ordering::Relaxed),
            ) {
                bus.send(answer)?;
            }
        }
        let mut fds = [
            PollFd::new(&bus.stream, PollFlags::IN),
            PollFd::new(&woken, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(errno) => return Err(io::Error::from(errno).into()),
        }
        let [from_bus, wake] = fds.map(|fd| !fd.revents().is_empty());
        if wake {
            if dropped(woken, Duration::ZERO)? {
                return Ok(());
            }
            let now_dark = state.dark.load(Ordering::Relaxed);
            if now_dark != told_dark {
                for signal in scheme_changed(now_dark) {
                    bus.send(signal)?;
                }
                told_dark = now_dark;
            }
            let now_reduced = state.reduced_motion.load(Ordering::Relaxed);
            if now_reduced != told_reduced {
                for signal in motion_changed(now_reduced) {
                    bus.send(signal)?;
                }
                told_reduced = now_reduced;
            }
        }
        if from_bus {
            let mut chunk = [0; 16 * 1024];
            match bus.stream.read(&mut chunk) {
                Ok(0) => return Err(DbusError::Protocol("the bus hung up")),
                Ok(read) => bus.received.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// A body written by `write`.
fn body(write: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut out = Writer::default();
    write(&mut out);
    out.buf
}

/// Builds a `SettingChanged` signal for one setting.
fn setting_signal((namespace, key, value): Setting) -> Message {
    Message::signal(
        PORTAL_PATH,
        SETTINGS,
        "SettingChanged",
        "ssv",
        body(|out| {
            out.string(namespace);
            out.string(key);
            value.write(out);
        }),
    )
}

/// A `SettingChanged` for each setting that follows the scheme; the font
/// and cursor settings never change, so they are never signalled.
///
/// `gtk-theme` is signalled twice. GTK 3 notifies `gtk-theme-name` before
/// it has loaded the new theme's CSS, so an app that reads its style
/// context in its `notify::gtk-theme-name` handler still sees the old
/// theme. The second notification comes once the first's reload is done,
/// and the app reads the new theme on the first change, with no timer.
fn scheme_changed(dark: bool) -> [Message; 4] {
    let [appearance, gnome_scheme, gtk_theme] = scheme_settings(dark);
    [appearance, gnome_scheme, gtk_theme, gtk_theme].map(setting_signal)
}

/// A `SettingChanged` for each setting that follows whether motion is reduced.
fn motion_changed(reduced_motion: bool) -> [Message; 2] {
    motion_settings(reduced_motion).map(setting_signal)
}

/// The strings of a call whose body is exactly `count` of them.
fn strings(call: &Message, count: usize) -> Option<Vec<String>> {
    if call.signature != "s".repeat(count) {
        return None;
    }
    let mut reader = call.reader();
    (0..count).map(|_| reader.string().ok()).collect()
}

/// The namespaces of `ReadAll`'s `as`.
fn namespaces(call: &Message) -> Option<Vec<String>> {
    if call.signature != "as" {
        return None;
    }
    let mut reader: Reader<'_> = call.reader();
    let end = reader.array(4).ok()?;
    let mut namespaces = Vec::new();
    while reader.position() < end {
        namespaces.push(reader.string().ok()?);
    }
    Some(namespaces)
}

/// Whether `ReadAll` of `namespaces` includes `namespace`: every one when
/// none is named or one is empty, else one named exactly or by a trailing
/// glob.
fn reads(namespaces: &[String], namespace: &str) -> bool {
    namespaces.is_empty()
        || namespaces
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => namespace.starts_with(prefix),
                None => pattern.is_empty() || pattern == namespace,
            })
}

/// What answers `message` while `dark` and `reduced_motion` hold: `None`
/// for anything but a method call, and for a call that wants no reply.
fn answer(message: &Message, dark: bool, reduced_motion: bool) -> Option<Message> {
    if message.kind != Kind::Call || message.no_reply_expected {
        return None;
    }
    let ours = message.path.as_deref() == Some(PORTAL_PATH);
    let member = message.member.as_deref().unwrap_or_default();
    let not_found = || Message::error_reply(message, NOT_FOUND, "Requested setting not found");
    let invalid = || Message::error_reply(message, INVALID_ARGS, "Invalid arguments");
    // `None` for arguments that aren't two strings, `Some(None)` for a
    // setting not served.
    let read = || match strings(message, 2).as_deref() {
        Some([namespace, key]) => Some(setting(dark, reduced_motion, namespace, key)),
        _ => None,
    };
    Some(match (ours, message.interface.as_deref(), member) {
        (true, Some(SETTINGS), "Read") => match read() {
            // `Read` wraps the value in a second variant, as the first
            // version of the interface did.
            Some(Some(value)) => Message::method_return(
                message,
                "v",
                body(|out| out.variant("v", |out| value.write(out))),
            ),
            Some(None) => not_found(),
            None => invalid(),
        },
        (true, Some(SETTINGS), "ReadOne") => match read() {
            Some(Some(value)) => Message::method_return(message, "v", body(|out| value.write(out))),
            Some(None) => not_found(),
            None => invalid(),
        },
        (true, Some(SETTINGS), "ReadAll") => match namespaces(message) {
            Some(namespaces) => {
                let served = settings(dark, reduced_motion);
                Message::method_return(
                    message,
                    "a{sa{sv}}",
                    body(|out| {
                        out.array(8, |out| {
                            for group in served.chunk_by(|a, b| a.0 == b.0) {
                                let namespace = group[0].0;
                                if !reads(&namespaces, namespace) {
                                    continue;
                                }
                                out.dict_entry(namespace, |out| {
                                    out.array(8, |out| {
                                        for (_, key, value) in group {
                                            out.dict_entry(key, |out| value.write(out));
                                        }
                                    });
                                });
                            }
                        });
                    }),
                )
            }
            None => invalid(),
        },
        (true, Some(PROPERTIES), "Get") => match strings(message, 2) {
            Some(args) if args == [SETTINGS, "version"] => Message::method_return(
                message,
                "v",
                body(|out| out.variant("u", |out| out.u32(VERSION))),
            ),
            _ => invalid(),
        },
        // An empty interface asks for every interface's properties.
        (true, Some(PROPERTIES), "GetAll") => match strings(message, 1).as_deref() {
            Some([interface]) if interface.is_empty() || interface == SETTINGS => {
                Message::method_return(
                    message,
                    "a{sv}",
                    body(|out| {
                        out.array(8, |out| {
                            out.dict_entry("version", |out| {
                                out.variant("u", |out| out.u32(VERSION));
                            });
                        });
                    }),
                )
            }
            _ => invalid(),
        },
        (_, Some(PEER), "Ping") => Message::method_return(message, "", Vec::new()),
        (_, Some(interface), _) if ![SETTINGS, PROPERTIES, PEER].contains(&interface) => {
            Message::error_reply(message, UNKNOWN_INTERFACE, "No such interface")
        }
        _ => Message::error_reply(message, UNKNOWN_METHOD, "No such method"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call of `member` on `interface` at the portal, from `:1.9`, with
    /// the body `write` writes as `signature`.
    fn call(
        interface: &str,
        member: &str,
        signature: &str,
        write: impl FnOnce(&mut Writer),
    ) -> Message {
        let mut call = Message::call(
            PORTAL_NAME,
            PORTAL_PATH,
            interface,
            member,
            signature,
            body(write),
        );
        call.serial = 3;
        call.sender = Some(":1.9".to_owned());
        call
    }

    fn read(member: &str, namespace: &str, key: &str) -> Message {
        call(SETTINGS, member, "ss", |out| {
            out.string(namespace);
            out.string(key);
        })
    }

    fn read_all(namespaces: &[&str]) -> Message {
        call(SETTINGS, "ReadAll", "as", |out| {
            out.array(4, |out| {
                for namespace in namespaces {
                    out.string(namespace);
                }
            });
        })
    }

    /// A variant's signature, read past.
    fn variant(reader: &mut Reader<'_>, signature: &str) {
        assert_eq!(reader.signature().expect("g"), signature);
    }

    /// A `v` of a `b`, `u`, `i` or `s`, as `b true`, `u 1` or `s default`.
    fn value(reader: &mut Reader<'_>) -> String {
        match reader.signature().expect("g").as_str() {
            "b" => format!("b {}", reader.bool().expect("b")),
            "u" => format!("u {}", reader.u32().expect("u")),
            "i" => format!("i {}", reader.i32().expect("i")),
            "s" => format!("s {}", reader.string().expect("s")),
            other => panic!("a variant of {other}"),
        }
    }

    /// The answer, as it would cross the wire.
    fn answered(call: &Message, dark: bool, reduced_motion: bool) -> Message {
        let mut answer = answer(call, dark, reduced_motion).expect("answers");
        answer.serial = 8;
        let (decoded, _) = Message::decode(&answer.encode())
            .expect("valid")
            .expect("whole");
        assert_eq!(decoded.reply_serial, Some(3));
        assert_eq!(decoded.destination.as_deref(), Some(":1.9"));
        decoded
    }

    /// The `(namespace, key, value)`s of a `ReadAll` answer.
    fn read_settings(answer: &Message) -> Vec<(String, String, String)> {
        use std::collections::HashSet;
        assert_eq!(answer.signature, "a{sa{sv}}");
        let mut reader = answer.reader();
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let end = reader.array(8).expect("a");
        while reader.position() < end {
            reader.pad(8).expect("{");
            let namespace = reader.string().expect("s");
            assert!(
                seen.insert(namespace.clone()),
                "duplicate namespace {namespace} in ReadAll"
            );
            let inner = reader.array(8).expect("a");
            while reader.position() < inner {
                reader.pad(8).expect("{");
                let key = reader.string().expect("s");
                found.push((namespace.clone(), key, value(&mut reader)));
            }
        }
        found
    }

    /// The settings that follow the scheme while it is `dark`, as
    /// `read_settings` says them.
    fn scheme(dark: bool) -> Vec<(String, String, String)> {
        let (scheme, gnome, theme) = if dark {
            ("u 1", "s prefer-dark", "s Adwaita-dark")
        } else {
            ("u 2", "s default", "s Adwaita")
        };
        [
            (APPEARANCE, COLOR_SCHEME, scheme),
            (GNOME_INTERFACE, COLOR_SCHEME, gnome),
            (GNOME_INTERFACE, GTK_THEME, theme),
        ]
        .map(|(namespace, key, value)| (namespace.to_owned(), key.to_owned(), value.to_owned()))
        .to_vec()
    }

    /// The settings that follow whether motion is reduced, as `read_settings`
    /// says them.
    fn motion(reduced_motion: bool) -> Vec<(String, String, String)> {
        let (reduced, enable) = if reduced_motion {
            ("u 1", "b false")
        } else {
            ("u 0", "b true")
        };
        [
            (APPEARANCE, REDUCED_MOTION, reduced),
            (GNOME_INTERFACE, ENABLE_ANIMATIONS, enable),
        ]
        .map(|(namespace, key, value)| (namespace.to_owned(), key.to_owned(), value.to_owned()))
        .to_vec()
    }

    /// Every setting while `dark` and `reduced_motion` hold, grouped by namespace.
    fn every(dark: bool, reduced_motion: bool) -> Vec<(String, String, String)> {
        let scheme = scheme(dark);
        let motion = motion(reduced_motion);
        let fonts = [
            (FONT_ANTIALIASING, "s grayscale"),
            (FONT_HINTING, "s slight"),
            (FONT_RGBA_ORDER, "s none"),
            (CURSOR_THEME, "s Adwaita"),
            (CURSOR_SIZE, "i 24"),
        ]
        .map(|(key, value)| (GNOME_INTERFACE.to_owned(), key.to_owned(), value.to_owned()));
        let mut every = vec![
            scheme[0].clone(),
            motion[0].clone(),
            scheme[1].clone(),
            scheme[2].clone(),
            motion[1].clone(),
        ];
        every.extend(fonts);
        every
    }

    #[test]
    fn read_answers_each_setting_in_two_variants_and_read_one_in_one() {
        for dark in [true, false] {
            for reduced_motion in [false, true] {
                for (namespace, key, expected) in every(dark, reduced_motion) {
                    let twice = answered(&read("Read", &namespace, &key), dark, reduced_motion);
                    assert_eq!((twice.kind, twice.signature.as_str()), (Kind::Return, "v"));
                    let mut reader = twice.reader();
                    variant(&mut reader, "v");
                    assert_eq!(value(&mut reader), expected, "{namespace} {key}");

                    let once = answered(&read("ReadOne", &namespace, &key), dark, reduced_motion);
                    assert_eq!((once.kind, once.signature.as_str()), (Kind::Return, "v"));
                    assert_eq!(value(&mut once.reader()), expected, "{namespace} {key}");
                }
            }
        }
    }

    #[test]
    fn a_setting_it_doesnt_have_is_not_found() {
        for (namespace, key) in [
            (APPEARANCE, "accent-color"),
            (GNOME_INTERFACE, "font-name"),
            ("org.gnome.desktop.wm.preferences", COLOR_SCHEME),
        ] {
            for member in ["Read", "ReadOne"] {
                let answer = answered(&read(member, namespace, key), true, false);
                assert_eq!(answer.kind, Kind::Error);
                assert_eq!(answer.error_name.as_deref(), Some(NOT_FOUND));
            }
        }
        let wrong = call(SETTINGS, "Read", "s", |out| out.string(APPEARANCE));
        assert_eq!(
            answered(&wrong, true, false).error_name.as_deref(),
            Some(INVALID_ARGS)
        );
    }

    #[test]
    fn read_all_gives_each_namespace_named_exactly_or_by_a_glob() {
        let all = every(true, true);
        let (appearance, gnome) = all.split_at(2);
        for (namespaces, expected) in [
            (&[][..], &all[..]),
            (&[""], &all),
            (&["*"], &all),
            (&["org.*"], &all),
            (&["org.gnome.*", "org.freedesktop.appearance*"], &all),
            (&[APPEARANCE], appearance),
            (&["org.freedesktop.*"], appearance),
            (&["org.gnome.*"], gnome),
            (&[GNOME_INTERFACE], gnome),
            (&["org.gnome.desktop.interface*"], gnome),
            (&["org.freedesktop.appearance.x"], &[]),
            (&["org.kde.*"], &[]),
        ] {
            assert_eq!(
                read_settings(&answered(&read_all(namespaces), true, true)),
                expected,
                "{namespaces:?}"
            );
        }
        assert_eq!(
            read_settings(&answered(&read_all(&["org.gnome.*"]), false, false)),
            every(false, false)[2..]
        );
    }

    #[test]
    fn its_properties_say_version_2_and_it_answers_a_ping() {
        let get = call(PROPERTIES, "Get", "ss", |out| {
            out.string(SETTINGS);
            out.string("version");
        });
        let answer = answered(&get, false, false);
        let mut reader = answer.reader();
        variant(&mut reader, "u");
        assert_eq!(reader.u32().expect("u"), 2);

        for interface in [SETTINGS, ""] {
            let all = answered(
                &call(PROPERTIES, "GetAll", "s", |out| out.string(interface)),
                false,
                false,
            );
            assert_eq!(all.signature, "a{sv}");
            let mut reader = all.reader();
            reader.array(8).expect("a");
            reader.pad(8).expect("{");
            assert_eq!(reader.string().expect("s"), "version");
            variant(&mut reader, "u");
            assert_eq!(reader.u32().expect("u"), 2);
        }

        let other = call(PROPERTIES, "Get", "ss", |out| {
            out.string(SETTINGS);
            out.string("color");
        });
        let elsewhere = call(PROPERTIES, "GetAll", "s", |out| out.string(PEER));
        for invalid in [other, elsewhere] {
            assert_eq!(
                answered(&invalid, false, false).error_name.as_deref(),
                Some(INVALID_ARGS)
            );
        }

        let ping = answered(&call(PEER, "Ping", "", |_| {}), false, false);
        assert_eq!((ping.kind, ping.body.len()), (Kind::Return, 0));
    }

    #[test]
    fn anything_else_is_unknown_and_only_calls_are_answered() {
        for interface in [
            "org.freedesktop.portal.FileChooser",
            "org.freedesktop.DBus.Introspectable",
        ] {
            assert_eq!(
                answered(&call(interface, "OpenFile", "", |_| {}), true, false)
                    .error_name
                    .as_deref(),
                Some(UNKNOWN_INTERFACE),
                "{interface}"
            );
        }
        for unknown in [
            call(SETTINGS, "Write", "", |_| {}),
            Message {
                path: Some("/elsewhere".to_owned()),
                ..read("Read", APPEARANCE, COLOR_SCHEME)
            },
        ] {
            assert_eq!(
                answered(&unknown, true, false).error_name.as_deref(),
                Some(UNKNOWN_METHOD)
            );
        }
        let signal = Message::signal(PORTAL_PATH, SETTINGS, "Read", "", Vec::new());
        assert!(answer(&signal, true, false).is_none());
    }

    #[test]
    fn a_call_that_wants_no_reply_gets_none() {
        for call in [
            read("ReadOne", APPEARANCE, COLOR_SCHEME),
            read("Read", APPEARANCE, "accent-color"),
            call(PEER, "Ping", "", |_| {}),
            call(SETTINGS, "Write", "", |_| {}),
        ] {
            let quiet = Message {
                no_reply_expected: true,
                ..call
            };
            let (decoded, _) = Message::decode(&quiet.encode())
                .expect("valid")
                .expect("whole");
            assert!(
                answer(&decoded, true, false).is_none(),
                "{:?}",
                decoded.member
            );
        }
    }

    /// Reads the next message from the portal, as the bus would.
    fn next(bus: &mut UnixStream, received: &mut Vec<u8>) -> Message {
        loop {
            if let Some((message, used)) = Message::decode(received).expect("valid") {
                received.drain(..used);
                return message;
            }
            let mut chunk = [0; 4096];
            let read = bus.read(&mut chunk).expect("reads");
            assert!(read > 0, "the portal hung up");
            received.extend_from_slice(&chunk[..read]);
        }
    }

    /// The `(namespace, key, value)` of a `SettingChanged`.
    fn setting_changed(signal: &Message) -> (String, String, String) {
        assert_eq!(signal.kind, Kind::Signal);
        assert_eq!(signal.path.as_deref(), Some(PORTAL_PATH));
        assert_eq!(signal.interface.as_deref(), Some(SETTINGS));
        assert_eq!(signal.member.as_deref(), Some("SettingChanged"));
        assert_eq!(signal.signature, "ssv");
        let mut reader = signal.reader();
        let namespace = reader.string().expect("s");
        let key = reader.string().expect("s");
        (namespace, key, value(&mut reader))
    }

    #[test]
    fn it_answers_over_the_bus_and_signals_each_new_scheme_until_dropped() {
        let (portal, mut bus) = UnixStream::pair().expect("pair");
        bus.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        // A call the portal had read before it served, and one after.
        let early = read("ReadOne", APPEARANCE, COLOR_SCHEME).encode();
        let handle = PortalHandle::spawn(ColorScheme::Light, false, move |_| {
            Ok(Some(Bus {
                stream: portal,
                received: early,
                next_serial: 5,
            }))
        })
        .expect("starts");
        let mut received = Vec::new();
        let first = next(&mut bus, &mut received);
        assert_eq!((first.kind, first.serial), (Kind::Return, 5));
        assert_eq!(value(&mut first.reader()), "u 2", "light");

        // Each setting that follows the scheme, with `gtk-theme` twice so an
        // app reads the newly loaded theme on the first change; the fonts'
        // never change, so are never signalled.
        for dark in [true, false] {
            handle.set_scheme(if dark {
                ColorScheme::Dark
            } else {
                ColorScheme::Light
            });
            let signals: Vec<_> = (0..4)
                .map(|_| setting_changed(&next(&mut bus, &mut received)))
                .collect();
            let mut expected = scheme(dark);
            expected.push(expected[2].clone());
            assert_eq!(signals, expected);
        }

        // Reduced motion signals its two keys independently of color scheme.
        for reduced in [true, false] {
            handle.set_reduced_motion(reduced);
            let signals: Vec<_> = (0..2)
                .map(|_| setting_changed(&next(&mut bus, &mut received)))
                .collect();
            assert_eq!(signals, motion(reduced));
        }

        // Unchanged scheme and motion say nothing: the next message is the
        // answer to the read after them.
        handle.set_scheme(ColorScheme::Light);
        handle.set_reduced_motion(false);
        bus.write_all(&read("Read", GNOME_INTERFACE, GTK_THEME).encode())
            .expect("writes");
        let answer = next(&mut bus, &mut received);
        assert_eq!(answer.kind, Kind::Return);
        let mut reader = answer.reader();
        variant(&mut reader, "v");
        assert_eq!(value(&mut reader), "s Adwaita");

        drop(handle);
        let mut rest = Vec::new();
        assert_eq!(bus.read_to_end(&mut rest).expect("closes"), 0, "it stops");
    }

    #[test]
    fn a_handle_dropped_while_the_bus_isnt_up_stops_connecting() {
        let (wake, woken) = UnixStream::pair().expect("pair");
        drop(wake);
        let missing = std::env::temp_dir().join("hotseat-portal-no-such-dir/bus");
        assert!(matches!(connect(&missing, &woken), Ok(None)));
    }
}
