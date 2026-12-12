//! The built-in Text Editor (`hotseat-guest edit [path]`): a file's text
//! in an editable [`TextView`], saved whole with `Ctrl+S` ([`save`]), and
//! a question before unsaved changes are closed away. With no file it
//! starts an untitled one, saved into the home's Documents. A file dropped
//! on it opens in its place, after the same question when the text has
//! unsaved changes. It runs as the apps' user, so it can reach only what
//! that user can.

mod save;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

pub use save::save;

use crate::damage::Rect;
use crate::files_app::{DOCUMENTS, UNTITLED, label, new_file_named};
use crate::mime::TEXT_EDITOR;
use crate::ui::draw::{CAPTION, LabelCache, STRONG, with_alpha};
use crate::ui::pane;
use crate::ui::shell_link::{self, AppError, ShellLink};
use crate::ui::targets::Targets;
use crate::ui::text_view::{self, TextAction, TextError, TextView};
use crate::ui::tokens::{TOOL_BUTTON, TOOLBAR_HEIGHT, TOOLBAR_INSET};
use crate::ui::widgets::Ui;
use crate::ui::window::{AppView, DropAction, PointerEvent, Request};
use crate::wayland::keys::{ALT, CONTROL, KEY_ENTER, KEY_ESC, KEY_KPENTER, KEY_S, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (860, 600);
/// The largest file opened.
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// The status bar's height.
const STATUS_BAR: i32 = 26;
/// The question's bar, below the top bar while it asks.
const GUARD_BAR: i32 = 44;
/// How long "Saved" shows.
const SAVED_FOR: Duration = Duration::from_secs(2);
/// The gap between controls.
const GAP: i32 = 8;
/// The dirty dot's size.
const DOT: i32 = 8;

/// What the editor's controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Save,
    Find,
    Text(TextAction),
    /// Saves, then closes.
    GuardSave,
    /// Closes without saving.
    GuardDiscard,
    /// Keeps the window open.
    GuardCancel,
}

/// What the status bar says for a while.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Saved, until then.
    Saved(Instant),
    /// The last save failed, and why.
    Failed(String),
}

/// The Text Editor's window.
#[derive(Debug)]
pub struct TextEditor {
    link: ShellLink,
    /// The file, or none until an untitled one is first saved.
    path: Option<PathBuf>,
    title: String,
    /// The text, or why the file can't be edited.
    document: Result<TextView, TextError>,
    status: Option<Status>,
    /// Whether it asks to save before closing, or before opening `opening`.
    guard: bool,
    /// A file dropped on it, opened once the question about unsaved
    /// changes is answered.
    opening: Option<PathBuf>,
    /// Whether files are dragged over it, which lights it.
    drop_over: bool,
    size: (i32, i32),
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

/// Opens the file at `path`, or an untitled one, in the Text Editor and
/// runs it until it is closed.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: Option<PathBuf>) -> Result<(), AppError> {
    shell_link::run(|link| TextEditor::new(link, path), WINDOW_SIZE)
}

