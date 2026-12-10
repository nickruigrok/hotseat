//! The accessibility tree apps expose over AT-SPI2, read from the Seat's
//! accessibility bus with the small client in [`super::dbus`].
//!
//! The registry lists each app; each app lists its windows, named by
//! their titles. A window's elements are read depth first, each by its role,
//! name and extents in the window, until the depth, [`MAX_VISITED`] elements
//! or [`SNAPSHOT_TIMEOUT`] runs out. An element is scrolled into view with
//! `Component.ScrollTo`, each call its own connection.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::dbus::{Connection, DbusError, Writer};
use super::{A11yBackend, A11yError, Accessible, MAX_NODES, RawA11yNode};
use crate::damage::Rect;

/// How long one snapshot may take, connecting included.
pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most elements one snapshot reads, before filtering by role.
pub const MAX_VISITED: usize = 4 * MAX_NODES;
/// How long one scroll or extents call may take, connecting included.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// The path AT-SPI2 gives a missing object, such as an empty child slot.
const NULL_PATH: &str = "/org/a11y/atspi/null";
/// `ATSPI_COORD_TYPE_WINDOW`: extents in the window, which apps on Wayland
/// know, unlike where the window is on the screen.
const COORD_WINDOW: u32 = 1;
/// `ATSPI_SCROLL_ANYWHERE`: scroll as little as brings it into view.
const SCROLL_ANYWHERE: u32 = 6;

/// Reads apps' trees from the accessibility bus at a Unix socket.
#[derive(Debug, Clone)]
pub struct AtSpi {
    bus: PathBuf,
}

impl AtSpi {
    /// Reads from the bus at `bus`.
    #[must_use]
    pub const fn new(bus: PathBuf) -> Self {
        Self { bus }
    }

    /// A connection whose calls end by `deadline`.
    fn connect(&self, deadline: Instant) -> Result<Connection, A11yError> {
        Connection::open(&self.bus, deadline).map_err(A11yError::from)
    }
}

impl From<DbusError> for A11yError {
    fn from(error: DbusError) -> Self {
        Self(format!("the accessibility bus is unavailable: {error}"))
    }
}

/// An app's error answer, such as a missing `Component`, in its own words.
fn refused(error: DbusError) -> A11yError {
    match error {
        DbusError::Remote { .. } => A11yError(format!("the app refused: {error}")),
        other => other.into(),
    }
}

impl A11yBackend for AtSpi {
    fn snapshot(&self, title: &str, depth: u8) -> Result<Vec<RawA11yNode>, A11yError> {
        let bus = self.connect(Instant::now() + SNAPSHOT_TIMEOUT)?;
        let mut walk = Walk { bus, visited: 0 };
        let Some(window) = walk.find_window(title)? else {
            return Ok(Vec::new());
        };
        walk.children(&window, depth).map_err(A11yError::from)
    }

    fn scroll_to(&self, (name, path): &Accessible) -> Result<(), A11yError> {
        let mut bus = self.connect(Instant::now() + CALL_TIMEOUT)?;
        let mut args = Writer::default();
        args.u32(SCROLL_ANYWHERE);
        let reply = bus
            .call(name, path, COMPONENT, "ScrollTo", "u", args.buf)
            .map_err(refused)?;
        if reply.signature != "b" {
            return Err(DbusError::Protocol("ScrollTo answered another type").into());
        }
        if reply.reader().bool()? {
            Ok(())
        } else {
            Err(A11yError("the app didn't scroll it".to_owned()))
        }
    }

    fn extents(&self, object: &Accessible) -> Result<Option<Rect>, A11yError> {
        let mut bus = self.connect(Instant::now() + CALL_TIMEOUT)?;
        extents(&mut bus, object).map_err(refused)
    }
}

/// One snapshot's walk of the bus.
struct Walk {
    bus: Connection,
    visited: usize,
}

impl Walk {
    /// The sole app window titled `title`, or `None` when none or more than
    /// one share that title.
    fn find_window(&mut self, title: &str) -> Result<Option<Accessible>, DbusError> {
        let registry = (REGISTRY.to_owned(), ROOT.to_owned());
        let mut matched = None;
        for app in self.children_of(&registry)? {
            // An app that went, or answers nothing, has no windows.
            let windows = tolerate(self.children_of(&app))?.unwrap_or_default();
            for window in windows {
                if tolerate(self.name(&window))?.as_deref() == Some(title) {
                    if matched.is_some() {
                        return Ok(None);
                    }
                    matched = Some(window);
                }
            }
        }
        Ok(matched)
    }

