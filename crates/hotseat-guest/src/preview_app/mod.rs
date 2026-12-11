//! Quick Look (`hotseat-guest preview <path>`): a file's look at a glance,
//! opened with `Space` in Files or on the desktop and closed with `Space`
//! or `Escape`. A picture shows in an [`ImageView`], text in a read-only
//! [`TextView`] (its first part only, when long), and anything else as a
//! card of its details; a button opens the file in the app that shows it
//! whole. It runs as the apps' user, so it can reach only what that user
//! can.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use tiny_skia::Pixmap;

use crate::damage::Rect;
use crate::files_app::{Kind, Properties, label};
use crate::mime::{self, IMAGE_VIEWER, TEXT_EDITOR};
use crate::shell_ipc::ShellRequest;
use crate::ui::draw::{CAPTION, LabelCache, STRONG};
use crate::ui::icons::{AppIcon, Glyph};
use crate::ui::image_view::{ImageView, is_image};
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::text_view::{self, TextAction, TextView};
use crate::ui::tokens::{PAGE_PADDING, TOOL_BUTTON, TOOLBAR_INSET};
use crate::ui::widgets::Ui;
use crate::ui::window::{AppView, PointerEvent, Request};
use crate::wayland::keys::{CONTROL, KEY_ESC, KEY_SPACE, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (760, 540);
/// The window's app id.
pub const APP_ID: &str = "hotseat-preview";
/// The most of a text file shown.
pub const MAX_TEXT: u64 = 256 * 1024;
/// The note under text cut at [`MAX_TEXT`].
pub const PARTIAL_NOTICE: &str = "Showing first 256 KB";
/// The header's height.
const HEADER: i32 = 52;
/// The room around a picture.
const MARGIN: i32 = 12;
/// The gap between the header's controls.
const GAP: i32 = 8;
/// The file's icon over its details.
const ICON: i32 = 64;

/// What the window shows of the file.
#[derive(Debug)]
pub enum Body {
    /// A picture.
    Image(ImageView),
    /// Text, only to read.
    Text(Box<TextView>),
    /// Its details, or none when it can't be read.
    Other(Option<Properties>),
}

/// What the header's controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Open,
    Close,
    Text(TextAction),
}

/// Quick Look's window.
#[derive(Debug)]
pub struct QuickLook {
    link: ShellLink,
    path: PathBuf,
    title: String,
    /// Its size and type, under its name.
    details: String,
    body: Body,
    /// Why opening the file failed.
    error: Option<String>,
    size: (i32, i32),
    modifiers: u32,
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

/// Shows the file at `path` in Quick Look until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: PathBuf) -> Result<(), AppError> {
    shell_link::run(|link| QuickLook::new(link, path), WINDOW_SIZE)
}

/// The file at `path`'s details, read without following it.
fn properties(path: &Path) -> Option<Properties> {
    let parent = path.parent()?;
    let dir = std::fs::File::open(parent).ok()?;
    Properties::read(dir, path.file_name()?, parent).ok()
}

