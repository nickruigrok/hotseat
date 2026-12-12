//! Quick Look (`hotseat-guest preview <path>`): a file's look at a glance,
//! opened with `Space` in Files or on the desktop and closed with `Space`
//! or `Escape`. A picture shows in an [`ImageView`], text in a read-only
//! [`TextView`] (its first part only, when long), a folder in Files' own
//! table ([`FolderLook`]), and anything else as a card of its details,
//! each under the same header naming it. A button there opens the item in
//! the app that shows it whole. While open, it
//! follows the selection in Files through its own socket ([`socket`]),
//! changing in place to what is asked in the apps' home, reached through
//! no link. It runs as the apps' user, so it can reach only what that user
//! can.

mod folder;
mod socket;

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};

use tiny_skia::Pixmap;

use crate::damage::Rect;
use crate::files::open_home_folder;
use crate::files_app::{Kind, Properties, label};
use crate::mime::{self, IMAGE_VIEWER, TEXT_EDITOR};
use crate::shell_ipc::ShellRequest;
use crate::time_zone::TimeZone;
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

pub use folder::FolderLook;
use folder::Pick;
pub use socket::{Ask, Listener, Notifier, SOCKET, notify_selection, send, send_verified, toggle};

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
    /// A folder, in Files' table.
    Folder(Box<FolderLook>),
    /// Its details, or none when it can't be read.
    Other(Option<Properties>),
}

/// What the header's controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Open,
    Close,
    Text(TextAction),
    Folder(Pick),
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
    focused: bool,
    targets: Targets<Action>,
    requests: VecDeque<Request>,
    /// Where Files tells it what is selected; none when it couldn't
    /// listen, and then it shows only the item it opened on.
    socket: Option<Listener>,
    /// The apps' home: what Files asks to show is in it, reached through
    /// no link, and a folder's place is shown from it.
    home: PathBuf,
}

/// Shows the item at `path` in Quick Look until it is closed, following
/// the selection in Files while open.
///
/// # Errors
///
/// When the desktop or its compositor can't be reached.
pub fn run(path: PathBuf) -> Result<(), AppError> {
    shell_link::run(
        |link| {
            let look = QuickLook::new(link, path);
            // Without its socket it still shows what it opened on.
            let socket = std::env::var_os("XDG_RUNTIME_DIR")
                .map(|dir| Listener::bind(&PathBuf::from(dir).join(SOCKET)));
            match socket {
                Some(Ok(listener)) => look.with_socket(listener),
                _ => look,
            }
        },
        WINDOW_SIZE,
    )
}

/// The item at `path`: its details, under its name, and how it shows. A
/// folder, no link, is listed at once and its size counted meanwhile
/// ([`FolderLook::read`]), its shortcuts' icons found from `home`; its
/// details are its own ([`FolderLook::summary`]).
fn load(path: &Path, home: &Path) -> (String, Body) {
    if let Ok(folder) = FolderLook::read(path, home) {
        return (String::new(), Body::Folder(Box::new(folder)));
    }
    let properties = properties(path);
    let details = properties
        .as_ref()
        .map(|found| format!("{} \u{00B7} {}", found.size, found.kind))
        .unwrap_or_default();
    let body = if is_image(path) {
        Body::Image(ImageView::open(path))
    } else if let Some(text) = mime::is_text(path)
        .then(|| text_view::load(path, MAX_TEXT, true).ok())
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
    (details, body)
}

/// The file at `path`'s details, read without following it.
fn properties(path: &Path) -> Option<Properties> {
    let parent = path.parent()?;
    let dir = std::fs::File::open(parent).ok()?;
    Properties::read(dir, path.file_name()?, parent, &TimeZone::local()).ok()
}

impl QuickLook {
    /// Quick Look on the item at `path`, for the apps' user
    /// ([`crate::init::seat_home`]).
    #[must_use]
    pub fn new(link: ShellLink, path: PathBuf) -> Self {
        let home = crate::init::seat_home(None);
        let (details, body) = load(&path, &home);
        Self {
            link,
            title: label(&path),
            path,
            details,
            body,
            error: None,
            size: (1, 1),
            modifiers: 0,
            focused: false,
            targets: Targets::default(),
            requests: VecDeque::new(),
            socket: None,
            home,
        }
    }

    /// Shows only what is in `home` when Files asks, in place of the apps'
    /// user's.
    #[must_use]
    pub fn with_home(mut self, home: PathBuf) -> Self {
        self.home = home;
        self
    }

    /// Follows the selection in Files told on `socket`.
    #[must_use]
    pub fn with_socket(mut self, socket: Listener) -> Self {
        self.socket = Some(socket);
        self
    }

    /// The item it shows.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Shows the item at `path` instead, in place: the window, its size
    /// and its focus stay.
    pub fn show(&mut self, path: PathBuf) {
        let (details, mut body) = load(&path, &self.home);
        if let Body::Text(view) = &mut body {
            view.set_focused(self.focused);
            view.set_modifiers(self.modifiers);
        }
        self.title = label(&path);
        self.path = path;
        self.details = details;
        self.body = body;
        self.error = None;
    }

