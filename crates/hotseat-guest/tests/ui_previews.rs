//! The desktop, Settings, Files and the built-in viewers, editor and
//! monitor drawn in light and dark. With
//! `HOTSEAT_RENDER_PREVIEWS_DIR` set, each is also written there as a PNG
//! for review; `HOTSEAT_PREVIEW_FONT` names a font file to draw them with
//! instead of the system's.
#![cfg(test)]
#![cfg(unix)]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use hotseat_guest::apps::AppEntry;
use hotseat_guest::archive::Progress;
use hotseat_guest::damage::Rect;
use hotseat_guest::editor_app::{self, TextEditor};
use hotseat_guest::extract_app::{self, Extractor};
use hotseat_guest::files_app::{self, FilesView, Properties};
use hotseat_guest::image_app::{self, ImageViewer};
use hotseat_guest::install_app::package::{InstallAction, Package, parse_package_info};
use hotseat_guest::install_app::{self, Installer};
use hotseat_guest::mime::MimeApps;
use hotseat_guest::monitor_app::system::{CpuTimes, Process, Sample, SystemSource, Usage};
use hotseat_guest::monitor_app::{self, ActivityMonitor};
use hotseat_guest::preview_app::{self, QuickLook};
use hotseat_guest::settings::{Section, SettingsView, WINDOW_SIZE};
use hotseat_guest::shell::desktop::DesktopLayout;
use hotseat_guest::shell::wm::{
    ContextMenu, MenuCommand, MenuLine, SystemLoad, Task, ToastKind, WindowId,
};
use hotseat_guest::shell::{
    DesktopItem, DesktopKind, ShellRenderer, ShellStyle, TextRenderer, WindowManager,
};
use hotseat_guest::shell_ipc::ShellInfo;
use hotseat_guest::ui::draw::LabelCache;
use hotseat_guest::ui::icons::{self, AppIcon, Glyph};
use hotseat_guest::ui::shell_link::ShellLink;
use hotseat_guest::ui::window::{AppView, PointerEvent};
use hotseat_proto::{ColorScheme, InputEvent, MouseButton, SeatMode, Theme, Viewport};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, PixmapPaint, Point,
    SpreadMode, Transform,
};

/// The font the previews are drawn with.
fn text() -> TextRenderer {
    std::env::var_os("HOTSEAT_PREVIEW_FONT").map_or_else(
        || TextRenderer::new(None),
        |path| {
            let bytes = std::fs::read(path).expect("reads the preview font");
            TextRenderer::from_font_bytes(bytes).expect("a font file")
        },
    )
}

fn info(scheme: ColorScheme) -> ShellInfo {
    ShellInfo {
        theme: Theme::Mode(scheme),
        scheme,
        locked: hotseat_guest::shell::LockedTheme::default(),
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir: PathBuf::from("/home/seat"),
        apps_count: 4,
        browser: String::new(),
        version: "0.0.0".to_owned(),
    }
}

/// Settings as its window shows it: its sidebar transparent, for the
/// shell's glass to show through.
fn settings(scheme: ColorScheme, section: Section, width: u32, height: u32) -> Pixmap {
    let mut view = SettingsView::new(info(scheme), "seat".to_owned());
    view.show(section);
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    view.on_resize(width, height);
    view.render(&mut pixmap, &mut labels, width, height);
    pixmap
}

/// Settings on its own, over the scheme's base surface.
fn settings_alone(scheme: ColorScheme, section: Section) -> Pixmap {
    let (width, height) = WINDOW_SIZE;
    alone(scheme, &settings(scheme, section, width, height))
}

/// An app's window `app` on its own, over the scheme's base surface, as
/// its sidebar shows without the shell's glass.
fn alone(scheme: ColorScheme, app: &Pixmap) -> Pixmap {
    let (width, height) = (app.width(), app.height());
    let surface = ShellStyle::resolve(&Theme::Mode(scheme)).palette.surface;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    pixmap.fill(Color::from_rgba8(
        surface.red(),
        surface.green(),
        surface.blue(),
        surface.alpha(),
    ));
    pixmap.draw_pixmap(
        0,
        0,
        app.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    pixmap
}

fn app(id: &str, name: &str, comment: &str) -> AppEntry {
    AppEntry {
        id: id.to_owned(),
        name: name.to_owned(),
        comment: Some(comment.to_owned()),
        program: id.into(),
        args: Vec::new(),
        is_browser: id == "chromium",
        icon: (id == "chromium").then(browser_icon),
        icon_name: None,
        ..AppEntry::default()
    }
}

/// An app that opens files of `types`, drawn with its initial on a tile.
fn handler(id: &str, name: &str, comment: &str, types: &[&str]) -> AppEntry {
    AppEntry {
        mime_types: types.iter().map(|&mime| mime.to_owned()).collect(),
        ..app(id, name, comment)
    }
}

/// A stand-in for the browser's own icon as its package installs it: a
/// PNG, decoded as the Start menu decodes one.
fn browser_icon() -> Arc<Pixmap> {
    let mut icon = Pixmap::new(64, 64).expect("pixmap");
    let mut fill = |path: Option<tiny_skia::Path>, (r, g, b): (u8, u8, u8)| {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(r, g, b, 255));
        paint.anti_alias = true;
        let path = path.expect("a path");
        icon.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    };
    for (start, color) in [
        (-150.0_f32, (0xDB, 0x44, 0x37)),
        (-30.0, (0x0F, 0x9D, 0x58)),
        (90.0, (0xF4, 0xB4, 0x00)),
    ] {
        let mut sector = PathBuilder::new();
        sector.move_to(32.0, 32.0);
        for step in 0_u8..=40 {
            let angle = (start + 120.0 * f32::from(step) / 40.0).to_radians();
            sector.line_to(32.0 + 30.0 * angle.cos(), 32.0 + 30.0 * angle.sin());
        }
        sector.close();
        fill(sector.finish(), color);
    }
    fill(
        PathBuilder::from_circle(32.0, 32.0, 13.5),
        (0xFF, 0xFF, 0xFF),
    );
    fill(
        PathBuilder::from_circle(32.0, 32.0, 10.5),
        (0x1A, 0x73, 0xE8),
    );
    let png = icon.encode_png().expect("encodes");
    Arc::new(Pixmap::decode_png(&png).expect("decodes"))
}

/// What the Start menu shows over the desktop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Closed,
    Open,
    /// Open, with a search typed.
    Searching(&'static str),
}

/// Windows opened besides the usual four, crowding the taskbar.
const CROWD: [(&str, &str); 6] = [
    ("main.rs - Code", "code"),
    ("Untitled - Canvas", "canvas"),
    ("Budget.ods - Calc", "calc"),
    ("Notes.odt - Writer", "writer"),
    ("Inbox - Mail", "mail"),
    ("Photos", "photos"),
];

