//! A built-in app's window: the base, left transparent so the window's
//! glass shows through it as it does through the titlebar above, with an
//! optional sidebar on it, and a content sheet whose column of cards
//! scrolls. An app begins a frame with [`begin`], draws its page into
//! [`Pane::column`] with [`Ui`], and finishes it with [`Pane::end`] (or
//! [`Pane::end_in`] when only part of the sheet scrolls).

use tiny_skia::{Color, Pixmap, Transform};

use super::draw;
use super::tokens::{PAGE_PADDING, SHEET_RADIUS, SIDEBAR_WIDTH};
use super::widgets::{MAX_CONTENT, Ui};
use crate::damage::Rect;
use crate::shell::{Palette, to_f32};

/// Where a window's parts are, for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pane {
    /// The sidebar on the base surface, when there is one.
    pub sidebar: Option<Rect>,
    /// The content sheet: what scrolls, and what its controls are clipped
    /// to.
    pub sheet: Rect,
    /// The page's column on the sheet, unscrolled: its cards' left edge,
    /// width and first line.
    pub column: Rect,
}

/// Paints a window of `size` screen pixels on a pixmap at `scale`,
/// cleared to transparent, with its opaque content sheet, beside a sidebar of [`SIDEBAR_WIDTH`] (at most half the
/// window) when `sidebar` is set; returns where its parts are. The base
/// and sidebar stay transparent: the shell draws its glass under them, so
/// they are one piece with the titlebar. Drawn on its own, an app lays it
/// over [`Palette::surface`].
pub fn begin(
    pixmap: &mut Pixmap,
    palette: &Palette,
    (size, scale): ((i32, i32), i32),
    sidebar: bool,
) -> Pane {
    let height = size.1;
    pixmap.fill(Color::TRANSPARENT);
    let sheet = sheet(size, sidebar);
    let sidebar_width = sheet.x();
    let scale = to_f32(scale.max(1));
    let transform = Transform::from_scale(scale, scale);
    draw::fill_rounded(
        pixmap,
        sheet,
        sheet_radii(sidebar),
        palette.sheet,
        transform,
    );
    let content = (sheet.width() - 2 * PAGE_PADDING).clamp(1, MAX_CONTENT);
    Pane {
        sidebar: sidebar.then(|| Rect::new_clamped(0, 0, sidebar_width, height)),
        sheet,
        column: Rect::new_clamped(
            sheet.x() + PAGE_PADDING,
            PAGE_PADDING,
            content,
            height - PAGE_PADDING,
        ),
    }
}

/// Where the content sheet of a window of `size` lies: beside a sidebar of
/// [`SIDEBAR_WIDTH`], at most half the window, when `sidebar` is set.
#[must_use]
pub fn sheet((width, height): (i32, i32), sidebar: bool) -> Rect {
    let sidebar_width = if sidebar {
        SIDEBAR_WIDTH.min(width / 2)
    } else {
        0
    };
    Rect::new_clamped(sidebar_width, 0, width - sidebar_width, height)
}

impl Pane {
    /// Finishes the frame over the page drawn with `ui`, `content` pixels
    /// tall and scrolled down by `scroll`: its scrollbar, and the sheet's
    /// hairline edge over cards scrolled under its top.
    pub fn end<A: Copy + PartialEq>(&self, ui: &mut Ui<'_, A>, scroll: i32, content: i32) {
        self.end_in(ui, self.sheet, scroll, content);
    }

    /// [`Pane::end`], over a page whose scrolling part is only `area` of
    /// the sheet, such as a list under fixed bars.
    pub fn end_in<A: Copy + PartialEq>(
        &self,
        ui: &mut Ui<'_, A>,
        area: Rect,
        scroll: i32,
        content: i32,
    ) {
        ui.scrollbar(area, scroll, content);
        // Only the top edge, and the left one beside a sidebar: the rest
        // lies just outside the window.
        let left = self.sheet.x() - i32::from(self.sidebar.is_none());
        let edge = Rect::new_clamped(
            left,
            self.sheet.y(),
            self.sheet.right() + 1 - left,
            self.sheet.height() + 1,
        );
        let border = ui.palette.border;
        let radii = sheet_radii(self.sidebar.is_some());
        let transform = ui.transform();
        draw::stroke_rounded(ui.pixmap(), edge, radii, 1.0, border, transform);
    }
}

/// The sheet's corners: its top-left one round beside a sidebar.
fn sheet_radii(sidebar: bool) -> [f32; 4] {
    let corner = if sidebar { to_f32(SHEET_RADIUS) } else { 0.0 };
    [corner, 0.0, 0.0, 0.0]
}
