//! The built-in Image Viewer (`hotseat-guest image <path>`): a picture
//! fitted, zoomed and panned ([`ImageView`]), and the other pictures of
//! its folder a key or a click away, in the order Files lists them. It
//! runs as the apps' user, so it can reach only what that user can.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use tiny_skia::Pixmap;

use crate::damage::Rect;
use crate::files_app::{label, natural};
use crate::mime::IMAGE_VIEWER;
use crate::ui::draw::{CAPTION, LabelCache, STRONG};
use crate::ui::icons::{Direction, Glyph};
use crate::ui::image_view::{ImageView, Zoom, is_image};
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::tokens::{TOOL_BUTTON, TOOLBAR_HEIGHT, TOOLBAR_INSET};
use crate::ui::widgets::Ui;
use crate::ui::window::{AppView, PointerEvent, Request};
use crate::wayland::keys::{CONTROL, KEY_ESC, KEY_LEFT, KEY_RIGHT, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (900, 620);
/// The most entries of a folder looked at for its pictures.
const MAX_SCANNED: usize = 4096;
/// The room around the picture.
const MARGIN: i32 = 12;
/// The gap between the toolbar's controls.
const GAP: i32 = 4;

/// Opens the picture at `path` in the Image Viewer and runs it until it
/// is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: &Path) -> Result<(), AppError> {
    shell_link::run(|link| ImageViewer::new(link, path), WINDOW_SIZE)
}

/// The pictures beside `path` in its folder, `path` among them, as Files
/// sorts names, and where `path` is: regular files only, never through a
/// link, of the types the viewer shows.
#[must_use]
pub fn siblings(path: &Path) -> (Vec<PathBuf>, usize) {
    let mut found: Vec<PathBuf> = path
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .take(MAX_SCANNED)
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|sibling| is_image(sibling))
        .collect();
    if !found.iter().any(|sibling| sibling == path) {
        found.push(path.to_path_buf());
    }
    found.sort_by(|a, b| natural(&label(a), &label(b)));
    let index = found
        .iter()
        .position(|sibling| sibling == path)
        .unwrap_or(0);
    (found, index)
}

/// What the toolbar's controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Previous,
    Next,
    ZoomOut,
    /// Fits the picture, or shows its actual size while it fits.
    ZoomToggle,
    ZoomIn,
}

/// The Image Viewer's window.
#[derive(Debug)]
pub struct ImageViewer {
    link: ShellLink,
    pictures: Vec<PathBuf>,
    index: usize,
    title: String,
    image: ImageView,
    size: (i32, i32),
    modifiers: u32,
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

impl ImageViewer {
    /// The viewer on the picture at `path`, among the pictures of its
    /// folder.
    #[must_use]
    pub fn new(link: ShellLink, path: &Path) -> Self {
        let (pictures, index) = siblings(path);
        Self {
            link,
            title: label(path),
            image: ImageView::open(path),
            pictures,
            index,
            size: (1, 1),
            modifiers: 0,
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// The picture shown.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.pictures[self.index]
    }

    /// Its view.
    #[must_use]
    pub const fn image(&self) -> &ImageView {
        &self.image
    }

    /// Shows the next picture of the folder, or the one before, round
    /// from the ends; returns whether there was another.
    pub fn step(&mut self, forward: bool) -> bool {
        let count = self.pictures.len();
        if count < 2 {
            return false;
        }
        self.index = if forward {
            (self.index + 1) % count
        } else {
            (self.index + count - 1) % count
        };
        self.image = ImageView::open(&self.pictures[self.index]);
        self.title = label(&self.pictures[self.index]);
        true
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Previous => {
                self.step(false);
            }
            Action::Next => {
                self.step(true);
            }
            Action::ZoomOut => self.image.zoom_out(),
            Action::ZoomIn => self.image.zoom_in(),
            Action::ZoomToggle => match self.image.zoom() {
                Zoom::Fit => self.image.actual_size(),
                Zoom::Scale(_) => self.image.fit(),
            },
        }
    }