/// The desktop on its Mist wallpaper with a browser, Files, a terminal,
/// the `extra` windows and Settings open, and the Start menu as `start`
/// says.
fn desktop(scheme: ColorScheme, start: Start, extra: &[(&str, &str)]) -> Pixmap {
    let (width, height) = (1440, 900);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Agent);
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    wm.set_apps(vec![
        app("chromium", "Chromium Web Browser", "Browse the web"),
        app("hotseat-files", "Files", "Your files folder"),
        app(
            "hotseat-settings",
            "Settings",
            "Appearance, taskbar and windows",
        ),
        app("foot", "Terminal", "A command line"),
        app("gimp", "GIMP", "Edit images"),
        app("org.inkscape.Inkscape", "Inkscape", "Draw vector graphics"),
    ]);
    let usual = [
        ("New Tab - Chromium", "chromium"),
        ("Files", "hotseat-files"),
        ("seat@hotseat: ~", "foot"),
    ];
    for &(title, app_id) in usual.iter().chain(extra) {
        let id = wm.add_window(title);
        wm.set_app_id(id, app_id);
    }
    let id = wm.add_window("Settings");
    wm.set_app_id(id, "hotseat-settings");
    let client = wm.client_rect(wm.window(id).expect("window"));
    let side = |pixels: i32| u32::try_from(pixels).expect("on screen");
    let app = settings(
        scheme,
        Section::Appearance,
        side(client.width()),
        side(client.height()),
    );
    wm.commit_client_buffer(id, app, &[]);
    if start != Start::Closed {
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        let x = u16::try_from(launcher.x() + 8).expect("x");
        let y = u16::try_from(launcher.y() + 8).expect("y");
        let button = MouseButton::Left;
        wm.handle_input(&InputEvent::PointerDown { x, y, button }, Instant::now());
        wm.handle_input(&InputEvent::PointerUp { x, y, button }, Instant::now());
        assert!(wm.launcher_menu().is_some(), "the Start menu is open");
    }
    if let Start::Searching(query) = start {
        for typed in query.chars() {
            let (keysym, code) = (u32::from(typed), "KeyQ".to_owned());
            wm.handle_input(&InputEvent::KeyDown { keysym, code }, Instant::now());
        }
        assert!(wm.launcher_matches().next().is_some(), "{query} matches");
    }
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.render(&wm, &[Rect::new_clamped(0, 0, width.into(), height.into())]);
    renderer.frame().clone()
}

/// Linux input codes and modifier bits the Files previews press.
const KEY_F: u32 = 33;
const KEY_A: u32 = 30;
const KEY_R: u32 = 19;
const KEY_F2: u32 = 60;
const KEY_L: u32 = 38;
const KEY_ENTER: u32 = 28;
const CONTROL: u32 = 1 << 2;
const ALT: u32 = 1 << 3;

/// A home whose files folder looks like a person's: two folders, a file
/// of each kind, of real sizes and ages, and a shortcut to an app, shown
/// as the app. Removed when dropped.
struct SampleHome(PathBuf);

impl SampleHome {
    fn new() -> Self {
        let home =
            std::env::temp_dir().join(format!("hotseat-files-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let files = home.join("Documents");
        let minutes = |count: u64| Duration::from_secs(60 * count);
        for (folder, age) in [
            ("Reports", minutes(2 * 24 * 60)),
            ("Exports", minutes(5 * 60)),
        ] {
            std::fs::create_dir_all(files.join(folder)).expect("folder");
            age_of(&files.join(folder), age);
        }
        for (name, bytes, age) in [
            ("dashboard.png", 248_312, minutes(5)),
            ("Q4-Summary.pdf", 1_412_096, minutes(3 * 24 * 60)),
            ("deploy.rs", 4_210, minutes(42)),
            ("backup.tar.gz", 48_210_944, minutes(40 * 24 * 60)),
            ("notes.md", 1_187, Duration::ZERO),
        ] {
            let path = files.join(name);
            File::create(&path)
                .and_then(|file| file.set_len(bytes))
                .expect("file");
            age_of(&path, age);
        }
        let shortcut = files.join("text-editor.desktop");
        std::fs::write(
            &shortcut,
            "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=gnome-text-editor\n",
        )
        .expect("shortcut");
        age_of(&shortcut, minutes(7 * 24 * 60));
        Self(home)
    }

    fn info(&self, scheme: ColorScheme) -> ShellInfo {
        ShellInfo {
            files_dir: self.0.clone(),
            ..info(scheme)
        }
    }
}

impl SampleHome {
    /// The home skeleton beside it, holding the folders every home keeps.
    fn skeleton(&self) -> PathBuf {
        let skel = self.0.with_extension("skel");
        for folder in ["Desktop", "Documents", "Downloads"] {
            std::fs::create_dir_all(skel.join(folder)).expect("skeleton");
        }
        skel
    }
}

impl Drop for SampleHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.with_extension("skel"));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Sets when `path` last changed to `age` ago.
fn age_of(path: &Path, age: Duration) {
    File::open(path)
        .and_then(|file| file.set_modified(SystemTime::now() - age))
        .expect("sets the time");
}

/// What the Files previews show.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FilesScene {
    /// The folder, with an image selected.
    Folder,
    /// A search typed, filtering the rows.
    Search,
    /// A file's context menu, with Copy lit.
    Menu,
    /// A file being renamed in place.
    Rename,
    /// The path bar edited after Ctrl+L.
    Path,
    /// An image's Properties card, after Alt+Enter.
    Properties,
    /// A marquee dragged over the rows from below them.
    Marquee,
    /// Two files carried over a folder, which is lit, with the pill
    /// counting them.
    Drag,
}

/// Files as its window shows it at `size`, in `scene`.
fn files(
    home: &SampleHome,
    scheme: ColorScheme,
    scene: FilesScene,
    (width, height): (u32, u32),
) -> Pixmap {
    let mut view =
        FilesView::new(home.info(scheme), home.0.clone()).with_home_skeleton(&home.skeleton());
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    let mut draw = |view: &mut FilesView| {
        view.on_resize(width, height);
        view.render(&mut pixmap, &mut labels, width, height);
    };
    view.on_focus(true);
    draw(&mut view);
    // Sorted folders first: Exports, Reports, backup.tar.gz,
    // dashboard.png, deploy.rs, notes.md, Q4-Summary.pdf, Text Editor, a
    // row of 36 pixels each from 84.
    let row = |index: i32| (420, 84 + 36 * index + 18);
    let press = |view: &mut FilesView, (x, y): (i32, i32)| {
        view.on_pointer(PointerEvent::Motion { x, y });
        view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        view.on_pointer(PointerEvent::Release { x, y });
    };
    let key = |view: &mut FilesView, key: u32, modifiers: u32| {
        view.on_key(key, true, modifiers);
        view.on_key(key, false, modifiers);
    };
    match scene {
        FilesScene::Folder => press(&mut view, row(3)),
        FilesScene::Search => {
            key(&mut view, KEY_F, CONTROL);
            key(&mut view, KEY_A, 0);
            key(&mut view, KEY_R, 0);
            draw(&mut view);
            press(&mut view, row(1));
        }
        FilesScene::Menu => {
            let (x, y) = row(3);
            view.on_pointer(PointerEvent::Menu { x, y });
            draw(&mut view);
            // Over Copy, the menu's fourth item of 32 pixels after its
            // padding of 4 and a divider of 9.
            view.on_pointer(PointerEvent::Motion {
                x: x + 40,
                y: y + 4 + 32 * 3 + 9 + 16,
            });
        }
        FilesScene::Rename => {
            press(&mut view, row(4));
            key(&mut view, KEY_F2, 0);
        }
        FilesScene::Path => key(&mut view, KEY_L, CONTROL),
        FilesScene::Properties => {
            press(&mut view, row(3));
            key(&mut view, KEY_ENTER, ALT);
        }
        FilesScene::Marquee => {
            let (x, y) = (640, 500);
            view.on_pointer(PointerEvent::Motion { x, y });
            view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
            for (x, y) in [(560, 420), (300, row(4).1)] {
                view.on_pointer(PointerEvent::Motion { x, y });
            }
        }
        FilesScene::Drag => {
            press(&mut view, row(3));
            let (x, y) = row(4);
            view.on_pointer(PointerEvent::Motion { x, y });
            view.on_pointer(PointerEvent::Press {
                x,
                y,
                modifiers: CONTROL,
            });
            view.on_pointer(PointerEvent::Release { x, y });
            view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
            let (x, y) = row(0);
            for x in [x + 20, x + 40] {
                view.on_pointer(PointerEvent::Motion { x, y });
            }
        }
    }
    if !matches!(
        scene,
        FilesScene::Menu | FilesScene::Marquee | FilesScene::Drag
    ) {
        view.on_pointer(PointerEvent::Leave);
    }
    view.finish_animations();
    draw(&mut view);
    pixmap
}

