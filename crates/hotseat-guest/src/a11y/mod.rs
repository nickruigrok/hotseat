//! Accessibility trees of the Seat's windows, and the refs agents click.
//!
//! An [`A11yBackend`] reads what an app exposes inside one window; [`build`]
//! puts it under a node for the window itself and turns it into the tree
//! an `a11y_tree` action answers: at most [`MAX_NODES`] nodes, numbered
//! `e1`, `e2`, ... in document order, and a [`RefMap`] from each number to
//! where a click on it lands. A window whose app exposes nothing is still
//! its own node, so refs work for every window.
//!
//! A ref clicks only inside its window's visible client area. An element
//! outside it is scrolled into view first ([`scroll_into_view`]), off the
//! compositor's thread, or refused.
//!
//! - [`atspi`]: the backend reading AT-SPI2 over the accessibility bus.
//! - [`dbus`]: the small D-Bus client it speaks through.

pub mod atspi;
pub mod dbus;

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use hotseat_proto::{A11yBounds, A11yNode, A11yTree, Point};
use thiserror::Error;

use crate::damage::Rect;

/// The most nodes one tree holds.
pub const MAX_NODES: usize = 1024;
/// The longest role or name a node keeps, in characters.
pub const MAX_LABEL_CHARS: usize = 512;
/// The role of a window's own node.
pub const WINDOW_ROLE: &str = "window";
/// How long an element scrolled into view has to settle in its window.
pub const SCROLL_SETTLE: Duration = Duration::from_millis(250);
/// How often a scrolled element's extents are read while it settles.
const SCROLL_POLL: Duration = Duration::from_millis(25);

/// An element's address on the accessibility bus: its app's bus name and
/// its object path.
pub type Accessible = (String, String);

/// One element as a backend reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawA11yNode {
    /// Its role, such as `push button`.
    pub role: String,
    /// Its name.
    pub name: String,
    /// Where it is in its window's client area, when it has an extent.
    pub bounds: Option<Rect>,
    /// Where it is on the bus, to scroll it into view.
    pub object: Option<Accessible>,
    /// Its children.
    pub children: Vec<Self>,
}

/// Why a backend couldn't read a tree.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct A11yError(pub String);

/// What apps expose of their windows.
pub trait A11yBackend: fmt::Debug + Send + Sync {
    /// The elements inside the window titled `title`, `depth` levels down,
    /// placed in the window's client area; none when no app exposes it.
    ///
    /// # Errors
    ///
    /// When the backend can't be reached.
    fn snapshot(&self, title: &str, depth: u8) -> Result<Vec<RawA11yNode>, A11yError>;

    /// Asks `object`'s app to scroll it into view.
    ///
    /// # Errors
    ///
    /// When the app can't, or the backend can't be reached.
    fn scroll_to(&self, _object: &Accessible) -> Result<(), A11yError> {
        Err(A11yError(
            "the Seat can't scroll elements into view".to_owned(),
        ))
    }

    /// Where `object` is in its window's client area now, if it has an
    /// extent.
    ///
    /// # Errors
    ///
    /// When the app can't say, or the backend can't be reached.
    fn extents(&self, _object: &Accessible) -> Result<Option<Rect>, A11yError> {
        Err(A11yError(
            "the Seat can't read elements' extents".to_owned(),
        ))
    }
}

/// A backend that knows only the windows themselves.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsOnly;

impl A11yBackend for WindowsOnly {
    fn snapshot(&self, _title: &str, _depth: u8) -> Result<Vec<RawA11yNode>, A11yError> {
        Ok(Vec::new())
    }
}

/// A window to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A11yWindow {
    /// Its id, as `Windows` lists it.
    pub id: String,
    /// Its title, which its app names it by.
    pub title: String,
    /// Its frame on the screen.
    pub frame: Rect,
    /// Where its app draws, on the screen.
    pub client: Rect,
    /// Whether no other open window on the desktop shares `title`.
    pub unique_title: bool,
}

/// What an `a11y_tree` action asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A11yRequest {
    /// The window.
    pub window: A11yWindow,
    /// The screen's width and height.
    pub screen: (u16, u16),
    /// How many levels, the window's own node the first.
    pub depth: u8,
    /// Only nodes of these roles, if given.
    pub roles: Option<Vec<String>>,
}