    /// The toolbar: the folder's arrows and place on the left, the
    /// picture's name and size in the middle, and the zoom on the right.
    fn toolbar(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let (width, _) = self.size;
        let top = (TOOLBAR_HEIGHT - TOOL_BUTTON) / 2;
        let center_y = TOOLBAR_HEIGHT / 2;
        let button = |x: i32| Rect::new_clamped(x, top, TOOL_BUTTON, TOOL_BUTTON);
        let many = self.pictures.len() > 1;
        let mut left = TOOLBAR_INSET;
        ui.tool_button(
            button(left),
            Glyph::Chevron(Direction::Left),
            false,
            many.then_some(Action::Previous),
        );
        left += TOOL_BUTTON + GAP;
        ui.tool_button(
            button(left),
            Glyph::Chevron(Direction::Right),
            false,
            many.then_some(Action::Next),
        );
        left += TOOL_BUTTON + 2 * GAP;
        if many {
            let place = format!("{} / {}", self.index + 1, self.pictures.len());
            left += ui.label_centered(
                &place,
                (left, center_y),
                CAPTION.tabular(),
                palette.text_muted,
                80,
            );
        }

        let mut right = width - TOOLBAR_INSET;
        let zoom = self.image.zoom_label();
        let zoom_width = ui.text_width("800%", CAPTION.tabular());
        right -= zoom_width;
        let shown = self.image.picture().is_some();
        if shown {
            let at = right + zoom_width - ui.text_width(&zoom, CAPTION.tabular());
            ui.label_centered(
                &zoom,
                (at, center_y),
                CAPTION.tabular(),
                palette.text_muted,
                zoom_width,
            );
        }
        right -= GAP * 2;
        let controls: [(Action, &str); 3] = [
            (Action::ZoomIn, "+"),
            (
                Action::ZoomToggle,
                if self.image.zoom() == Zoom::Fit {
                    "100%"
                } else {
                    "Fit"
                },
            ),
            (Action::ZoomOut, "\u{2212}"),
        ];
        for (action, text) in controls {
            let side = ui.button_width(text).max(TOOL_BUTTON);
            right -= side;
            let rect = Rect::new_clamped(right, top, side, TOOL_BUTTON);
            if shown {
                ui.button(rect, text, action);
            }
            right -= GAP;
        }

        // The name and size, centered, cut to the room between.
        let dimensions = self
            .image
            .picture()
            .map(|picture| format!("{} \u{00D7} {}", picture.size().0, picture.size().1));
        let badge = dimensions
            .as_deref()
            .map_or(0, |text| ui.pill_width(text) + 8);
        let name = label(self.path());
        let room = (right - left - 2 * GAP - badge).max(0);
        let name_width = ui.text_width(&name, STRONG).min(room);
        let start = ((width - name_width - badge) / 2)
            .clamp(left + GAP, (right - name_width - badge).max(left + GAP));
        let drawn = ui.label_centered(&name, (start, center_y), STRONG, palette.text, room);
        if let Some(dimensions) = dimensions {
            ui.pill(
                &dimensions,
                (start + drawn + 8, center_y),
                palette.text_muted,
            );
        }
        ui.divider(0, TOOLBAR_HEIGHT - 1, width);
    }
}

impl AppView for ImageViewer {
    fn title(&self) -> &str {
        &self.title
    }

    fn app_id(&self) -> &str {
        IMAGE_VIEWER
    }

    fn font(&self) -> Option<&str> {
        self.link.font()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.on_resize(width, height);
        let palette = self.link.palette();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), false);
        let mut hits = self.targets.begin();
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                self.targets.pointer(),
                &mut hits,
            )
            .with_pressed(self.targets.pressed());
            // The picture first: its fitted zoom, which the toolbar shows,
            // follows the room it has.
            let body = Rect::new_clamped(
                MARGIN,
                TOOLBAR_HEIGHT + MARGIN,
                self.size.0 - 2 * MARGIN,
                self.size.1 - TOOLBAR_HEIGHT - 2 * MARGIN,
            );
            self.image.render(&mut ui, body);
            self.toolbar(&mut ui);
        }
        self.targets.end(hits);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        let lit = match event {
            PointerEvent::Motion { x, y } => self.targets.motion(x, y),
            PointerEvent::Leave => self.targets.leave(),
            PointerEvent::Press { x, y, .. } => {
                if self.targets.press(x, y).is_some() {
                    return true;
                }
                false
            }
            // A press let go elsewhere is drawn unpressed.
            PointerEvent::Release { x, y } => {
                let held = self.targets.pressed().is_some();
                if let Some(action) = self.targets.release(x, y) {
                    self.act(action);
                    return true;
                }
                held
            }
            PointerEvent::Menu { .. } => false,
        };
        self.image.on_pointer(event) || lit
    }

    fn on_scroll(&mut self, x: i32, y: i32, delta: f32) -> bool {
        self.image
            .on_scroll(x, y, delta, self.modifiers & CONTROL != 0)
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        let ctrl = modifiers & CONTROL != 0;
        match key {
            KEY_ESC => self.requests.push_back(Request::Close),
            KEY_W if ctrl => self.requests.push_back(Request::Close),
            KEY_LEFT | KEY_RIGHT if !ctrl => return self.step(key == KEY_RIGHT),
            _ => return self.image.key(key, modifiers),
        }
        true
    }

    fn on_modifiers(&mut self, modifiers: u32) {
        self.modifiers = modifiers;
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
    }

    fn on_configure(&mut self) -> bool {
        self.link.refresh()
    }

    fn cursor(&self) -> &'static str {
        if self.targets.hovered().is_some() {
            "pointer"
        } else {
            self.image.cursor().unwrap_or("default")
        }
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }
}

#[cfg(test)]
mod tests;