/// The desktop on its Mist wallpaper, 1280 by 800, with a browser and a
/// terminal open behind Files, focused on top.
fn desktop_files(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Agent);
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    for (title, app_id) in [
        ("New Tab - Chromium", "chromium"),
        ("seat@hotseat: ~", "foot"),
    ] {
        let id = wm.add_window(title);
        wm.set_app_id(id, app_id);
    }
    let id = wm.add_window("Files");
    wm.set_app_id(id, "hotseat-files");
    let (app_width, app_height) = files_app::WINDOW_SIZE;
    let side = |pixels: u32| i32::try_from(pixels).expect("fits");
    wm.request_client_size(id, side(app_width), side(app_height));
    let client = wm.client_rect(wm.window(id).expect("window"));
    let side = |pixels: i32| u32::try_from(pixels).expect("on screen");
    let app = files(
        home,
        scheme,
        FilesScene::Folder,
        (side(client.width()), side(client.height())),
    );
    wm.commit_client_buffer(id, app, &[]);
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.render(&wm, &[Rect::new_clamped(0, 0, width.into(), height.into())]);
    renderer.frame().clone()
}

/// The desktop, 1280 by 800, with the full Trash first, then folders, app
/// shortcuts and files of each kind on it, each a page showing its default app's icon or, when
/// only the browser opens it, its kind's glyph; the summary PDF
/// right-clicked for its menu with the pointer on `Open with`, its
/// submenu of the apps that open it beside it; and a browser open on the
/// right half.
fn desktop_icons(scheme: ColorScheme) -> Pixmap {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Human);
    wm.measure_menus_with(text());
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    wm.set_apps(vec![
        app("chromium", "Chromium Web Browser", "Browse the web"),
        handler(
            "text-editor",
            "Text Editor",
            "Edit text files",
            &["text/plain", "text/markdown"],
        ),
        handler(
            "document-viewer",
            "Document Viewer",
            "Read documents",
            &["application/pdf"],
        ),
        handler("gimp", "GIMP", "Edit images", &["image/png", "image/jpeg"]),
        handler("image-viewer", "Image Viewer", "View images", &["image/*"]),
        handler(
            "markdown-viewer",
            "Markdown Viewer",
            "Read Markdown",
            &["text/markdown"],
        ),
    ]);
    wm.set_mime_apps(MimeApps::parse(
        "[Default Applications]\ntext/markdown=text-editor.desktop\n",
    ));
    let item = |name: &str, kind: DesktopKind| DesktopItem::new(name, kind);
    let shortcut = |id: &str, name: &str, comment: &str| {
        DesktopKind::Shortcut(Box::new(app(id, name, comment)))
    };
    wm.set_desktop(
        PathBuf::from("/home/seat/Desktop"),
        vec![
            DesktopItem::trash(true),
            item("Projects", DesktopKind::Folder),
            item("Screenshots", DesktopKind::Folder),
            item(
                "chromium.desktop",
                shortcut("chromium", "Chromium", "Browse the web"),
            ),
            item(
                "foot.desktop",
                shortcut("foot", "Terminal", "A command line"),
            ),
            item("backup.zip", DesktopKind::File(Glyph::Archive)),
            item("dashboard.png", DesktopKind::File(Glyph::Image)),
            item("deploy.rs", DesktopKind::File(Glyph::Code)),
            item("notes.md", DesktopKind::File(Glyph::Text)),
            item(
                "Q4 Summary for the board meeting.pdf",
                DesktopKind::File(Glyph::Pdf),
            ),
        ],
    );
    let id = wm.add_window("New Tab - Chromium");
    wm.set_app_id(id, "chromium");
    // Meta and the right arrow snap it to the right half.
    for code in ["MetaLeft", "ArrowRight"] {
        let (code, keysym) = (code.to_owned(), 0);
        wm.handle_input(&InputEvent::KeyDown { keysym, code }, Instant::now());
    }
    for code in ["ArrowRight", "MetaLeft"] {
        let (code, keysym) = (code.to_owned(), 0);
        wm.handle_input(&InputEvent::KeyUp { keysym, code }, Instant::now());
    }
    for index in [6, 7, 8, 9] {
        assert!(
            wm.desktop_handler_icon(index).is_some(),
            "file {index} shows its app"
        );
    }
    assert!(
        wm.desktop_handler_icon(5).is_none(),
        "nothing but the browser opens it"
    );
    let point = |wm: &mut WindowManager, rect: Rect| {
        let x = u16::try_from(rect.x() + rect.width() / 2).expect("x");
        let y = u16::try_from(rect.y() + rect.height() / 2).expect("y");
        wm.handle_input(&InputEvent::PointerMove { x, y }, Instant::now());
        (x, y)
    };
    let summary = wm.desktop_tile(9).expect("the summary");
    let (x, y) = point(&mut wm, summary);
    let button = MouseButton::Right;
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, Instant::now());
    wm.handle_input(&InputEvent::PointerUp { x, y, button }, Instant::now());
    // The pointer rests on `Open with`, its submenu open beside it.
    let open_with = wm
        .context_menu()
        .and_then(|menu| {
            let index = menu
                .lines
                .iter()
                .position(|line| *line == MenuLine::Item(MenuCommand::OpenWith))?;
            menu.item(index)
        })
        .expect("the file's menu is open, with Open with");
    point(&mut wm, open_with);
    let menu = wm.context_menu().expect("still open");
    let submenu = menu.submenu().expect("the submenu is open");
    assert!(submenu.x() > menu.rect.x(), "beside the menu, on its right");
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.render(&wm, &[Rect::new_clamped(0, 0, width.into(), height.into())]);
    renderer.frame().clone()
}