impl QuickLook {
    /// Quick Look on the file at `path`.
    #[must_use]
    pub fn new(link: ShellLink, path: PathBuf) -> Self {
        let properties = properties(&path);
        let details = properties
            .as_ref()
            .map(|found| format!("{} \u{00B7} {}", found.size, found.kind))
            .unwrap_or_default();
        let body = if is_image(&path) {
            Body::Image(ImageView::open(&path))
        } else if let Some(text) = mime::is_text(&path)
            .then(|| text_view::load(&path, MAX_TEXT, true).ok())
            .flatten()
        {
            let view = TextView::new(text.text, false);
            Body::Text(Box::new(if text.truncated {
                view.with_notice(PARTIAL_NOTICE)
            } else {
                view
            }))
        } else {
            Body::Other(properties)
        };
        Self {
            link,
            title: label(&path),
            path,
            details,
            body,
            error: None,
            size: (1, 1),
            modifiers: 0,
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// What it shows of the file.
    #[must_use]
    pub const fn body(&self) -> &Body {
        &self.body
    }

    /// The open button's words, and the app it asks for: the one that
    /// shows the file whole, or else its default app.
    #[must_use]
    pub const fn opener(&self) -> (&'static str, Option<&'static str>) {
        match self.body {
            Body::Image(_) => ("Open in Image Viewer", Some(IMAGE_VIEWER)),
            Body::Text(_) => ("Open in Text Editor", Some(TEXT_EDITOR)),
            Body::Other(_) => ("Open", None),
        }
    }

    /// The request the open button makes of the desktop.
    #[must_use]
    pub fn open_request(&self) -> ShellRequest {
        ShellRequest::Open {
            path: self.path.clone(),
            app_id: self.opener().1.map(str::to_owned),
        }
    }

    /// Opens the file in its app and closes; a refusal shows instead.
    fn open(&mut self) {
        let request = self.open_request();
        match self.link.request(&request) {
            Ok(()) => self.requests.push_back(Request::Close),
            Err(error) => self.error = Some(format!("Couldn't open it: {error}")),
        }
    }

    fn act(&mut self, action: Action, at: (i32, i32)) {
        match action {
            Action::Open => self.open(),
            Action::Close => self.requests.push_back(Request::Close),
            Action::Text(action) => {
                if let Body::Text(view) = &mut self.body {
                    view.act(action, at);
                }
            }
        }
    }

    /// The header: the name over its size and type, the open button and
    /// the close button.
    fn header(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let width = self.size.0;
        let top = (HEADER - TOOL_BUTTON) / 2;
        let mut right = width - TOOLBAR_INSET;
        right -= TOOL_BUTTON;
        ui.tool_button(
            Rect::new_clamped(right, top, TOOL_BUTTON, TOOL_BUTTON),
            Glyph::Close,
            false,
            Some(Action::Close),
        );
        right -= GAP;
        let text = self.opener().0;
        let side = ui.button_width(text);
        right -= side;
        ui.button(
            Rect::new_clamped(right, top, side, TOOL_BUTTON),
            text,
            Action::Open,
        );
        let left = PAGE_PADDING - 8;
        let room = right - left - GAP;
        let under = self.error.as_deref().unwrap_or(&self.details);
        let color = if self.error.is_some() {
            palette.close
        } else {
            palette.text_muted
        };
        ui.label_centered(&self.title, (left, 18), STRONG, palette.text, room);
        ui.label_centered(under, (left, 36), CAPTION, color, room);
        ui.divider(0, HEADER - 1, width);
    }
}

impl AppView for QuickLook {
    fn title(&self) -> &str {
        &self.title
    }

    fn app_id(&self) -> &str {
        APP_ID
    }

    fn font(&self) -> Option<&str> {
        self.link.font()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.on_resize(width, height);
        let (width, height) = self.size;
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
            self.header(&mut ui);
            let body = Rect::new_clamped(0, HEADER, width, height - HEADER);
            match &mut self.body {
                Body::Image(image) => image.render(&mut ui, body.inset(MARGIN)),
                Body::Text(view) => view.render(&mut ui, body, Action::Text),
                Body::Other(Some(properties)) => {
                    let glyph = Kind::of(OsStr::new(&properties.name)).glyph();
                    let icon =
                        Rect::new_clamped((width - ICON) / 2, HEADER + PAGE_PADDING, ICON, ICON);
                    ui.app_icon_faded(&AppIcon::File(glyph), icon, 1.0);
                    let card = (width - 2 * PAGE_PADDING).min(480);
                    let rows = properties.rows();
                    ui.info_card(
                        (width - card) / 2,
                        icon.bottom() + PAGE_PADDING,
                        card,
                        &rows,
                    );
                }
                Body::Other(None) => {
                    ui.label_in(
                        "This file couldn't be read.",
                        body,
                        STRONG,
                        palette.text_muted,
                        true,
                    );
                }
            }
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
                    self.act(action, (x, y));
                    return true;
                }
                held
            }
        };
        let moved = match &mut self.body {
            Body::Image(image) => image.on_pointer(event),
            Body::Text(view) => view.on_pointer(event),
            Body::Other(_) => false,
        };
        moved || lit
    }

    fn on_scroll(&mut self, x: i32, y: i32, delta: (f32, f32), smooth: bool) -> bool {
        match &mut self.body {
            Body::Image(image) => image.on_scroll(x, y, delta, self.modifiers & CONTROL != 0),
            Body::Text(view) => view.on_scroll(x, y, delta, smooth),
            Body::Other(_) => false,
        }
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        let taken = match &mut self.body {
            Body::Image(image) => image.key(key, modifiers),
            Body::Text(view) => view.on_key(key, modifiers),
            Body::Other(_) => false,
        };
        if taken {
            return true;
        }
        let ctrl = modifiers & CONTROL != 0;
        if matches!(key, KEY_SPACE | KEY_ESC) && !ctrl || key == KEY_W && ctrl {
            self.requests.push_back(Request::Close);
            return true;
        }
        false
    }

    fn on_paste(&mut self, text: &str) -> bool {
        match &mut self.body {
            Body::Text(view) => view.on_paste(text),
            _ => false,
        }
    }

    fn on_modifiers(&mut self, modifiers: u32) {
        self.modifiers = modifiers;
        if let Body::Text(view) = &mut self.body {
            view.set_modifiers(modifiers);
        }
    }

    fn on_focus(&mut self, focused: bool) -> bool {
        if let Body::Text(view) = &mut self.body {
            view.set_focused(focused);
        }
        true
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
            return "pointer";
        }
        match &self.body {
            Body::Image(image) => image.cursor(),
            Body::Text(view) => view.cursor(self.targets.pointer()),
            Body::Other(_) => None,
        }
        .unwrap_or("default")
    }

    fn animating(&self) -> bool {
        matches!(&self.body, Body::Text(view) if view.animating())
    }

    fn finish_animations(&mut self) {
        if let Body::Text(view) = &mut self.body {
            view.finish_animations();
        }
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front().or_else(|| match &mut self.body {
            Body::Text(view) => view.take_request(),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests;