/// Reads `request`'s window through `backend` and builds its tree. A
/// backend that fails leaves the window's node alone.
#[must_use]
pub fn snapshot(backend: &dyn A11yBackend, request: &A11yRequest) -> (A11yTree, RefMap) {
    let children =
        if request.depth > 1 && request.window.unique_title && !request.window.title.is_empty() {
            backend
                .snapshot(&request.window.title, request.depth - 1)
                .unwrap_or_else(|error| {
                    tracing::debug!(%error, "no accessibility tree; the window stands alone");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
    build(request, children)
}

/// The tree of `request`'s window with `children` inside it, and its refs:
/// limited to the request's depth, filtered by its roles, numbered in
/// document order up to [`MAX_NODES`], with bounds clipped to the screen.
#[must_use]
pub fn build(request: &A11yRequest, children: Vec<RawA11yNode>) -> (A11yTree, RefMap) {
    let window = &request.window;
    let (dx, dy) = (window.client.x(), window.client.y());
    let mut root = RawA11yNode {
        role: WINDOW_ROLE.to_owned(),
        name: window.title.clone(),
        bounds: Some(window.frame),
        object: None,
        children: children
            .into_iter()
            .map(|child| shift(child, dx, dy))
            .collect(),
    };
    truncate(&mut root, request.depth);
    let roots = match &request.roles {
        Some(roles) => filter(root, roles),
        None => vec![root],
    };
    let screen = Rect::new(
        0,
        0,
        i32::from(request.screen.0),
        i32::from(request.screen.1),
    );
    let mut refs = RefMap {
        window_id: window.id.clone(),
        frame: Some(window.frame),
        client: Some(window.client),
        view: screen.and_then(|screen| Some((screen, window.client.intersect(screen)?))),
        targets: Vec::new(),
    };
    let nodes = number(roots, request.screen, &mut refs);
    let tree = A11yTree {
        window_id: window.id.clone(),
        nodes,
    };
    (tree, refs)
}

/// Moves `node` and what it holds from its window's client area onto the
/// screen.
fn shift(node: RawA11yNode, dx: i32, dy: i32) -> RawA11yNode {
    RawA11yNode {
        bounds: node.bounds.and_then(|bounds| shift_rect(bounds, dx, dy)),
        children: node
            .children
            .into_iter()
            .map(|child| shift(child, dx, dy))
            .collect(),
        ..node
    }
}

/// `rect` moved by `dx` and `dy`.
fn shift_rect(rect: Rect, dx: i32, dy: i32) -> Option<Rect> {
    Rect::new(
        rect.x().saturating_add(dx),
        rect.y().saturating_add(dy),
        rect.width(),
        rect.height(),
    )
}

/// Drops what lies deeper than `depth` levels, `node` the first.
fn truncate(node: &mut RawA11yNode, depth: u8) {
    if depth <= 1 {
        node.children.clear();
    } else {
        for child in &mut node.children {
            truncate(child, depth - 1);
        }
    }
}

/// `node` if its role is one of `roles`, ignoring case, holding its
/// matching descendants; otherwise those descendants in its place.
fn filter(node: RawA11yNode, roles: &[String]) -> Vec<RawA11yNode> {
    let children: Vec<RawA11yNode> = node
        .children
        .into_iter()
        .flat_map(|child| filter(child, roles))
        .collect();
    if roles
        .iter()
        .any(|role| role.eq_ignore_ascii_case(&node.role))
    {
        vec![RawA11yNode { children, ..node }]
    } else {
        children
    }
}

/// Numbers `nodes` in document order into `refs`, until it holds
/// [`MAX_NODES`].
fn number(nodes: Vec<RawA11yNode>, screen: (u16, u16), refs: &mut RefMap) -> Vec<A11yNode> {
    let mut numbered = Vec::new();
    for node in nodes {
        if refs.targets.len() >= MAX_NODES {
            break;
        }
        let aimed = node
            .bounds
            .zip(refs.view)
            .and_then(|(bounds, view)| aim(bounds, view));
        refs.targets
            .push(match (aimed, node.bounds.and(node.object)) {
                (Some(point), _) => Target::At(point),
                (None, Some(object)) => Target::Hidden(object),
                (None, None) => Target::Offscreen,
            });
        let bounds = node.bounds.and_then(|bounds| on_screen(bounds, screen));
        let element_ref = format!("e{}", refs.targets.len());
        let children = number(node.children, screen, refs);
        numbered.push(A11yNode {
            element_ref,
            role: label(node.role),
            name: label(node.name),
            bounds,
            children,
        });
    }
    numbered
}

/// `text`, cut to [`MAX_LABEL_CHARS`].
fn label(mut text: String) -> String {
    if let Some((cut, _)) = text.char_indices().nth(MAX_LABEL_CHARS) {
        text.truncate(cut);
    }
    text
}

/// The part of `rect` on a screen of `width` by `height`, if any.
fn on_screen(rect: Rect, (width, height): (u16, u16)) -> Option<A11yBounds> {
    let left = rect.x().max(0);
    let top = rect.y().max(0);
    let right = rect.right().min(i32::from(width));
    let bottom = rect.bottom().min(i32::from(height));
    let side = |value: i32| u16::try_from(value).ok();
    Some(A11yBounds {
        x: side(left)?,
        y: side(top)?,
        width: side(right - left).filter(|width| *width > 0)?,
        height: side(bottom - top).filter(|height| *height > 0)?,
    })
}

/// Where a click on `bounds`, on the screen, lands: the middle of its part
/// on the screen, or of its part in `visible` when that middle isn't;
/// `None` when no part of it is in `visible`. `visible` is its window's
/// client area on the screen.
fn aim(bounds: Rect, (screen, visible): (Rect, Rect)) -> Option<Point> {
    let middle = |rect: Rect| (rect.x() + rect.width() / 2, rect.y() + rect.height() / 2);
    let shown = bounds.intersect(screen)?;
    let (x, y) = Some(middle(shown))
        .filter(|&(x, y)| visible.contains(x, y))
        .or_else(|| shown.intersect(visible).map(middle))?;
    Some(Point {
        x: u16::try_from(x).ok()?,
        y: u16::try_from(y).ok()?,
    })
}

/// An element outside its window's visible client area, to scroll into
/// view before a click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hidden {
    /// The element.
    object: Accessible,
    /// Where its window's client area starts on the screen.
    origin: (i32, i32),
    /// The screen, and the part of the window's client area on it.
    view: (Rect, Rect),
}

/// Scrolls `hidden` into view through `backend`, waits up to
/// [`SCROLL_SETTLE`] for it to come to rest in its window, and answers
/// where a click on it now lands. Blocks: run it off the compositor's
/// thread, which must go on drawing the app as it scrolls.
///
/// # Errors
///
/// When the app can't scroll it, or it is still outside its window's
/// visible client area.
pub fn scroll_into_view(backend: &dyn A11yBackend, hidden: &Hidden) -> Result<Point, A11yError> {
    backend.scroll_to(&hidden.object)?;
    let (dx, dy) = hidden.origin;
    let deadline = Instant::now() + SCROLL_SETTLE;
    let mut last = None;
    loop {
        let bounds = backend
            .extents(&hidden.object)?
            .and_then(|bounds| shift_rect(bounds, dx, dy));
        let aimed = bounds.and_then(|bounds| aim(bounds, hidden.view));
        // At rest once two reads agree, so a click never chases a scroll.
        if let Some(point) = aimed
            && bounds == last
        {
            return Ok(point);
        }
        if Instant::now() >= deadline {
            return Err(A11yError(if aimed.is_some() {
                "it didn't come to rest after scrolling".to_owned()
            } else {
                "it is still outside its window after scrolling".to_owned()
            }));
        }
        last = bounds;
        thread::sleep(SCROLL_POLL);
    }
}

/// Why a ref can't be clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RefError {
    /// The last tree has no such ref.
    #[error("the last accessibility tree has no such element")]
    NotFound,
    /// The element isn't in its window's visible client area, and can't be
    /// scrolled there.
    #[error("the element isn't in its window's visible area")]
    Offscreen,
}

/// Where a ref's click lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Aim {
    /// Here, inside its window's visible client area.
    At(Point),
    /// Nowhere yet: scroll the element into view first.
    Hidden(Hidden),
}

