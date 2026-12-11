//! The built-in Image Viewer (`hotseat-guest image [path]`): a picture
//! fitted, zoomed and panned ([`ImageView`]), and the other pictures of
//! its folder a key or a click away, in the order Files lists them.
//! Opened on nothing, it waits for a picture dropped on it. It runs as
//! the apps' user, so it can reach only what that user can.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use tiny_skia::Pixmap;

use crate::damage::Rect;
use crate::files_app::{label, natural};
use crate::mime::IMAGE_VIEWER;
use crate::ui::draw::{CAPTION, LabelCache, STRONG, with_alpha};
use crate::ui::icons::{AppIcon, Direction, Glyph};
use crate::ui::image_view::{ImageView, Zoom, is_image};
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::tokens::{TOOL_BUTTON, TOOLBAR_HEIGHT, TOOLBAR_INSET};
use crate::ui::widgets::Ui;
use crate::ui::window::{AppView, DropAction, PointerEvent, Request};
use crate::wayland::keys::{CONTROL, KEY_ESC, KEY_LEFT, KEY_RIGHT, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (900, 620);
/// The most entries of a folder looked at for its pictures.
const MAX_SCANNED: usize = 4096;
/// The room around the picture.
const MARGIN: i32 = 12;
/// The gap between the toolbar's controls.
const GAP: i32 = 4;
/// The app's icon over the words while nothing is shown.
const ICON: i32 = 72;
/// The window's title while nothing is shown.
const TITLE: &str = "Image Viewer";

/// Opens the picture at `path`, or none, in the Image Viewer and runs it
/// until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: Option<&Path>) -> Result<(), AppError> {
    shell_link::run(
        |link| match path {
            Some(path) => ImageViewer::new(link, path),
            None => ImageViewer::empty(link),
        },
        WINDOW_SIZE,
    )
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
    /// The pictures of the folder of the one shown; none while nothing is.
    pictures: Vec<PathBuf>,
    index: usize,
    title: String,
    /// The picture shown, or why it can't be; none while nothing is open.
    image: Option<ImageView>,
    /// Whether files are dragged over the window, to be dropped.
    drop_over: bool,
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
        let mut viewer = Self::empty(link);
        viewer.open(path);
        viewer
    }

    /// The viewer on nothing, waiting for a picture dropped on it.
    #[must_use]
    pub fn empty(link: ShellLink) -> Self {
        Self {
            link,
            pictures: Vec::new(),
            index: 0,
            title: TITLE.to_owned(),
            image: None,
            drop_over: false,
            size: (1, 1),
            modifiers: 0,
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// Shows the picture at `path`, among the pictures of its folder; one
    /// that can't be shown says why.
    pub fn open(&mut self, path: &Path) {
        let (pictures, index) = siblings(path);
        self.title = label(path);
        self.image = Some(ImageView::open(path));
        self.pictures = pictures;
        self.index = index;
    }

    /// The picture shown, if any.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.pictures.get(self.index).map(PathBuf::as_path)
    }

    /// Its view, if a picture is open.
    #[must_use]
    pub const fn image(&self) -> Option<&ImageView> {
        self.image.as_ref()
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
        let path = &self.pictures[self.index];
        self.image = Some(ImageView::open(path));
        self.title = label(path);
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
            Action::ZoomOut => self.image.iter_mut().for_each(ImageView::zoom_out),
            Action::ZoomIn => self.image.iter_mut().for_each(ImageView::zoom_in),
            Action::ZoomToggle => {
                if let Some(image) = &mut self.image {
                    match image.zoom() {
                        Zoom::Fit => image.actual_size(),
                        Zoom::Scale(_) => image.fit(),
                    }
                }
            }
        }
    }

    /// What shows while no picture does: the app's icon over what to do,
    /// or over why the file dropped or opened can't be shown.
    fn placeholder(ui: &mut Ui<'_, Action>, body: Rect, error: Option<&str>) {
        let palette = ui.palette;
        let (heading, hint) = match error {
            Some(error) => (error, "Drop another image here to view it."),
            None => ("No image open", "Drop an image here to view it."),
        };
        let top = body.y() + (body.height() - ICON - 52) / 2;
        let icon = Rect::new_clamped(body.x() + (body.width() - ICON) / 2, top, ICON, ICON);
        ui.app_icon_faded(
            &AppIcon::ImageViewer,
            icon,
            if error.is_some() { 0.6 } else { 1.0 },
        );
        let line = |y| Rect::new_clamped(body.x(), y, body.width(), 20);
        ui.label_in(
            heading,
            line(icon.bottom() + 16),
            STRONG,
            palette.text,
            true,
        );
        ui.label_in(
            hint,
            line(icon.bottom() + 38),
            CAPTION,
            palette.text_muted,
            true,
        );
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
        let zoom = self
            .image
            .as_ref()
            .map(ImageView::zoom_label)
            .unwrap_or_default();
        let zoom_width = ui.text_width("800%", CAPTION.tabular());
        right -= zoom_width;
        let shown = self
            .image
            .as_ref()
            .is_some_and(|image| image.picture().is_some());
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
                if self
                    .image
                    .as_ref()
                    .is_none_or(|image| image.zoom() == Zoom::Fit)
                {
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

        self.name_and_size(ui, (left, right));
        ui.divider(0, TOOLBAR_HEIGHT - 1, width);
    }

    /// The picture's name and size, centered in the toolbar, cut to the
    /// room between `left` and `right`.
    fn name_and_size(&self, ui: &mut Ui<'_, Action>, (left, right): (i32, i32)) {
        let palette = ui.palette;
        let width = self.size.0;
        let center_y = TOOLBAR_HEIGHT / 2;
        let Some(name) = self.path().map(label) else {
            return;
        };
        let dimensions = self
            .image
            .as_ref()
            .and_then(ImageView::picture)
            .map(|picture| format!("{} \u{00D7} {}", picture.size().0, picture.size().1));
        let badge = dimensions
            .as_deref()
            .map_or(0, |text| ui.pill_width(text) + 8);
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
    }
}