    /// `object`'s children, `depth` levels down.
    fn children(&mut self, object: &Accessible, depth: u8) -> Result<Vec<RawA11yNode>, DbusError> {
        if depth == 0 {
            return Ok(Vec::new());
        }
        let mut nodes = Vec::new();
        for child in tolerate(self.children_of(object))?.unwrap_or_default() {
            if self.visited >= MAX_VISITED {
                break;
            }
            self.visited += 1;
            let role = tolerate(self.role(&child))?.unwrap_or_default();
            let name = tolerate(self.name(&child))?.unwrap_or_default();
            let bounds = tolerate(extents(&mut self.bus, &child))?.flatten();
            let children = self.children(&child, depth - 1)?;
            nodes.push(RawA11yNode {
                role,
                name,
                bounds,
                object: Some(child),
                children,
            });
        }
        Ok(nodes)
    }

    fn children_of(&mut self, (name, path): &Accessible) -> Result<Vec<Accessible>, DbusError> {
        let reply = self
            .bus
            .call(name, path, ACCESSIBLE, "GetChildren", "", Vec::new())?;
        if reply.signature != "a(so)" {
            return Err(DbusError::Protocol("GetChildren answered another type"));
        }
        let mut body = reply.reader();
        let end = body.array(8)?;
        let mut children = Vec::new();
        while body.position() < end {
            body.pad(8)?;
            let child = (body.string()?, body.string()?);
            // A null or detached child names no object, and a call with
            // no destination makes the bus hang up: skip it.
            let (name, path) = &child;
            if !name.is_empty() && !path.is_empty() && path != NULL_PATH {
                children.push(child);
            }
        }
        Ok(children)
    }

    fn name(&mut self, (name, path): &Accessible) -> Result<String, DbusError> {
        let mut args = Writer::default();
        args.string(ACCESSIBLE);
        args.string("Name");
        let reply = self
            .bus
            .call(name, path, PROPERTIES, "Get", "ss", args.buf)?;
        let mut body = reply.reader();
        if reply.signature != "v" || body.signature()? != "s" {
            return Err(DbusError::Protocol("Name isn't a string"));
        }
        body.string()
    }

    fn role(&mut self, (name, path): &Accessible) -> Result<String, DbusError> {
        let reply = self
            .bus
            .call(name, path, ACCESSIBLE, "GetRoleName", "", Vec::new())?;
        if reply.signature != "s" {
            return Err(DbusError::Protocol("GetRoleName answered another type"));
        }
        reply.reader().string()
    }
}

/// Where `object` is in its window, or `None` when it has no extent.
fn extents(bus: &mut Connection, (name, path): &Accessible) -> Result<Option<Rect>, DbusError> {
    let mut args = Writer::default();
    args.u32(COORD_WINDOW);
    let reply = bus.call(name, path, COMPONENT, "GetExtents", "u", args.buf)?;
    if reply.signature != "(iiii)" {
        return Err(DbusError::Protocol("GetExtents answered another type"));
    }
    let mut body = reply.reader();
    body.pad(8)?;
    Ok(Rect::new(
        body.i32()?,
        body.i32()?,
        body.i32()?,
        body.i32()?,
    ))
}