/// The desktop, 1280 by 800, with two icons selected, a shortcut among
/// them, carried over a free cell: they draw faded where they were, the
/// cell shows where they would land, and the ghost under the pointer
/// counts them.
fn desktop_drag(scheme: ColorScheme) -> Pixmap {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Human);
    wm.measure_menus_with(text());
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    let item = |name: &str, kind: DesktopKind| DesktopItem::new(name, kind);
    wm.set_desktop(
        PathBuf::from("/home/seat/Desktop"),
        vec![
            DesktopItem::trash(false),
            item("Projects", DesktopKind::Folder),
            item(
                "chromium.desktop",
                DesktopKind::Shortcut(Box::new(app("chromium", "Chromium", "Browse the web"))),
            ),
            item("notes.md", DesktopKind::File(Glyph::Text)),
        ],
    );
    let now = Instant::now();
    let at = |index: usize, wm: &WindowManager| {
        let tile = wm.desktop_tile(index).expect("a tile");
        let x = u16::try_from(tile.x() + tile.width() / 2).expect("x");
        let y = u16::try_from(tile.y() + 24).expect("y");
        (x, y)
    };
    let button = MouseButton::Left;
    let (x, y) = at(2, &wm);
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, now);
    wm.handle_input(&InputEvent::PointerUp { x, y, button }, now);
    let ctrl = || "ControlLeft".to_owned();
    wm.handle_input(
        &InputEvent::KeyDown {
            keysym: 0,
            code: ctrl(),
        },
        now,
    );
    let (x, y) = at(3, &wm);
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, now);
    wm.handle_input(&InputEvent::PointerUp { x, y, button }, now);
    wm.handle_input(
        &InputEvent::KeyUp {
            keysym: 0,
            code: ctrl(),
        },
        now,
    );
    let (x, y) = at(2, &wm);
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, now);
    for (x, y) in [(x + 60, y + 20), (x + 230, y + 12)] {
        wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    }
    assert_eq!(wm.drag_ghost().expect("carried").count, 2);
    assert!(wm.desktop_drop_mark().is_some(), "a free cell");
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.render(&wm, &[Rect::new_clamped(0, 0, width.into(), height.into())]);
    renderer.frame().clone()
}

/// The apps of the taskbar previews, three of them pinned with Chromium
/// open, which its window's button stands for.
fn taskbar_desk(scheme: ColorScheme) -> WindowManager {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Human);
    wm.measure_menus_with(text());
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    wm.set_apps(vec![
        app("chromium", "Chromium Web Browser", "Browse the web"),
        app("hotseat-files", "Files", "Your files folder"),
        app("foot", "Terminal", "A command line"),
        app("gimp", "GIMP", "Edit images"),
        app("org.inkscape.Inkscape", "Inkscape", "Draw vector graphics"),
    ]);
    wm.set_desktop(
        PathBuf::from("/home/seat/Desktop"),
        vec![DesktopItem::trash(false)],
    );
    wm.set_desktop_layout(DesktopLayout {
        slots: std::collections::BTreeMap::new(),
        pinned_apps: ["chromium", "foot", "gimp", "org.inkscape.Inkscape"]
            .map(str::to_owned)
            .to_vec(),
    });
    for (title, app_id) in [
        ("New Tab - Chromium", "chromium"),
        ("Q4 report - Files", "hotseat-files"),
    ] {
        let id = wm.add_window(title);
        wm.set_app_id(id, app_id);
    }
    wm
}

/// Draws the whole of `wm`'s screen.
fn render_all(wm: &WindowManager) -> Pixmap {
    let (width, height) = (1280, 800);
    let mut renderer = ShellRenderer::with_text(wm, text()).expect("renderer");
    renderer.render(wm, &[Rect::new_clamped(0, 0, width, height)]);
    renderer.frame().clone()
}

/// Clicks `button` at the middle of `rect`.
fn click(wm: &mut WindowManager, rect: Rect, button: MouseButton, now: Instant) {
    let x = u16::try_from(rect.x() + rect.width() / 2).expect("x");
    let y = u16::try_from(rect.y() + rect.height() / 2).expect("y");
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, now);
    wm.handle_input(&InputEvent::PointerUp { x, y, button }, now);
}

/// The taskbar with pinned apps beside the windows' buttons, the Files
/// button right-clicked for its menu.
fn taskbar_window_menu(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let layout = wm.taskbar_layout().expect("taskbar");
    assert_eq!(
        layout.pinned.len(),
        4,
        "Chromium's window under its pinned button"
    );
    let (_, files) = *layout.pills.last().expect("the Files button");
    click(&mut wm, files, MouseButton::Right, Instant::now());
    assert!(wm.context_menu().is_some(), "the button's menu is open");
    wm.finish_animations();
    render_all(&wm)
}

/// The taskbar's buttons side by side at 2x, cut to them: Chromium pinned
/// and focused in its one window, Terminal pinned with two windows, GIMP
/// pinned with one it doesn't focus, Inkscape pinned and not running, and
/// Files running unpinned, all the same gap apart.
fn taskbar_tasks(scheme: ColorScheme) -> Pixmap {
    const SCALE: i32 = 2;
    let mut wm = taskbar_desk(scheme);
    for (title, app_id) in [
        ("~ - Terminal", "foot"),
        ("~/src - Terminal", "foot"),
        ("Untitled - GIMP", "gimp"),
    ] {
        let id = wm.add_window(title);
        wm.set_app_id(id, app_id);
    }
    let chromium = wm.task_windows(Task::Pinned(0));
    assert!(wm.focus_window(chromium[0]), "Chromium's window focused");
    assert_eq!(wm.task_windows(Task::Pinned(1)).len(), 2, "two terminals");
    assert_eq!(wm.task_windows(Task::Pinned(3)), Vec::new(), "Inkscape");
    let layout = wm.taskbar_layout().expect("taskbar");
    assert_eq!((layout.pinned.len(), layout.pills.len()), (4, 1));
    let (_, first) = layout.pinned[0];
    let (_, last) = layout.pills[0];
    wm.finish_animations();
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.set_scale(SCALE);
    renderer.render(&wm, &[Rect::new_clamped(0, 0, 1280, 800)]);
    let bar = wm.taskbar_bar().expect("the taskbar");
    let margin = 24;
    let strip = tiny_skia::IntRect::from_xywh(
        (first.x() - margin) * SCALE,
        bar.y() * SCALE,
        u32::try_from((last.right() - first.x() + 2 * margin) * SCALE).expect("width"),
        u32::try_from(bar.height() * SCALE).expect("height"),
    )
    .expect("a strip");
    renderer.frame().clone_rect(strip).expect("on the screen")
}

/// The empty taskbar right-clicked, the pointer on `Taskbar position`
/// with its submenu open.
fn taskbar_menu(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let layout = wm.taskbar_layout().expect("taskbar");
    let (_, last) = *layout.pills.last().expect("a button");
    let empty = Rect::new_clamped(last.right() + 120, last.y(), 8, last.height());
    click(&mut wm, empty, MouseButton::Right, Instant::now());
    let position = wm
        .context_menu()
        .and_then(|menu| {
            let index = menu
                .lines
                .iter()
                .position(|line| *line == MenuLine::Item(MenuCommand::TaskbarPosition))?;
            menu.item(index)
        })
        .expect("the taskbar's menu is open, with Taskbar position");
    let x = u16::try_from(position.x() + position.width() / 2).expect("x");
    let y = u16::try_from(position.y() + position.height() / 2).expect("y");
    wm.handle_input(&InputEvent::PointerMove { x, y }, Instant::now());
    assert!(
        wm.context_menu().and_then(ContextMenu::submenu).is_some(),
        "Bottom and Top beside it"
    );
    wm.finish_animations();
    render_all(&wm)
}