    /// Answers what Files asked: `Space` on the item shown closes it, and
    /// anything else shows the item asked about, when it is in the home,
    /// reached through no link ([`QuickLook::reachable`]). Returns whether
    /// it changed.
    pub fn answer(&mut self, ask: Ask, path: PathBuf) -> bool {
        if !self.reachable(&path) {
            return false;
        }
        if path == self.path {
            if ask == Ask::Toggle {
                self.requests.push_back(Request::Close);
            }
            return false;
        }
        self.show(path);
        true
    }

    /// Whether the item at `path` is in the home and reached from it
    /// through no link, each folder on the way opened refusing one, as
    /// the desktop's own Quick Look asks: the item itself may be a link,
    /// shown as what it points at.
    fn reachable(&self, path: &Path) -> bool {
        let (Some(parent), Some(_)) = (path.parent(), path.file_name()) else {
            return false;
        };
        open_home_folder(&self.home, parent, |_| Ok(())).is_ok()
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
            // A folder opens in Files, its default app.
            Body::Folder(_) => ("Open in Files", None),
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
            Action::Folder(pick) => {
                if let Body::Folder(folder) = &mut self.body {
                    folder.pick(pick, at);
                }
            }
        }
    }

    /// Where the body is: all under the header.
    fn body_rect(&self) -> Rect {
        let (width, height) = self.size;
        Rect::new_clamped(0, HEADER, width, height - HEADER)
    }

    /// The header: the name over its details, the open button and the
    /// close button.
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
        let summary = match &self.body {
            Body::Folder(folder) => folder.summary(),
            _ => String::new(),
        };
        let details = if matches!(self.body, Body::Folder(_)) {
            &summary
        } else {
            &self.details
        };
        let under = self.error.as_deref().unwrap_or(details);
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
        let width = self.size.0;
        let palette = self.link.palette();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), false);
        let mut hits = self.targets.begin();
        let pointer = self.targets.pointer();
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                pointer,
                &mut hits,
            )
            .with_pressed(self.targets.pressed());
            self.header(&mut ui);
            let body = self.body_rect();
            match &mut self.body {
                Body::Image(image) => image.render(&mut ui, body.inset(MARGIN)),
                Body::Text(view) => view.render(&mut ui, body, Action::Text),
                // Drawn below, its rows on a layer of their own.
                Body::Folder(_) => {}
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
        let body = self.body_rect();
        if let Body::Folder(folder) = &mut self.body {
            let frame = (pixmap, labels, palette);
            folder.render(
                frame,
                (body, pointer, &mut hits),
                self.focused,
                Action::Folder,
            );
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
            Body::Folder(_) | Body::Other(_) => false,
        };
        moved || lit
    }

    fn on_scroll(&mut self, x: i32, y: i32, delta: (f32, f32), smooth: bool) -> bool {
        let body = self.body_rect();
        let smooth = smooth && !self.link.reduced_motion();
        match &mut self.body {
            Body::Image(image) => image.on_scroll(x, y, delta, self.modifiers & CONTROL != 0),
            Body::Text(view) => view.on_scroll(x, y, delta, smooth),
            Body::Folder(folder) => folder.on_scroll(body, delta.1, smooth),
            Body::Other(_) => false,
        }
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        if !pressed {
            return false;
        }
        let body = self.body_rect();
        let reduced = self.link.reduced_motion();
        let taken = match &mut self.body {
            Body::Image(image) => image.key(key, modifiers),
            Body::Text(view) => view.on_key(key, modifiers),
            Body::Folder(folder) => {
                let taken = folder.key(body, key, modifiers);
                if taken && reduced {
                    folder.finish_animations();
                }
                taken
            }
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
        self.focused = focused;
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
        let body = self.body_rect();
        if let Body::Folder(folder) = &mut self.body {
            folder.clamp_scroll(body);
        }
    }

    fn on_configure(&mut self) -> bool {
        let changed = self.link.refresh();
        if self.link.reduced_motion() {
            self.finish_animations();
        }
        changed
    }

    fn cursor(&self) -> &'static str {
        match self.targets.hovered() {
            // A row is pointed at as Files' are.
            Some(Action::Folder(Pick::Row(_))) => return "default",
            Some(_) => return "pointer",
            None => {}
        }
        match &self.body {
            Body::Image(image) => image.cursor(),
            Body::Text(view) => view.cursor(self.targets.pointer()),
            Body::Folder(_) | Body::Other(_) => None,
        }
        .unwrap_or("default")
    }

    fn animating(&self) -> bool {
        match &self.body {
            Body::Text(view) => view.animating(),
            Body::Folder(folder) => folder.animating(),
            Body::Image(_) | Body::Other(_) => false,
        }
    }

    fn finish_animations(&mut self) {
        match &mut self.body {
            Body::Text(view) => view.finish_animations(),
            Body::Folder(folder) => folder.finish_animations(),
            Body::Image(_) | Body::Other(_) => {}
        }
    }

    fn watch_fds(&self) -> Vec<BorrowedFd<'_>> {
        let counting = match &self.body {
            Body::Folder(folder) => folder.wake_fds(),
            _ => Vec::new(),
        };
        self.socket
            .iter()
            .map(Listener::fd)
            .chain(counting)
            .collect()
    }

    fn on_watch(&mut self) -> bool {
        let counted = match &mut self.body {
            Body::Folder(folder) => folder.on_counted(),
            _ => false,
        };
        let asked = self.socket.as_ref().and_then(Listener::drain);
        let answered = asked.is_some_and(|(ask, path)| self.answer(ask, path));
        counted || answered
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
