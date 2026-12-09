//! Accessibility trees of the Seat's windows, and the refs agents click.
//!
//! An [`A11yBackend`] reads what an app exposes inside one window; [`build`]
//! puts it under a node for the window itself and turns it into the tree
//! an `a11y_tree` action answers: at most [`MAX_NODES`] nodes, numbered
//! `e1`, `e2`, ... in document order, and a [`RefMap`] from each number to
//! where a click on it lands. A window whose app exposes nothing is still
//! its own node, so refs work for every window.
//!
//! - [`atspi`]: the backend reading AT-SPI2 over the accessibility bus.
//! - [`dbus`]: the small D-Bus client it speaks through.

pub mod atspi;
pub mod dbus;

use std::fmt;

use hotseat_proto::{A11yBounds, A11yNode, A11yTree, Point};
use thiserror::Error;

use crate::damage::Rect;

/// The most nodes one tree holds.
pub const MAX_NODES: usize = 1024;
/// The longest role or name a node keeps, in characters.
pub const MAX_LABEL_CHARS: usize = 512;
/// The role of a window's own node.
pub const WINDOW_ROLE: &str = "window";

/// One element as a backend reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawA11yNode {
    /// Its role, such as `push button`.
    pub role: String,
    /// Its name.
    pub name: String,
    /// Where it is in its window's client area, when it has an extent.
    pub bounds: Option<Rect>,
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
    let mut refs = RefMap {
        window_id: window.id.clone(),
        frame: Some(window.frame),
        client: Some(window.client),
        points: Vec::new(),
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
        bounds: node.bounds.and_then(|bounds| {
            Rect::new(
                bounds.x().saturating_add(dx),
                bounds.y().saturating_add(dy),
                bounds.width(),
                bounds.height(),
            )
        }),
        children: node
            .children
            .into_iter()
            .map(|child| shift(child, dx, dy))
            .collect(),
        ..node
    }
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
        if refs.points.len() >= MAX_NODES {
            break;
        }
        let bounds = node.bounds.and_then(|bounds| on_screen(bounds, screen));
        refs.points.push(bounds.map(center));
        let element_ref = format!("e{}", refs.points.len());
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

/// Where a click on `bounds` lands: its middle.
const fn center(bounds: A11yBounds) -> Point {
    Point {
        x: bounds.x + bounds.width / 2,
        y: bounds.y + bounds.height / 2,
    }
}

/// Why a ref can't be clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RefError {
    /// The last tree has no such ref.
    #[error("the last accessibility tree has no such element")]
    NotFound,
    /// The element isn't on the screen.
    #[error("the element isn't on the screen")]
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
    /// Each ref's click point, `e1` first.
    points: Vec<Option<Point>>,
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
    /// [`RefError::Offscreen`] for an element with no extent on the screen.
    pub fn resolve(&self, element_ref: &str) -> Result<(&str, Point), RefError> {
        let index = element_ref
            .strip_prefix('e')
            .filter(|digits| {
                !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
            .and_then(|digits| digits.parse::<usize>().ok())
            .and_then(|number| number.checked_sub(1))
            .ok_or(RefError::NotFound)?;
        match self.points.get(index) {
            None => Err(RefError::NotFound),
            Some(None) => Err(RefError::Offscreen),
            Some(Some(point)) => Ok((&self.window_id, *point)),
        }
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
            children,
        }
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
        assert_eq!(refs.resolve("e3"), Ok(("7", Point { x: 150, y: 100 })));
        assert_eq!(refs.resolve("e1"), Ok(("7", Point { x: 420, y: 305 })));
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
        assert_eq!(refs.resolve("e1"), Ok(("7", Point { x: 150, y: 100 })));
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
    fn bounds_are_clipped_to_the_screen_and_offscreen_ones_dropped() {
        let children = vec![
            raw("panel", "half off", rect(1100, -100, 400, 200), Vec::new()),
            raw("panel", "off", rect(2000, 0, 50, 50), Vec::new()),
            raw("panel", "none", None, Vec::new()),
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
        assert_eq!(refs.resolve("e2"), Ok(("7", Point { x: 1240, y: 90 })));
        assert_eq!(tree.nodes[0].children[1].bounds, None);
        assert_eq!(refs.resolve("e3"), Err(RefError::Offscreen));
        assert_eq!(refs.resolve("e4"), Err(RefError::Offscreen));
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