/// A pinned app's name in its tooltip, and a toast saying an app was
/// pinned.
fn taskbar_tooltip_toast(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let now = Instant::now();
    let layout = wm.taskbar_layout().expect("taskbar");
    let &(_, gimp) = layout.pinned.get(2).expect("GIMP's icon");
    let x = u16::try_from(gimp.x() + gimp.width() / 2).expect("x");
    let y = u16::try_from(gimp.y() + gimp.height() / 2).expect("y");
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.show_toast(ToastKind::Done, "Pinned GIMP", now);
    wm.tick(now + Duration::from_millis(500));
    wm.finish_animations();
    assert_eq!(wm.tooltip().map(|(text, _)| text), Some("GIMP"));
    assert!(wm.drawn_toast().is_some_and(|(_, _, shown)| shown >= 1.0));
    render_all(&wm)
}

/// A file's Properties card over the desktop.
fn desktop_properties(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    wm.show_desktop_properties(Properties {
        name: "Q4 Summary.pdf".to_owned(),
        kind: "PDF document".to_owned(),
        location: "/home/seat/Desktop".to_owned(),
        size: "1.4 MB".to_owned(),
        modified: "8 Dec 2026, 16:20".to_owned(),
        permissions: "rw-r--r--".to_owned(),
    });
    render_all(&wm)
}

/// The taskbar with Hotseat's own apps pinned, and the Start menu open on
/// them, each on its own icon.
fn start_menu_icons(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    wm.set_apps(vec![
        app("hotseat-files", "Files", "Your files folder"),
        app("hotseat-image", "Image Viewer", "View pictures"),
        app("hotseat-editor", "Text Editor", "Edit text and code"),
        app(
            "hotseat-monitor",
            "Activity Monitor",
            "CPU, memory and apps",
        ),
        app("hotseat-settings", "Settings", "Appearance and system"),
        app("foot", "Terminal", "A command line"),
        app("chromium", "Chromium Web Browser", "Browse the web"),
    ]);
    wm.set_desktop_layout(DesktopLayout {
        slots: std::collections::BTreeMap::new(),
        pinned_apps: [
            "hotseat-image",
            "hotseat-editor",
            "hotseat-monitor",
            "hotseat-settings",
            "foot",
        ]
        .map(str::to_owned)
        .to_vec(),
    });
    let launcher = wm.taskbar_layout().expect("taskbar").launcher;
    click(&mut wm, launcher, MouseButton::Left, Instant::now());
    assert!(wm.launcher_menu().is_some(), "the Start menu is open");
    wm.finish_animations();
    render_all(&wm)
}

/// Opens a window titled `title` of `app_id` showing `app`, sized to
/// it, its titlebar dragged so its frame's top-left corner is at `at`.
fn open_window(
    wm: &mut WindowManager,
    (title, app_id): (&str, &str),
    app: Pixmap,
    at: (i32, i32),
) -> WindowId {
    let id = wm.add_window(title);
    wm.set_app_id(id, app_id);
    let side = |pixels: u32| i32::try_from(pixels).expect("on screen");
    wm.request_client_size(id, side(app.width()), side(app.height()));
    wm.commit_client_buffer(id, app, &[]);
    let rect = wm.window(id).expect("window").rect();
    let point = |x: i32, y: i32| {
        (
            u16::try_from(x + 160).expect("x"),
            u16::try_from(y + 14).expect("y"),
        )
    };
    let now = Instant::now();
    let (x, y) = point(rect.x(), rect.y());
    let button = MouseButton::Left;
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.handle_input(&InputEvent::PointerDown { x, y, button }, now);
    let (x, y) = point(at.0, at.1);
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.handle_input(&InputEvent::PointerUp { x, y, button }, now);
    id
}

/// A desk at work: Files pinned with two windows open, under one button,
/// and the Text Editor, the Image Viewer, which has the focus, and
/// Activity Monitor open beside the pinned apps, each showing its app.
fn busy_desk(scheme: ColorScheme, samples: &Samples, home: &SampleHome) -> WindowManager {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Human);
    wm.measure_menus_with(text());
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    wm.set_apps(vec![
        app("chromium", "Chromium Web Browser", "Browse the web"),
        app("hotseat-files", "Files", "Your files folder"),
        app("hotseat-editor", "Text Editor", "Edit text and code"),
        app("hotseat-image", "Image Viewer", "View pictures"),
        app(
            "hotseat-monitor",
            "Activity Monitor",
            "CPU, memory and apps",
        ),
        app("foot", "Terminal", "A command line"),
        app("gimp", "GIMP", "Edit images"),
    ]);
    wm.set_desktop(
        PathBuf::from("/home/seat/Desktop"),
        vec![DesktopItem::trash(true)],
    );
    wm.set_desktop_layout(DesktopLayout {
        slots: std::collections::BTreeMap::new(),
        pinned_apps: ["chromium", "hotseat-files", "foot", "gimp"]
            .map(str::to_owned)
            .to_vec(),
    });
    let folder = files(home, scheme, FilesScene::Folder, files_app::WINDOW_SIZE);
    open_window(
        &mut wm,
        ("Q4 report - Files", "hotseat-files"),
        folder,
        (40, 40),
    );
    let search = files(home, scheme, FilesScene::Search, files_app::WINDOW_SIZE);
    open_window(
        &mut wm,
        ("Pictures - Files", "hotseat-files"),
        search,
        (120, 90),
    );
    let editor = text_editor(samples, scheme);
    open_window(
        &mut wm,
        ("greet.rs - Text Editor", "hotseat-editor"),
        editor,
        (380, 60),
    );
    let monitor = activity_monitor(scheme);
    open_window(
        &mut wm,
        ("Activity Monitor", "hotseat-monitor"),
        monitor,
        (460, 150),
    );
    let viewer = image_viewer(samples, scheme);
    open_window(
        &mut wm,
        ("Lakeside.png - Image Viewer", "hotseat-image"),
        viewer,
        (300, 100),
    );
    wm
}

/// The Clarity taskbar: the pinned apps in their places, Files
/// running with two windows under its button, stacked, the running apps
/// after a gap, the focused one's mark wide in the accent; the pointer on
/// Files' button shows a live thumbnail of each of its windows, the first
/// under the pointer with its close button. The clock and Show desktop's
/// sliver at the far end.
fn taskbar_previews(scheme: ColorScheme) -> Pixmap {
    let (samples, home) = (Samples::new(), SampleHome::new());
    let mut wm = busy_desk(scheme, &samples, &home);
    let layout = wm.taskbar_layout().expect("taskbar");
    assert_eq!(layout.pinned.len(), 4);
    assert_eq!(layout.pills.len(), 3, "the running apps not pinned");
    assert_eq!(
        wm.task_windows(Task::Pinned(1)).len(),
        2,
        "Files' two windows"
    );
    let files = layout.task(Task::Pinned(1)).expect("Files' button");
    let now = Instant::now();
    let point = |rect: Rect| {
        (
            u16::try_from(rect.x() + rect.width() / 2).expect("x"),
            u16::try_from(rect.y() + rect.height() / 2).expect("y"),
        )
    };
    let (x, y) = point(files);
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.tick(now + Duration::from_millis(400));
    let preview = wm.task_preview_layout().expect("Files' preview is open");
    assert_eq!(preview.tiles.len(), 2);
    let (x, y) = point(preview.tiles[0].1);
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.finish_animations();
    render_all(&wm)
}