impl TextEditor {
    /// The editor on the file at `path`: a file not there yet starts
    /// empty and is made when saved; with none, an untitled one.
    #[must_use]
    pub fn new(link: ShellLink, path: Option<PathBuf>) -> Self {
        Self {
            link,
            title: path.as_deref().map_or_else(|| UNTITLED.to_owned(), label),
            document: load(path.as_deref()),
            path,
            status: None,
            guard: false,
            opening: None,
            drop_over: false,
            size: (1, 1),
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// The file, once it has one.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The text.
    ///
    /// # Errors
    ///
    /// Why the file can't be edited, when it can't.
    pub const fn document(&self) -> Result<&TextView, TextError> {
        match &self.document {
            Ok(view) => Ok(view),
            Err(error) => Err(*error),
        }
    }

    /// Whether the text changed since it was opened or last saved.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.document
            .as_ref()
            .is_ok_and(|view| view.buffer().dirty())
    }

    /// Whether it asks to save before closing.
    #[must_use]
    pub const fn asks_to_save(&self) -> bool {
        self.guard
    }

    /// The status bar's words: where the caret is, the lines, and the
    /// encoding.
    #[must_use]
    pub fn position(&self) -> Option<String> {
        let buffer = self.document.as_ref().ok()?.buffer();
        let (line, column) = buffer.position(buffer.caret());
        let lines = buffer.line_count();
        let noun = if lines == 1 { "line" } else { "lines" };
        Some(format!(
            "Ln {}, Col {} \u{00B7} {lines} {noun} \u{00B7} UTF-8",
            line + 1,
            column + 1
        ))
    }

    /// Saves the text: to its file, or else to a new untitled one in
    /// Documents. Returns whether it was saved; why not shows in the
    /// status bar.
    pub fn save(&mut self) -> bool {
        let Ok(view) = &mut self.document else {
            return false;
        };
        let home = &self.link.info().files_dir;
        let (path, created) = match &self.path {
            Some(path) if !crate::files::is_staged_drop(home, path) => (Ok(path.clone()), false),
            staged => {
                let documents = home.join(DOCUMENTS);
                let name = staged
                    .as_deref()
                    .and_then(Path::file_name)
                    .unwrap_or_else(|| std::ffi::OsStr::new(UNTITLED));
                let made = std::fs::create_dir_all(&documents);
                (made.and_then(|()| new_file_named(&documents, name)), true)
            }
        };
        let saved = path.and_then(|path| {
            if let Err(error) = save(&path, view.buffer().text().as_bytes()) {
                if created {
                    let _ = std::fs::remove_file(&path);
                }
                return Err(error);
            }
            Ok(path)
        });
        match saved {
            Ok(path) => {
                view.mark_saved();
                self.title = label(&path);
                self.path = Some(path);
                self.status = Some(Status::Saved(Instant::now() + SAVED_FOR));
                true
            }
            Err(error) => {
                self.status = Some(Status::Failed(format!("Couldn't save: {error}")));
                false
            }
        }
    }

    /// Closes the window, or first asks to save unsaved changes.
    fn close(&mut self) {
        self.opening = None;
        if self.dirty() {
            self.guard = true;
        } else {
            self.requests.push_back(Request::Close);
        }
    }

    /// Opens the file at `path` in place of the text, or first asks to
    /// save unsaved changes.
    fn open(&mut self, path: PathBuf) {
        if self.dirty() {
            self.opening = Some(path);
            self.guard = true;
            return;
        }
        self.title = label(&path);
        self.document = load(Some(&path));
        self.path = Some(path);
        self.status = None;
    }

    /// What follows the question about unsaved changes once they are
    /// saved or let go: the dropped file opens, or else the window closes.
    fn after_guard(&mut self) {
        match self.opening.take() {
            Some(path) => {
                self.guard = false;
                self.open(path);
            }
            None => self.requests.push_back(Request::Close),
        }
    }

    fn act(&mut self, action: Action, at: (i32, i32)) {
        match action {
            Action::Save => {
                self.save();
            }
            Action::Find => {
                if let Ok(view) = &mut self.document {
                    view.open_find();
                }
            }
            Action::Text(action) => {
                if let Ok(view) = &mut self.document {
                    view.act(action, at);
                }
            }
            Action::GuardSave => {
                self.guard = false;
                if self.save() {
                    self.after_guard();
                }
            }
            Action::GuardDiscard => {
                self.guard = false;
                if let Ok(view) = &mut self.document {
                    view.mark_saved();
                }
                self.after_guard();
            }
            Action::GuardCancel => {
                self.guard = false;
                self.opening = None;
            }
        }
    }

    /// The top bar: the name with a dot while unsaved, and the buttons.
    fn top_bar(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let width = self.size.0;
        let top = (TOOLBAR_HEIGHT - TOOL_BUTTON) / 2;
        let center_y = TOOLBAR_HEIGHT / 2;
        let mut right = width - TOOLBAR_INSET;
        if self.document.is_ok() {
            for (action, text) in [(Action::Find, "Find"), (Action::Save, "Save")] {
                let side = ui.button_width(text);
                right -= side;
                ui.button(
                    Rect::new_clamped(right, top, side, TOOL_BUTTON),
                    text,
                    action,
                );
                right -= GAP;
            }
        }
        let left = TOOLBAR_INSET + 4;
        let room = right - left - DOT - 2 * GAP;
        let drawn = ui.label_centered(&self.title, (left, center_y), STRONG, palette.text, room);
        if self.dirty() {
            let dot = Rect::new_clamped(left + drawn + GAP, center_y - DOT / 2, DOT, DOT);
            ui.fill(dot, 4.0, palette.accent);
        }
        ui.divider(0, TOOLBAR_HEIGHT - 1, width);
    }

    /// The question asked before unsaved changes are closed away.
    fn guard_bar(&self, ui: &mut Ui<'_, Action>, bar: Rect) {
        let palette = ui.palette;
        ui.fill(bar, 0.0, with_alpha(palette.accent, 24));
        let top = bar.y() + (bar.height() - TOOL_BUTTON) / 2;
        let mut right = bar.right() - TOOLBAR_INSET;
        for (action, text) in [
            (Action::GuardSave, "Save"),
            (Action::GuardDiscard, "Don't save"),
            (Action::GuardCancel, "Cancel"),
        ] {
            let side = ui.button_width(text);
            right -= side;
            ui.button(
                Rect::new_clamped(right, top, side, TOOL_BUTTON),
                text,
                action,
            );
            right -= GAP;
        }
        let question = format!("Save changes to {}?", self.title);
        let left = bar.x() + TOOLBAR_INSET + 4;
        ui.label_centered(
            &question,
            (left, bar.y() + bar.height() / 2),
            STRONG,
            palette.text,
            right - left - GAP,
        );
        ui.divider(bar.x(), bar.bottom() - 1, bar.width());
    }

    /// The status bar along the foot.
    fn status_bar(&self, ui: &mut Ui<'_, Action>, bar: Rect) {
        let palette = ui.palette;
        ui.divider(bar.x(), bar.y(), bar.width());
        let pad = TOOLBAR_INSET + 4;
        let room = Rect::new_clamped(bar.x() + pad, bar.y(), bar.width() - 2 * pad, bar.height());
        let mut used = 0;
        match &self.status {
            Some(Status::Saved(_)) => {
                used = ui.text_width("Saved", CAPTION) + GAP;
                ui.label_in("Saved", room, CAPTION, palette.accent, false);
            }
            Some(Status::Failed(why)) => {
                ui.label_in(why, room, CAPTION, palette.close, false);
                return;
            }
            None => {}
        }
        if let Some(position) = self.position() {
            let width = ui
                .text_width(&position, CAPTION.tabular())
                .min(room.width() - used);
            let at = Rect::new_clamped(room.right() - width, room.y(), width, room.height());
            ui.label_in(&position, at, CAPTION.tabular(), palette.text_muted, false);
        }
    }
}

/// The text of the file at `path` to edit: a file not there yet, or none,
/// starts empty and is made when saved.
fn load(path: Option<&Path>) -> Result<TextView, TextError> {
    match path {
        Some(path) if path.symlink_metadata().is_ok() => {
            text_view::load(path, MAX_BYTES, false).map(|loaded| TextView::new(loaded.text, true))
        }
        _ => Ok(TextView::new(String::new(), true)),
    }
}

impl AppView for TextEditor {
    /// It only opens what is dropped: a move would have the dragging app
    /// delete the file being edited.
    const TAKES_MOVES: bool = false;

