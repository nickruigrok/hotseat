//! The desktop and Settings drawn in light and dark. With
//! `HOTSEAT_RENDER_PREVIEWS_DIR` set, each is also written there as a PNG
//! for review; `HOTSEAT_PREVIEW_FONT` names a font file to draw them with
//! instead of the system's.
#![cfg(test)]
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use hotseat_guest::apps::AppEntry;
use hotseat_guest::damage::Rect;
use hotseat_guest::settings::{Section, SettingsView, WINDOW_SIZE};
use hotseat_guest::shell::{ShellRenderer, ShellStyle, TextRenderer, WindowManager};
use hotseat_guest::shell_ipc::ShellInfo;
use hotseat_guest::ui::draw::LabelCache;
use hotseat_guest::ui::window::AppView;
use hotseat_proto::{ColorScheme, InputEvent, MouseButton, SeatMode, Theme, Viewport};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Transform};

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
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir: PathBuf::from("/home/seat/files"),
        apps_count: 4,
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
    let surface = ShellStyle::resolve(&Theme::Mode(scheme)).palette.surface;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    pixmap.fill(Color::from_rgba8(
        surface.red(),
        surface.green(),
        surface.blue(),
        surface.alpha(),
    ));
    let app = settings(scheme, section, width, height);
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
    wm.set_clock("09:41");
    wm.set_apps(vec![
        app("chromium", "Chromium", "Browse the web"),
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