impl AppView for ImageViewer {
    /// It only shows what is dropped: a move would have the dragging app
    /// delete the picture shown.
    const TAKES_MOVES: bool = false;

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
            match &mut self.image {
                Some(image) if image.picture().is_some() => image.render(&mut ui, body),
                Some(image) => {
                    let error = image.error().map(|error| error.to_string());
                    Self::placeholder(&mut ui, body, error.as_deref());
                }
                None => Self::placeholder(&mut ui, body, None),
            }
            if self.drop_over {
                let accent = ui.palette.accent;
                ui.fill(body, 12.0, with_alpha(accent, 20));
                ui.outline(body, 12.0, accent);
            }
            self.toolbar(&mut ui);
        }
        self.targets.end(hits);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        let lit = match event {
            PointerEvent::Motion { x, y } => self.targets.motion(x, y),
            PointerEvent::Leave => self.targets.leave(),
            PointerEvent::Press { x, y, .. } if self.targets.press(x, y).is_some() => return true,
            PointerEvent::Press { .. } | PointerEvent::Menu { .. } => false,
            // A press let go elsewhere is drawn unpressed.
            PointerEvent::Release { x, y } => {
                let held = self.targets.pressed().is_some();
                if let Some(action) = self.targets.release(x, y) {
                    self.act(action);
                    return true;
                }
                held
            }
        };
        let moved = self
            .image
            .as_mut()
            .is_some_and(|image| image.on_pointer(event));
        moved || lit
    }

    fn on_scroll(&mut self, x: i32, y: i32, delta: (f32, f32), _smooth: bool) -> bool {
        let zoom = self.modifiers & CONTROL != 0;
        self.image
            .as_mut()
            .is_some_and(|image| image.on_scroll(x, y, delta, zoom))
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
            _ => {
                return self
                    .image
                    .as_mut()
                    .is_some_and(|image| image.key(key, modifiers));
            }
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
            self.image
                .as_ref()
                .and_then(ImageView::cursor)
                .unwrap_or("default")
        }
    }

    fn on_drag_motion(&mut self, _x: i32, _y: i32, _paths: &[PathBuf]) -> bool {
        !std::mem::replace(&mut self.drop_over, true)
    }

    fn on_drag_leave(&mut self) -> bool {
        std::mem::take(&mut self.drop_over)
    }

    /// Shows the first picture dropped, or else says why the first file
    /// can't be shown; taken only when it shows. The drop's light goes as
    /// the drag ends, taken or not ([`AppView::on_drag_leave`]).
    fn on_drop(&mut self, _x: i32, _y: i32, paths: Vec<PathBuf>, _action: DropAction) -> bool {
        let Some(path) = paths
            .iter()
            .find(|path| is_image(path))
            .or_else(|| paths.first())
        else {
            return false;
        };
        self.open(path);
        self.image
            .as_ref()
            .is_some_and(|image| image.picture().is_some())
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }
}

#[cfg(test)]
mod tests;