    fn title(&self) -> &str {
        &self.title
    }

    fn app_id(&self) -> &str {
        TEXT_EDITOR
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
            self.top_bar(&mut ui);
            let mut top = TOOLBAR_HEIGHT;
            if self.guard {
                self.guard_bar(&mut ui, Rect::new_clamped(0, top, width, GUARD_BAR));
                top += GUARD_BAR;
            }
            let bar = Rect::new_clamped(0, height - STATUS_BAR, width, STATUS_BAR);
            let body = Rect::new_clamped(0, top, width, height - top - STATUS_BAR);
            match &mut self.document {
                Ok(view) => view.render(&mut ui, body, Action::Text),
                Err(error) => {
                    let message = error.to_string();
                    ui.label_in(&message, body, STRONG, palette.text_muted, true);
                }
            }
            if self.drop_over {
                let accent = ui.palette.accent;
                let lit = body.inset(GAP);
                ui.fill(lit, 12.0, with_alpha(accent, 20));
                ui.outline(lit, 12.0, accent);
            }
            self.status_bar(&mut ui, bar);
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
        let moved = self
            .document
            .as_mut()
            .is_ok_and(|view| view.on_pointer(event));
        moved || lit
    }

    fn on_scroll(&mut self, x: i32, y: i32, delta: (f32, f32), smooth: bool) -> bool {
        let smooth = smooth && !self.link.reduced_motion();
        self.document
            .as_mut()
            .is_ok_and(|view| view.on_scroll(x, y, delta, smooth))
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        let ctrl = modifiers & CONTROL != 0 && modifiers & ALT == 0;
        if self.guard {
            match key {
                KEY_ENTER | KEY_KPENTER => self.act(Action::GuardSave, (0, 0)),
                KEY_ESC => self.act(Action::GuardCancel, (0, 0)),
                _ => return false,
            }
            return true;
        }
        match key {
            KEY_S if ctrl => {
                self.save();
                true
            }
            KEY_W if ctrl => {
                self.close();
                true
            }
            _ => self
                .document
                .as_mut()
                .is_ok_and(|view| view.on_key(key, modifiers)),
        }
    }