/// An error answer from one element (it went, or lacks the interface) is
/// `None`; anything else ends the walk.
fn tolerate<T>(result: Result<T, DbusError>) -> Result<Option<T>, DbusError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(DbusError::Remote { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

    use super::super::dbus::{Kind, Message};
    use super::*;

    /// One element of the fake bus: its role, name, extents and children,
    /// and where `ScrollTo(ATSPI_SCROLL_ANYWHERE)` moves it, if it scrolls.
    struct Element {
        role: &'static str,
        name: &'static str,
        extents: Option<(i32, i32, i32, i32)>,
        children: Vec<&'static str>,
        scrolled: Option<(i32, i32, i32, i32)>,
    }

    /// A bus at a fresh socket answering AT-SPI calls about `elements`,
    /// by path, one connection after another; every element belongs to the
    /// app `:1.7`. Returns its socket.
    fn fake_bus(mut elements: HashMap<&'static str, Element>) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "hs-atspi-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("binds");
        thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.expect("accepts"), &mut elements);
            }
        });
        path
    }

    fn serve(mut stream: UnixStream, elements: &mut HashMap<&'static str, Element>) {
        let mut received = Vec::new();
        let mut chunk = [0; 4096];
        // Authentication: the NUL and `AUTH EXTERNAL <hex uid>`, then
        // `BEGIN`.
        while !received.windows(2).any(|pair| pair == b"\r\n") {
            let read = stream.read(&mut chunk).expect("reads");
            received.extend_from_slice(&chunk[..read]);
        }
        assert!(received.starts_with(b"\0AUTH EXTERNAL "));
        received.clear();
        stream
            .write_all(b"OK 0123456789abcdef\r\n")
            .expect("writes");
        let mut serial = 100;
        loop {
            let begin = received.starts_with(b"BEGIN\r\n");
            if begin {
                received.drain(..7);
            }
            if let Some((call, used)) = Message::decode(&received).expect("valid") {
                received.drain(..used);
                // As `dbus-daemon` does, hang up on a call to nobody.
                let hello = call.member.as_deref() == Some("Hello");
                if !hello && call.destination.as_deref().unwrap_or_default().is_empty() {
                    return;
                }
                serial += 1;
                let reply = answer(elements, &call, serial);
                stream.write_all(&reply.encode()).expect("writes");
            } else {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    return;
                }
                received.extend_from_slice(&chunk[..read]);
            }
        }
    }

    fn answer(
        elements: &mut HashMap<&'static str, Element>,
        call: &Message,
        serial: u32,
    ) -> Message {
        let path = call.path.as_deref().unwrap_or_default();
        let member = call.member.as_deref().unwrap_or_default();
        let mut body = Writer::default();
        let signature = match (member, elements.get_mut(path)) {
            ("Hello", _) => {
                body.string(":1.42");
                "s"
            }
            ("GetChildren", Some(element)) => {
                body.array(8, |out| {
                    for child in &element.children {
                        out.pad(8);
                        // AT-SPI2 names a missing child `("", NULL_PATH)`.
                        out.string(if *child == NULL_PATH { "" } else { ":1.7" });
                        out.string(child);
                    }
                });
                "a(so)"
            }
            ("ScrollTo", Some(element)) if element.scrolled.is_some() => {
                let anywhere = call.signature == "u" && call.reader().u32().expect("u") == 6;
                if anywhere {
                    element.extents = element.scrolled;
                }
                body.u32(u32::from(anywhere));
                "b"
            }
            ("GetRoleName", Some(element)) => {
                body.string(element.role);
                "s"
            }
            ("Get", Some(element)) => {
                body.variant_string("s", element.name);
                "v"
            }
            (
                "GetExtents",
                Some(Element {
                    extents: Some((x, y, width, height)),
                    ..
                }),
            ) => {
                for value in [*x, *y, *width, *height] {
                    body.i32(value);
                }
                "(iiii)"
            }
            _ => {
                let mut error = Message::call("", "/", "", "", "s", Vec::new());
                error.kind = Kind::Error;
                error.path = None;
                error.interface = None;
                error.member = None;
                error.destination = None;
                error.serial = serial;
                error.reply_serial = Some(call.serial);
                error.error_name = Some("org.freedesktop.DBus.Error.UnknownMethod".to_owned());
                let mut message = Writer::default();
                message.string("no such method");
                error.body = message.buf;
                return error;
            }
        };
        let mut reply = Message::call("", "/", "", "", signature, body.buf);
        reply.kind = Kind::Return;
        reply.path = None;
        reply.interface = None;
        reply.member = None;
        reply.destination = None;
        reply.serial = serial;
        reply.reply_serial = Some(call.serial);
        reply
    }

    fn element(
        role: &'static str,
        name: &'static str,
        extents: Option<(i32, i32, i32, i32)>,
        children: &[&'static str],
    ) -> Element {
        Element {
            role,
            name,
            extents,
            children: children.to_vec(),
            scrolled: None,
        }
    }

    fn object(path: &str) -> Accessible {
        (":1.7".to_owned(), path.to_owned())
    }

    #[test]
    fn the_window_titled_so_is_read_to_its_depth() {
        let elements = HashMap::from([
            (ROOT, element("desktop frame", "main", None, &["/app"])),
            (
                "/app",
                element("application", "mail", None, &["/other", "/win"]),
            ),
            ("/other", element("frame", "Settings", None, &[])),
            (
                "/win",
                element("frame", "Inbox", Some((0, 0, 640, 480)), &["/panel"]),
            ),
            (
                "/panel",
                element("panel", "", Some((0, 0, 640, 480)), &["/send", "/gone"]),
            ),
            (
                "/send",
                element("push button", "Send", Some((10, 20, 80, 30)), &["/deep"]),
            ),
            (
                "/deep",
                element("label", "Send", Some((12, 22, 40, 10)), &[]),
            ),
            // Answers its role, and nothing else: no name, no extents.
            ("/gone", element("filler", "", None, &[])),
        ]);
        let backend = AtSpi::new(fake_bus(elements));
        let nodes = backend.snapshot("Inbox", 2).expect("reads");
        assert_eq!(
            nodes,
            [RawA11yNode {
                role: "panel".to_owned(),
                name: String::new(),
                bounds: Rect::new(0, 0, 640, 480),
                object: Some(object("/panel")),
                children: vec![
                    RawA11yNode {
                        role: "push button".to_owned(),
                        name: "Send".to_owned(),
                        bounds: Rect::new(10, 20, 80, 30),
                        object: Some(object("/send")),
                        children: Vec::new(),
                    },
                    RawA11yNode {
                        role: "filler".to_owned(),
                        name: String::new(),
                        bounds: None,
                        object: Some(object("/gone")),
                        children: Vec::new(),
                    },
                ],
            }]
        );
    }

    #[test]
    fn null_children_are_skipped_and_the_walk_goes_on() {
        let elements = HashMap::from([
            (
                ROOT,
                element("desktop frame", "main", None, &[NULL_PATH, "/app"]),
            ),
            (
                "/app",
                element("application", "mail", None, &[NULL_PATH, "/win"]),
            ),
            (
                "/win",
                element(
                    "frame",
                    "Inbox",
                    Some((0, 0, 640, 480)),
                    &[NULL_PATH, "/send", NULL_PATH],
                ),
            ),
            (
                "/send",
                element("push button", "Send", Some((10, 20, 80, 30)), &[]),
            ),
        ]);
        let backend = AtSpi::new(fake_bus(elements));
        assert_eq!(
            backend.snapshot("Inbox", 4).expect("reads"),
            [RawA11yNode {
                role: "push button".to_owned(),
                name: "Send".to_owned(),
                bounds: Rect::new(10, 20, 80, 30),
                object: Some(object("/send")),
                children: Vec::new(),
            }]
        );
    }

    #[test]
    fn scroll_to_asks_for_anywhere_and_the_extents_follow() {
        let elements = HashMap::from([
            (
                "/send",
                Element {
                    scrolled: Some((10, 200, 80, 30)),
                    ..element("push button", "Send", Some((10, 900, 80, 30)), &[])
                },
            ),
            (
                "/label",
                element("label", "Fixed", Some((0, 0, 40, 10)), &[]),
            ),
        ]);
        let backend = AtSpi::new(fake_bus(elements));
        let send = object("/send");
        assert_eq!(backend.extents(&send), Ok(Rect::new(10, 900, 80, 30)));
        assert_eq!(backend.scroll_to(&send), Ok(()));
        assert_eq!(backend.extents(&send), Ok(Rect::new(10, 200, 80, 30)));
        // An element that can't scroll answers an error, which is refused.
        let label = object("/label");
        let refused = backend.scroll_to(&label).expect_err("can't scroll");
        assert!(refused.0.contains("UnknownMethod"), "{refused}");
    }

    #[test]
    fn a_window_no_app_exposes_reads_as_nothing() {
        let elements = HashMap::from([
            (ROOT, element("desktop frame", "main", None, &["/app"])),
            ("/app", element("application", "mail", None, &["/win"])),
            ("/win", element("frame", "Inbox", None, &[])),
        ]);
        let backend = AtSpi::new(fake_bus(elements));
        assert_eq!(backend.snapshot("Calendar", 4).expect("reads"), []);
    }

    #[test]
    fn ambiguous_window_titles_fall_back_to_nothing() {
        let elements = HashMap::from([
            (
                ROOT,
                element("desktop frame", "main", None, &["/app1", "/app2"]),
            ),
            ("/app1", element("application", "ed1", None, &["/win1"])),
            ("/app2", element("application", "ed2", None, &["/win2"])),
            (
                "/win1",
                element("frame", "Untitled", Some((0, 0, 400, 300)), &["/btn1"]),
            ),
            (
                "/win2",
                element("frame", "Untitled", Some((0, 0, 400, 300)), &["/btn2"]),
            ),
            (
                "/btn1",
                element("push button", "Save", Some((10, 10, 60, 24)), &[]),
            ),
            (
                "/btn2",
                element("push button", "Delete", Some((10, 10, 60, 24)), &[]),
            ),
        ]);
        let backend = AtSpi::new(fake_bus(elements));
        assert_eq!(backend.snapshot("Untitled", 4).expect("reads"), []);
    }

    #[test]
    fn no_bus_is_an_error_at_once() {
        let backend = AtSpi::new(std::env::temp_dir().join("hs-atspi-no-such-bus"));
        let started = Instant::now();
        assert!(backend.snapshot("Inbox", 4).is_err());
        assert!(started.elapsed() < SNAPSHOT_TIMEOUT);
    }
}