/// A toast of `kind` saying `text` over the desk at work.
fn toast(scheme: ColorScheme, kind: ToastKind, text: &str) -> Pixmap {
    let (samples, home) = (Samples::new(), SampleHome::new());
    let mut wm = busy_desk(scheme, &samples, &home);
    wm.show_toast(kind, text, Instant::now());
    wm.finish_animations();
    render_all(&wm)
}

/// `Alt+Tab` held over the desk at work: a large live preview of each
/// window.
fn switcher(scheme: ColorScheme) -> Pixmap {
    let (samples, home) = (Samples::new(), SampleHome::new());
    let mut wm = busy_desk(scheme, &samples, &home);
    let now = Instant::now();
    for code in ["AltLeft", "Tab"] {
        let code = code.to_owned();
        wm.handle_input(&InputEvent::KeyDown { keysym: 0, code }, now);
    }
    assert!(wm.switcher_layout().is_some(), "the switcher is open");
    wm.finish_animations();
    render_all(&wm)
}

/// Settings focused over the Image Viewer: its titlebar and transparent
/// sidebar are one calm Mica surface, the wallpaper tinted, with no seam
/// between them; the window under it doesn't show through.
fn mica_window(scheme: ColorScheme) -> Pixmap {
    let samples = Samples::new();
    let mut wm = taskbar_desk(scheme);
    let viewer = image_viewer(&samples, scheme);
    open_window(
        &mut wm,
        ("Lakeside.png - Image Viewer", "hotseat-image"),
        viewer,
        (60, 40),
    );
    let (width, height) = WINDOW_SIZE;
    let settings = settings(scheme, Section::Appearance, width, height);
    let id = open_window(
        &mut wm,
        ("Settings", "hotseat-settings"),
        settings,
        (300, 110),
    );
    assert_eq!(wm.focused(), Some(id));
    wm.finish_animations();
    render_all(&wm)
}

/// The Trash on the desktop, empty and full, at 128, 64, 48 and 32
/// pixels, and the Files sidebar's Trash glyph at 1x and 2x, on the
/// scheme's surface.
fn trash_icons(scheme: ColorScheme) -> Pixmap {
    let palette = ShellStyle::resolve(&Theme::Mode(scheme)).palette;
    let mut pixmap = Pixmap::new(480, 328).expect("pixmap");
    pixmap.fill(Color::from_rgba8(
        palette.surface.red(),
        palette.surface.green(),
        palette.surface.blue(),
        255,
    ));
    let mut labels = LabelCache::new(text());
    let dark = scheme == ColorScheme::Dark;
    for (row, full) in [false, true].into_iter().enumerate() {
        let top = 24 + 152 * i32::try_from(row).expect("row");
        let mut x = 24;
        for side in [128, 64, 48, 32] {
            let y = top + (128 - side) / 2;
            AppIcon::Trash { full }.draw(
                &mut pixmap,
                &mut labels,
                Rect::new_clamped(x, y, side, side),
                dark,
                Transform::identity(),
            );
            x += side + 24;
        }
    }
    icons::glyph(&mut pixmap, Glyph::Trash, (424, 88), palette.text, 1);
    icons::glyph(&mut pixmap, Glyph::Trash, (212, 120), palette.text, 2);
    pixmap
}

/// Quick Look on the landscape, floating over the windows in the middle
/// of the work area, with no button of its own on the taskbar.
fn quick_look_floating(samples: &Samples, scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let id = wm.add_window("Lakeside.png");
    wm.set_app_id(id, preview_app::APP_ID);
    let window = wm.window(id).expect("Quick Look");
    assert!(window.is_panel(), "floating");
    let client = wm.client_rect(window);
    let side = |pixels: i32| u32::try_from(pixels).expect("on screen");
    let (width, height) = (side(client.width()), side(client.height()));
    let mut look = QuickLook::new(
        ShellLink::offline(info(scheme)),
        samples.path("Lakeside.png"),
    );
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    look.on_resize(width, height);
    look.on_focus(true);
    look.render(&mut pixmap, &mut labels, width, height);
    wm.commit_client_buffer(id, pixmap, &[]);
    let pills = wm.taskbar_layout().expect("taskbar").pills;
    assert!(
        pills.iter().all(|&(pill, _)| pill != id),
        "no taskbar button"
    );
    wm.finish_animations();
    render_all(&wm)
}

/// The clock clicked: the Control Center open on this month, the volume
/// set to two thirds, the memory and processor in use at its foot, and
/// the pointer on its Screenshot button.
fn control_center(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let now = Instant::now();
    let clock = wm
        .taskbar_layout()
        .and_then(|layout| layout.clock)
        .expect("clock");
    click(&mut wm, clock, MouseButton::Left, now);
    let layout = wm
        .control_center_layout()
        .expect("the Control Center is open");
    wm.set_system_load(Some(SystemLoad { memory: 34, cpu: 4 }));
    let track = layout.volume.track;
    let at = Rect::new_clamped(
        track.x() + track.width() * 2 / 3,
        track.y(),
        1,
        track.height(),
    );
    click(&mut wm, at, MouseButton::Left, now);
    assert!((60..=70).contains(&wm.volume()), "about two thirds");
    let screenshot = layout.screenshot;
    let x = u16::try_from(screenshot.x() + screenshot.width() / 2).expect("x");
    let y = u16::try_from(screenshot.y() + screenshot.height() / 2).expect("y");
    wm.handle_input(&InputEvent::PointerMove { x, y }, now);
    wm.finish_animations();
    render_all(&wm)
}

/// `Ctrl+Shift+4`, then a drag selecting a region over the windows, its
/// size in the badge under it.
fn screenshot_region(scheme: ColorScheme) -> Pixmap {
    let mut wm = taskbar_desk(scheme);
    let now = Instant::now();
    let key = |wm: &mut WindowManager, code: &str, down: bool| {
        let code = code.to_owned();
        let event = if down {
            InputEvent::KeyDown { keysym: 0, code }
        } else {
            InputEvent::KeyUp { keysym: 0, code }
        };
        wm.handle_input(&event, now);
    };
    key(&mut wm, "ControlLeft", true);
    key(&mut wm, "ShiftLeft", true);
    key(&mut wm, "Digit4", true);
    assert!(wm.is_selecting_region());
    let button = MouseButton::Left;
    wm.handle_input(
        &InputEvent::PointerDown {
            x: 320,
            y: 180,
            button,
        },
        now,
    );
    wm.handle_input(&InputEvent::PointerMove { x: 960, y: 580 }, now);
    assert_eq!(wm.cursor(), "crosshair");
    wm.finish_animations();
    render_all(&wm)
}

/// What the built-in apps open in their previews: a landscape, a second
/// picture beside it, and a program. Removed when dropped.
struct Samples(PathBuf);

/// The program the editor and Quick Look show.
const PROGRAM: &str = "//! Greets whoever runs it.

use std::env;
use std::io::{self, Write};