/// Where the last tree said a ref's click lands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// Here, inside the window's visible client area.
    At(Point),
    /// Outside it, at this object, which may scroll into view.
    Hidden(Accessible),
    /// Outside it for good, or nowhere.
    Offscreen,
}

/// Where the last tree's refs land: replaced whole by each tree, so a ref
/// only ever means what the last tree said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefMap {
    window_id: String,
    /// The window's frame and client area when the tree was read, so
    /// moving or resizing the window invalidates its cached points.
    frame: Option<Rect>,
    client: Option<Rect>,
    /// The screen and the window's visible client area, if any is visible.
    view: Option<(Rect, Rect)>,
    /// Where each ref's click lands, `e1` first.
    targets: Vec<Target>,
}

impl RefMap {
    /// The window's frame and client area when this snapshot was taken.
    #[must_use]
    pub fn window_rects(&self) -> Option<(Rect, Rect)> {
        Some((self.frame?, self.client?))
    }

    /// The window `element_ref` is in, and where a click on it lands.
    ///
    /// # Errors
    ///
    /// [`RefError::NotFound`] for a ref the last tree didn't give, and
    /// [`RefError::Offscreen`] for an element outside its window's visible
    /// client area that can't be scrolled into view.
    pub fn resolve(&self, element_ref: &str) -> Result<(&str, Aim), RefError> {
        let index = element_ref
            .strip_prefix('e')
            .filter(|digits| {
                !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|digits| digits.parse::<usize>().ok())
            .and_then(|number| number.checked_sub(1))
            .ok_or(RefError::NotFound)?;
        let aim = match self.targets.get(index).ok_or(RefError::NotFound)? {
            Target::At(point) => Aim::At(*point),
            Target::Hidden(object) => {
                let (client, view) = self.client.zip(self.view).ok_or(RefError::Offscreen)?;
                Aim::Hidden(Hidden {
                    object: object.clone(),
                    origin: (client.x(), client.y()),
                    view,
                })
            }
            Target::Offscreen => return Err(RefError::Offscreen),
        };
        Ok((&self.window_id, aim))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Option<Rect> {
        Rect::new(x, y, width, height)
    }

    fn raw(
        role: &str,
        name: &str,
        bounds: Option<Rect>,
        children: Vec<RawA11yNode>,
    ) -> RawA11yNode {
        RawA11yNode {
            role: role.to_owned(),
            name: name.to_owned(),
            bounds,
            object: None,
            children,
        }
    }

    /// An element the bus knows at `path`, at `bounds` in its window.
    fn scrollable(path: &str, bounds: Option<Rect>) -> RawA11yNode {
        RawA11yNode {
            object: Some(object(path)),
            ..raw("push button", path, bounds, Vec::new())
        }
    }

    fn object(path: &str) -> Accessible {
        (":1.7".to_owned(), path.to_owned())
    }

    fn at(x: u16, y: u16) -> Aim {
        Aim::At(Point { x, y })
    }

    /// The window `7`, its frame at (100, 50) and its app drawing 30
    /// pixels below its top, on a 1280 × 800 screen.
    fn request(depth: u8, roles: Option<&[&str]>) -> A11yRequest {
        A11yRequest {
            window: A11yWindow {
                id: "7".to_owned(),
                title: "Inbox".to_owned(),
                frame: Rect::new_clamped(100, 50, 640, 510),
                client: Rect::new_clamped(100, 80, 640, 480),
                unique_title: true,
            },
            screen: (1280, 800),
            depth,
            roles: roles.map(|roles| roles.iter().map(|&role| role.to_owned()).collect()),
        }
    }

    /// A toolbar holding a button with a label, and a list.
    fn app() -> Vec<RawA11yNode> {
        vec![
            raw(
                "tool bar",
                "",
                rect(0, 0, 640, 40),
                vec![raw(
                    "push button",
                    "Send",
                    rect(10, 5, 80, 30),
                    vec![raw("label", "Send", rect(12, 8, 40, 20), Vec::new())],
                )],
            ),
            raw("list", "Messages", rect(0, 40, 640, 440), Vec::new()),
        ]
    }

    /// Every node's ref, role and name, in document order.
    fn flatten(nodes: &[A11yNode]) -> Vec<(String, String, String)> {
        let mut flat = Vec::new();
        for node in nodes {
            flat.push((
                node.element_ref.clone(),
                node.role.clone(),
                node.name.clone(),
            ));
            flat.extend(flatten(&node.children));
        }
        flat
    }

    fn row(element_ref: &str, role: &str, name: &str) -> (String, String, String) {
        (element_ref.to_owned(), role.to_owned(), name.to_owned())
    }

    #[test]
    fn the_window_holds_its_apps_tree_numbered_in_document_order() {
        let (tree, refs) = build(&request(12, None), app());
        assert_eq!(tree.window_id, "7");
        assert_eq!(
            flatten(&tree.nodes),
            [
                row("e1", "window", "Inbox"),
                row("e2", "tool bar", ""),
                row("e3", "push button", "Send"),
                row("e4", "label", "Send"),
                row("e5", "list", "Messages"),
            ]
        );
        // The button sits in the client area, moved onto the screen.
        let button = &tree.nodes[0].children[0].children[0];
        assert_eq!(
            button.bounds,
            Some(A11yBounds {
                x: 110,
                y: 85,
                width: 80,
                height: 30
            })
        );
        assert_eq!(refs.resolve("e3"), Ok(("7", at(150, 100))));
        assert_eq!(refs.resolve("e1"), Ok(("7", at(420, 305))));
    }

    #[test]
    fn depth_counts_the_window_as_the_first_level() {
        let (tree, _) = build(&request(1, None), app());
        assert_eq!(flatten(&tree.nodes), [row("e1", "window", "Inbox")]);
        let (tree, _) = build(&request(2, None), app());
        assert_eq!(
            flatten(&tree.nodes),
            [
                row("e1", "window", "Inbox"),
                row("e2", "tool bar", ""),
                row("e3", "list", "Messages"),
            ]
        );
    }

    #[test]
    fn roles_match_without_case_and_keep_matching_descendants() {
        let (tree, refs) = build(&request(12, Some(&["Push Button", "LIST", "label"])), app());
        // The window and the toolbar give way to what they hold.
        assert_eq!(
            flatten(&tree.nodes),
            [
                row("e1", "push button", "Send"),
                row("e2", "label", "Send"),
                row("e3", "list", "Messages"),
            ]
        );
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(tree.nodes[0].children.len(), 1);
        assert_eq!(refs.resolve("e1"), Ok(("7", at(150, 100))));
        assert_eq!(refs.resolve("e4"), Err(RefError::NotFound));
    }

    #[test]
    fn a_huge_tree_stops_at_the_node_cap() {
        let many = (0..MAX_NODES * 2)
            .map(|index| raw("item", &index.to_string(), rect(0, 0, 10, 10), Vec::new()))
            .collect();
        let (tree, refs) = build(&request(12, None), vec![raw("list", "", None, many)]);
        assert_eq!(flatten(&tree.nodes).len(), MAX_NODES);
        let last = format!("e{MAX_NODES}");
        assert!(refs.resolve(&last).is_ok());
        assert_eq!(
            refs.resolve(&format!("e{}", MAX_NODES + 1)),
            Err(RefError::NotFound)
        );
    }

    #[test]
    fn bounds_are_clipped_to_the_screen_and_clicks_to_the_window() {
        let children = vec![
            raw("panel", "half off", rect(1100, -100, 400, 200), Vec::new()),
            raw("panel", "off", rect(2000, 0, 50, 50), Vec::new()),
            raw("panel", "none", None, Vec::new()),
            raw("panel", "edge", rect(600, 400, 100, 200), Vec::new()),
        ];
        let (tree, refs) = build(&request(12, None), children);
        let half = &tree.nodes[0].children[0];
        // From (1200, -20) to (1600, 180): what is on a 1280 × 800 screen.
        assert_eq!(
            half.bounds,
            Some(A11yBounds {
                x: 1200,
                y: 0,
                width: 80,
                height: 180
            })
        );
        // On the screen, but outside the window: no click lands there.
        assert_eq!(refs.resolve("e2"), Err(RefError::Offscreen));
        assert_eq!(tree.nodes[0].children[1].bounds, None);
        assert_eq!(refs.resolve("e3"), Err(RefError::Offscreen));
        assert_eq!(refs.resolve("e4"), Err(RefError::Offscreen));
        // From (700, 480) to (800, 680), its middle past the client area's
        // right and bottom: the click lands in the middle of what shows.
        assert_eq!(refs.resolve("e5"), Ok(("7", at(720, 520))));
    }

    /// A backend whose element reads at each of `extents` in turn after
    /// a scroll, the last for good, recording what it scrolled.
    #[derive(Debug, Default)]
    struct Scrolling {
        refuses: bool,
        extents: std::sync::Mutex<Vec<Option<Rect>>>,
        scrolled: std::sync::Mutex<Vec<Accessible>>,
    }

    impl Scrolling {
        fn to(extents: &[Option<Rect>]) -> Self {
            Self {
                extents: std::sync::Mutex::new(extents.to_vec()),
                ..Self::default()
            }
        }
    }

    impl A11yBackend for Scrolling {
        fn snapshot(&self, _: &str, _: u8) -> Result<Vec<RawA11yNode>, A11yError> {
            Ok(Vec::new())
        }

        fn scroll_to(&self, object: &Accessible) -> Result<(), A11yError> {
            self.scrolled.lock().unwrap().push(object.clone());
            if self.refuses {
                return Err(A11yError("UnknownMethod".to_owned()));
            }
            Ok(())
        }

        fn extents(&self, _: &Accessible) -> Result<Option<Rect>, A11yError> {
            let mut extents = self.extents.lock().unwrap();
            let next = extents.first().copied().flatten();
            if extents.len() > 1 {
                extents.remove(0);
            }
            Ok(next)
        }
    }

    /// The ref `e2`, an element 900 pixels down a 480-pixel client area.
    fn below_the_fold() -> Hidden {
        let (_, refs) = build(
            &request(12, None),
            vec![scrollable("/send", rect(10, 900, 80, 30))],
        );
        match refs.resolve("e2") {
            Ok(("7", Aim::Hidden(hidden))) => hidden,
            other => panic!("not hidden: {other:?}"),
        }
    }

    #[test]
    fn an_element_inside_the_window_clicks_without_scrolling() {
        let (_, refs) = build(
            &request(12, None),
            vec![scrollable("/send", rect(10, 5, 80, 30))],
        );
        assert_eq!(refs.resolve("e2"), Ok(("7", at(150, 100))));
    }

    #[test]
    fn an_element_below_the_fold_is_scrolled_into_view_and_clicked_where_it_rests() {
        let hidden = below_the_fold();
        // It moves as the page scrolls, then rests 200 pixels down.
        let backend = Scrolling::to(&[
            rect(10, 600, 80, 30),
            rect(10, 300, 80, 30),
            rect(10, 200, 80, 30),
        ]);
        let point = scroll_into_view(&backend, &hidden).expect("in view");
        assert_eq!(point, Point { x: 150, y: 295 });
        assert_eq!(*backend.scrolled.lock().unwrap(), [object("/send")]);
    }

    #[test]
    fn an_element_that_stays_outside_the_window_is_refused() {
        let hidden = below_the_fold();
        let backend = Scrolling::to(&[rect(10, 900, 80, 30)]);
        let started = Instant::now();
        let refused = scroll_into_view(&backend, &hidden).expect_err("still hidden");
        assert!(refused.0.contains("still outside"), "{refused}");
        assert!(started.elapsed() >= SCROLL_SETTLE);
        assert!(started.elapsed() < SCROLL_SETTLE * 4);

        // An app that can't scroll is refused at once, never clicked.
        let refusing = Scrolling {
            refuses: true,
            ..Scrolling::to(&[rect(10, 5, 80, 30)])
        };
        assert!(scroll_into_view(&refusing, &hidden).is_err());
        assert!(scroll_into_view(&WindowsOnly, &hidden).is_err());
    }

    #[test]
    fn an_element_that_keeps_moving_is_refused() {
        #[derive(Debug)]
        struct Moving(std::sync::atomic::AtomicI32);
        impl A11yBackend for Moving {
            fn snapshot(&self, _: &str, _: u8) -> Result<Vec<RawA11yNode>, A11yError> {
                Ok(Vec::new())
            }
            fn scroll_to(&self, _: &Accessible) -> Result<(), A11yError> {
                Ok(())
            }
            fn extents(&self, _: &Accessible) -> Result<Option<Rect>, A11yError> {
                let y = 10 + self.0.fetch_add(4, std::sync::atomic::Ordering::Relaxed);
                Ok(rect(10, y, 80, 30))
            }
        }
        let (_, refs) = build(
            &request(12, None),
            vec![scrollable("/send", rect(10, 800, 80, 30))],
        );
        let Aim::Hidden(hidden) = refs.resolve("e2").expect("hidden").1 else {
            panic!("expected hidden");
        };
        let moving = Moving(std::sync::atomic::AtomicI32::new(0));
        let unsettled = scroll_into_view(&moving, &hidden).expect_err("still moving");
        assert!(unsettled.0.contains("come to rest"), "{unsettled}");
    }

    #[test]
    fn a_window_off_the_screen_scrolls_nothing() {
        let mut off = request(12, None);
        off.window.client = Rect::new_clamped(2000, 80, 640, 480);
        let (_, refs) = build(&off, vec![scrollable("/send", rect(10, 5, 80, 30))]);
        assert_eq!(refs.resolve("e2"), Err(RefError::Offscreen));
    }

    #[test]
    fn only_refs_of_the_last_tree_resolve() {
        let (_, refs) = build(&request(12, None), app());
        for bad in [
            "",
            "e",
            "e0",
            "e01",
            "e+1",
            "x1",
            "e6",
            "e99999999999999999999999",
        ] {
            assert_eq!(refs.resolve(bad), Err(RefError::NotFound), "{bad:?}");
        }
        // A later tree of the bare window replaces every ref.
        let (_, refs) = build(&request(12, None), Vec::new());
        assert!(refs.resolve("e1").is_ok());
        assert_eq!(refs.resolve("e3"), Err(RefError::NotFound));
    }

    #[test]
    fn long_labels_are_cut_and_a_failing_backend_leaves_the_window() {
        #[derive(Debug)]
        struct Failing;
        impl A11yBackend for Failing {
            fn snapshot(&self, _: &str, _: u8) -> Result<Vec<RawA11yNode>, A11yError> {
                Err(A11yError("no bus".to_owned()))
            }
        }
        let (tree, _) = snapshot(&Failing, &request(12, None));
        assert_eq!(flatten(&tree.nodes), [row("e1", "window", "Inbox")]);

        let long = "é".repeat(MAX_LABEL_CHARS + 10);
        let (tree, _) = build(
            &request(12, None),
            vec![raw("label", &long, None, Vec::new())],
        );
        assert_eq!(
            tree.nodes[0].children[0].name.chars().count(),
            MAX_LABEL_CHARS
        );
    }

    #[test]
    fn ambiguous_or_empty_window_title_skips_the_backend() {
        #[derive(Debug)]
        struct ShouldNotRun;
        impl A11yBackend for ShouldNotRun {
            fn snapshot(&self, _: &str, _: u8) -> Result<Vec<RawA11yNode>, A11yError> {
                panic!("ambiguous title must not query AT-SPI2 by title");
            }
        }
        let mut ambiguous = request(12, None);
        ambiguous.window.unique_title = false;
        let (tree, _) = snapshot(&ShouldNotRun, &ambiguous);
        assert_eq!(flatten(&tree.nodes), [row("e1", "window", "Inbox")]);

        let mut untitled = request(12, None);
        untitled.window.title.clear();
        let (tree, _) = snapshot(&ShouldNotRun, &untitled);
        assert_eq!(flatten(&tree.nodes), [row("e1", "window", "")]);
    }
}