    fn on_paste(&mut self, text: &str) -> bool {
        !self.guard && self.document.as_mut().is_ok_and(|view| view.on_paste(text))
    }

    fn on_modifiers(&mut self, modifiers: u32) {
        if let Ok(view) = &mut self.document {
            view.set_modifiers(modifiers);
        }
    }

    fn on_close(&mut self) -> bool {
        self.opening = None;
        if self.dirty() {
            self.guard = true;
            return false;
        }
        true
    }

    fn on_focus(&mut self, focused: bool) -> bool {
        if let Ok(view) = &mut self.document {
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
        let changed = self.link.refresh();
        if self.link.reduced_motion() {
            self.finish_animations();
        }
        changed
    }

    fn cursor(&self) -> &'static str {
        if self.targets.hovered().is_some() {
            return "pointer";
        }
        self.document
            .as_ref()
            .ok()
            .and_then(|view| view.cursor(self.targets.pointer()))
            .unwrap_or("default")
    }

    fn animating(&self) -> bool {
        self.document.as_ref().is_ok_and(TextView::animating)
    }

    fn finish_animations(&mut self) {
        if let Ok(view) = &mut self.document {
            view.finish_animations();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self.status {
            Some(Status::Saved(until)) => Some(until),
            _ => None,
        }
    }

    fn on_deadline(&mut self, now: Instant) -> bool {
        match self.status {
            Some(Status::Saved(until)) if now >= until => {
                self.status = None;
                true
            }
            _ => false,
        }
    }

    fn on_drag_motion(&mut self, _x: i32, _y: i32, _paths: &[PathBuf]) -> bool {
        !std::mem::replace(&mut self.drop_over, true)
    }

    fn on_drag_leave(&mut self) -> bool {
        std::mem::take(&mut self.drop_over)
    }

    /// Opens the first file dropped in place of the text, asking first to
    /// save unsaved changes.
    fn on_drop(&mut self, _x: i32, _y: i32, paths: Vec<PathBuf>, _action: DropAction) -> bool {
        let Some(path) = paths.into_iter().next() else {
            return false;
        };
        self.open(path);
        true
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests
            .pop_front()
            .or_else(|| self.document.as_mut().ok()?.take_request())
    }
}

#[cfg(test)]
mod tests;