/// The name to greet: the first argument, or the world.
fn name() -> String {
    env::args().nth(1).unwrap_or_else(|| \"world\".to_owned())
}

fn main() -> io::Result<()> {
    let name = name();
    writeln!(io::stdout(), \"Hello, {name}!\")
}
";

impl Samples {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("hotseat-app-previews-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("samples folder");
        std::fs::write(dir.join("Lakeside.png"), landscape(1280, 800)).expect("picture");
        std::fs::write(dir.join("Ridge.png"), landscape(640, 480)).expect("picture");
        std::fs::write(dir.join("greet.rs"), PROGRAM).expect("program");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Samples {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A PNG of a sky over hills and a lake, `width` by `height`.
fn landscape(width: u16, height: u16) -> Vec<u8> {
    let mut pixmap = Pixmap::new(width.into(), height.into()).expect("pixmap");
    let (w, h) = (f32::from(width), f32::from(height));
    let gradient = |stops: Vec<GradientStop>, from: f32, to: f32| Paint {
        shader: LinearGradient::new(
            Point::from_xy(0.0, from),
            Point::from_xy(0.0, to),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        )
        .expect("gradient"),
        anti_alias: true,
        ..Paint::default()
    };
    let stop =
        |at: f32, (r, g, b): (u8, u8, u8)| GradientStop::new(at, Color::from_rgba8(r, g, b, 255));
    let sky = gradient(
        vec![stop(0.0, (56, 104, 196)), stop(1.0, (250, 196, 140))],
        0.0,
        h * 0.6,
    );
    pixmap.fill_rect(
        tiny_skia::Rect::from_xywh(0.0, 0.0, w, h).expect("rect"),
        &sky,
        Transform::identity(),
        None,
    );
    let mut sun = Paint::default();
    sun.set_color_rgba8(255, 236, 190, 255);
    sun.anti_alias = true;
    if let Some(circle) = PathBuilder::from_circle(w * 0.7, h * 0.36, h * 0.08) {
        pixmap.fill_path(
            &circle,
            &sun,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    for (peaks, (r, g, b), base) in [
        (
            &[
                0.0, 0.42, 0.18, 0.3, 0.38, 0.52, 0.6, 0.34, 0.82, 0.46, 1.0, 0.4,
            ][..],
            (70, 92, 120),
            0.62,
        ),
        (
            &[0.0, 0.5, 0.25, 0.44, 0.55, 0.58, 0.8, 0.5, 1.0, 0.56][..],
            (44, 70, 74),
            0.66,
        ),
    ] {
        let mut hills = PathBuilder::new();
        hills.move_to(0.0, h * base);
        for pair in peaks.chunks(2) {
            hills.line_to(w * pair[0], h * pair[1]);
        }
        hills.line_to(w, h * base);
        hills.close();
        let mut paint = Paint::default();
        paint.set_color_rgba8(r, g, b, 255);
        paint.anti_alias = true;
        if let Some(hills) = hills.finish() {
            pixmap.fill_path(
                &hills,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    let lake = gradient(
        vec![stop(0.0, (96, 132, 176)), stop(1.0, (30, 52, 84))],
        h * 0.6,
        h,
    );
    pixmap.fill_rect(
        tiny_skia::Rect::from_xywh(0.0, h * 0.6, w, h * 0.4).expect("rect"),
        &lake,
        Transform::identity(),
        None,
    );
    pixmap.encode_png().expect("png")
}

/// A built-in app's window `view` drawn at `size`, over the scheme's base
/// surface.
fn app_window(scheme: ColorScheme, view: &mut impl AppView, (width, height): (u32, u32)) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    view.on_resize(width, height);
    view.on_focus(true);
    view.render(&mut pixmap, &mut labels, width, height);
    alone(scheme, &pixmap)
}

/// The Image Viewer on the landscape, second of the folder's two.
fn image_viewer(samples: &Samples, scheme: ColorScheme) -> Pixmap {
    let link = ShellLink::offline(info(scheme));
    let mut viewer = ImageViewer::new(link, &samples.path("Lakeside.png"));
    app_window(scheme, &mut viewer, image_app::WINDOW_SIZE)
}

/// The Text Editor on the program, changed and unsaved, finding `name`.
fn text_editor(samples: &Samples, scheme: ColorScheme) -> Pixmap {
    let mut editor = TextEditor::new(
        ShellLink::offline(info(scheme)),
        Some(samples.path("greet.rs")),
    );
    editor.on_paste("// Run: cargo run -- Ada\n");
    editor.on_key(KEY_F, true, CONTROL);
    editor.on_paste("name");
    app_window(scheme, &mut editor, editor_app::WINDOW_SIZE)
}

/// Quick Look on `name`.
fn quick_look(samples: &Samples, scheme: ColorScheme, name: &str) -> Pixmap {
    let mut look = QuickLook::new(ShellLink::offline(info(scheme)), samples.path(name));
    app_window(scheme, &mut look, preview_app::WINDOW_SIZE)
}

/// A system that works steadily: the processor's busy share follows a
/// gentle wave, and each process uses its own share.
struct Steady {
    samples: u64,
}

/// The processes, each with the ticks it uses per sample.
const PROCESSES: [(u32, &str, u32, u64, u64); 9] = [
    (1, "hotseat-guest", 0, 1, 18_400_000),
    (212, "Xwayland", 1000, 3, 61_200_000),
    (380, "chromium", 1000, 22, 412_000_000),
    (402, "chromium --type=renderer", 1000, 14, 236_000_000),
    (431, "chromium --type=gpu-process", 1000, 6, 98_500_000),
    (512, "foot", 1000, 1, 24_100_000),
    (518, "bash", 1000, 0, 5_200_000),
    (604, "hotseat-guest files", 1000, 2, 38_700_000),
    (733, "pipewire", 1000, 1, 12_900_000),
];

impl SystemSource for Steady {
    fn sample(&mut self) -> Sample {
        const WAVE: [u64; 12] = [38, 44, 52, 61, 66, 63, 55, 47, 41, 36, 33, 35];
        self.samples += 1;
        let busy: u64 = WAVE
            .iter()
            .cycle()
            .take(usize::try_from(self.samples).expect("fits"))
            .sum();
        Sample {
            cpu: CpuTimes {
                busy,
                total: self.samples * 100,
            },
            memory: Usage {
                used: 1_380_000_000,
                total: 4_100_000_000,
            },
            disk: Usage {
                used: 6_240_000_000,
                total: 16_800_000_000,
            },
            processes: PROCESSES
                .iter()
                .map(|&(pid, name, uid, rate, memory)| Process {
                    pid,
                    name: name.to_owned(),
                    uid,
                    started: u64::from(pid) * 100,
                    ticks: rate * self.samples,
                    memory,
                })
                .collect(),
        }
    }

    fn kill(&mut self, _pid: u32, _uid: u32, _started: u64) -> std::io::Result<()> {
        Ok(())
    }
}

/// The Activity Monitor after half a minute, the browser chosen.
fn activity_monitor(scheme: ColorScheme) -> Pixmap {
    let start = Instant::now();
    let link = ShellLink::offline(info(scheme));
    let mut monitor = ActivityMonitor::new(link, Steady { samples: 0 }, (9999, 1000), start);
    for second in 1..=30 {
        monitor.on_deadline(start + monitor_app::TICK * second);
    }
    monitor.select(380);
    app_window(scheme, &mut monitor, monitor_app::WINDOW_SIZE)
}

/// The Package Installer on a package built for `architecture`, on an
/// `arm64` machine, at `stage`.
fn package_installer(scheme: ColorScheme, architecture: &str, stage: install_app::Stage) -> Pixmap {
    let shown = format!(
        "ripgrep\n14.1.1-1\n{architecture}\n4521\n\
         recursively searches directories for a regex pattern\n \
         ripgrep is a line-oriented search tool that recursively searches the current \
         directory for a regex pattern. By default, ripgrep will respect gitignore rules \
         and automatically skip hidden files and directories and binary files.\n"
    );
    let package = Package {
        path: PathBuf::from("/home/seat/Downloads/ripgrep_14.1.1-1_arm64.deb"),
        info: parse_package_info(&shown).expect("parses"),
        host_architecture: "arm64".to_owned(),
        installed: None,
        action: InstallAction::Install,
    };
    let mut installer = Installer::with_package(
        ShellLink::offline(info(scheme)),
        "ripgrep_14.1.1-1_arm64.deb".to_owned(),
        Ok(package),
    )
    .with_stage(stage);
    app_window(scheme, &mut installer, install_app::WINDOW_SIZE)
}

/// The Archive Extractor partway through a large download.
fn archive_extractor(scheme: ColorScheme) -> Pixmap {
    let mut extractor = Extractor::new(
        ShellLink::offline(info(scheme)),
        "code-stable-arm64.tar.gz".to_owned(),
    )
    .with_progress(Progress {
        read_bytes: 142_000_000,
        total_bytes: 363_000_000,
    });
    app_window(scheme, &mut extractor, extract_app::WINDOW_SIZE)
}

/// The built-in viewers, editor, monitor, installer and extractor in
/// `scheme`, called `name`.
fn app_previews(scheme: ColorScheme, name: &str) -> [(String, Pixmap); 10] {
    let samples = Samples::new();
    [
        (
            format!("image-viewer-{name}.png"),
            image_viewer(&samples, scheme),
        ),
        (
            format!("text-editor-{name}.png"),
            text_editor(&samples, scheme),
        ),
        (
            format!("quicklook-image-{name}.png"),
            quick_look(&samples, scheme, "Lakeside.png"),
        ),
        (
            format!("quicklook-text-{name}.png"),
            quick_look(&samples, scheme, "greet.rs"),
        ),
        (
            format!("activity-monitor-{name}.png"),
            activity_monitor(scheme),
        ),
        (
            format!("installer-ready-{name}.png"),
            package_installer(scheme, "arm64", install_app::Stage::Ready),
        ),
        (
            format!("installer-installing-{name}.png"),
            package_installer(
                scheme,
                "arm64",
                install_app::Stage::Working(install_app::package::Step::Installing),
            ),
        ),
        (
            format!("installer-installed-{name}.png"),
            package_installer(scheme, "arm64", install_app::Stage::Installed),
        ),
        (
            format!("installer-arch-mismatch-{name}.png"),
            package_installer(scheme, "amd64", install_app::Stage::Ready),
        ),
        (
            format!("extract-progress-{name}.png"),
            archive_extractor(scheme),
        ),
    ]
}

/// The shell's own surfaces in `scheme`, each named for its file: the
/// taskbar's menus, previews, tooltip and toasts, the Control Center,
/// the switcher and the glass.
fn shell_previews(scheme: ColorScheme, name: &str) -> Vec<(String, Pixmap)> {
    vec![
        (
            format!("taskbar-window-menu-{name}.png"),
            taskbar_window_menu(scheme),
        ),
        (format!("taskbar-menu-{name}.png"), taskbar_menu(scheme)),
        (format!("taskbar-tasks-{name}.png"), taskbar_tasks(scheme)),
        (
            format!("taskbar-tooltip-toast-{name}.png"),
            taskbar_tooltip_toast(scheme),
        ),
        (
            format!("desktop-properties-{name}.png"),
            desktop_properties(scheme),
        ),
        (format!("control-center-{name}.png"), control_center(scheme)),
        (
            format!("screenshot-region-{name}.png"),
            screenshot_region(scheme),
        ),
        (
            format!("start-menu-icons-{name}.png"),
            start_menu_icons(scheme),
        ),
        (
            format!("taskbar-preview-{name}.png"),
            taskbar_previews(scheme),
        ),
        (
            format!("toast-done-{name}.png"),
            toast(scheme, ToastKind::Done, "Saved screenshot to Desktop"),
        ),
        (
            format!("toast-failed-{name}.png"),
            toast(
                scheme,
                ToastKind::Failed,
                "Couldn't move \u{201c}notes.md\u{201d} to the Trash",
            ),
        ),
        (format!("trash-icons-{name}.png"), trash_icons(scheme)),
        (format!("mica-window-{name}.png"), mica_window(scheme)),
        (format!("switcher-{name}.png"), switcher(scheme)),
        (
            format!("quicklook-floating-{name}.png"),
            quick_look_floating(&Samples::new(), scheme),
        ),
    ]
}

#[test]
fn render_ui_previews() {
    let out = std::env::var_os("HOTSEAT_RENDER_PREVIEWS_DIR").map(PathBuf::from);
    if let Some(out) = &out {
        std::fs::create_dir_all(out).expect("preview folder");
    }
    for (scheme, name) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
        let mut previews = vec![
            (
                format!("desktop-mist-{name}.png"),
                desktop(scheme, Start::Closed, &[]),
            ),
            (
                format!("desktop-start-{name}.png"),
                desktop(scheme, Start::Open, &[]),
            ),
            (
                format!("desktop-start-search-{name}.png"),
                desktop(scheme, Start::Searching("set"), &[]),
            ),
            (
                format!("desktop-crowded-{name}.png"),
                desktop(scheme, Start::Closed, &CROWD),
            ),
        ];
        for (section, slug) in [
            (Section::Appearance, "appearance"),
            (Section::Desktop, "desktop"),
            (Section::About, "about"),
        ] {
            previews.push((
                format!("settings-{slug}-{name}.png"),
                settings_alone(scheme, section),
            ));
        }
        let home = SampleHome::new();
        for (scene, slug) in [
            (FilesScene::Folder, "folder"),
            (FilesScene::Search, "search"),
            (FilesScene::Menu, "menu"),
            (FilesScene::Rename, "rename"),
            (FilesScene::Path, "path"),
            (FilesScene::Properties, "properties"),
            (FilesScene::Marquee, "marquee"),
            (FilesScene::Drag, "drag"),
        ] {
            let app = files(&home, scheme, scene, files_app::WINDOW_SIZE);
            previews.push((format!("files-{slug}-{name}.png"), alone(scheme, &app)));
        }
        previews.push((
            format!("desktop-files-{name}.png"),
            desktop_files(&home, scheme),
        ));
        previews.push((format!("desktop-icons-{name}.png"), desktop_icons(scheme)));
        previews.push((format!("desktop-drag-{name}.png"), desktop_drag(scheme)));
        previews.extend(shell_previews(scheme, name));
        previews.extend(app_previews(scheme, name));
        for (file, pixmap) in previews {
            let first = pixmap.pixels().first().copied();
            assert!(
                pixmap.pixels().iter().all(|pixel| pixel.alpha() == 255),
                "{file} is opaque"
            );
            assert!(
                pixmap.pixels().iter().any(|&pixel| Some(pixel) != first),
                "{file} draws something"
            );
            if let Some(out) = &out {
                let png = pixmap.encode_png().expect("encodes the preview");
                std::fs::write(out.join(&file), png).expect("writes the preview");
            }
        }
    }
}
