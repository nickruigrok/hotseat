//! The desktop and Settings drawn in light and dark. With
//! `HOTSEAT_RENDER_PREVIEWS_DIR` set, each is also written there as a PNG
//! for review; `HOTSEAT_PREVIEW_FONT` names a font file to draw them with
//! instead of the system's.
#![cfg(test)]
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Instant;

use hotseat_guest::apps::AppEntry;
use hotseat_guest::damage::Rect;
use hotseat_guest::settings::{Section, SettingsView, WINDOW_SIZE};
use hotseat_guest::shell::{ShellRenderer, TextRenderer, WindowManager};
use hotseat_guest::shell_ipc::ShellInfo;
use hotseat_guest::ui::draw::LabelCache;
use hotseat_guest::ui::window::AppView;
use hotseat_proto::{ColorScheme, InputEvent, MouseButton, SeatMode, Theme, Viewport};
use tiny_skia::Pixmap;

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

fn settings(scheme: ColorScheme, section: Section, width: u32, height: u32) -> Pixmap {
    let mut view = SettingsView::new(info(scheme), "seat".to_owned());
    view.show(section);
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    view.on_resize(width, height);
    view.render(&mut pixmap, &mut labels, width, height);
    pixmap
}

fn app(name: &str, comment: &str) -> AppEntry {
    AppEntry {
        id: name.to_lowercase(),
        name: name.to_owned(),
        comment: Some(comment.to_owned()),
        program: name.to_lowercase().into(),
        args: Vec::new(),
        is_browser: false,
    }
}

/// The desktop on its Mist wallpaper with Settings open, and with the
/// Start menu open over it when `start` is.
fn desktop(scheme: ColorScheme, start: bool) -> Pixmap {
    let (width, height) = (1440, 900);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Agent);
    wm.set_clock("09:41");
    wm.set_apps(vec![
        app("Chromium", "Browse the web"),
        app("Files", "Your files folder"),
        app("Settings", "Appearance, taskbar and windows"),
        app("Terminal", "A command line"),
    ]);
    wm.add_window("Terminal");
    let id = wm.add_window("Settings");
    let client = wm.client_rect(wm.window(id).expect("window"));
    let side = |pixels: i32| u32::try_from(pixels).expect("on screen");
    let app = settings(
        scheme,
        Section::Appearance,
        side(client.width()),
        side(client.height()),
    );
    wm.commit_client_buffer(id, app, &[]);
    if start {
        let launcher = wm.taskbar_layout().expect("taskbar").launcher;
        let x = u16::try_from(launcher.x() + 8).expect("x");
        let y = u16::try_from(launcher.y() + 8).expect("y");
        let button = MouseButton::Left;
        wm.handle_input(&InputEvent::PointerDown { x, y, button }, Instant::now());
        wm.handle_input(&InputEvent::PointerUp { x, y, button }, Instant::now());
        assert!(wm.launcher_menu().is_some(), "the Start menu is open");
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
            (format!("desktop-mist-{name}.png"), desktop(scheme, false)),
            (format!("desktop-start-{name}.png"), desktop(scheme, true)),
        ];
        for (section, slug) in [
            (Section::Appearance, "appearance"),
            (Section::Desktop, "desktop"),
            (Section::About, "about"),
        ] {
            previews.push((
                format!("settings-{slug}-{name}.png"),
                settings(scheme, section, WINDOW_SIZE.0, WINDOW_SIZE.1),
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
                write_png(&out.join(&file), &pixmap);
            }
        }
    }
}

/// Writes `pixmap` as an uncompressed PNG: zlib's stored blocks need no
/// compressor.
fn write_png(path: &Path, pixmap: &Pixmap) {
    let width = usize::try_from(pixmap.width()).expect("width");
    let mut raw =
        Vec::with_capacity((width * 4 + 1) * usize::try_from(pixmap.height()).expect("height"));
    for row in pixmap.pixels().chunks_exact(width) {
        raw.push(0);
        for pixel in row {
            let color = pixel.demultiply();
            raw.extend([color.red(), color.green(), color.blue(), color.alpha()]);
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(usize::from(u16::MAX)).collect();
    for (index, block) in blocks.iter().enumerate() {
        zlib.push(u8::from(index + 1 == blocks.len()));
        let len = u16::try_from(block.len()).expect("block");
        zlib.extend(len.to_le_bytes());
        zlib.extend((!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    zlib.extend(adler32(&raw).to_be_bytes());

    let mut header = Vec::new();
    header.extend(pixmap.width().to_be_bytes());
    header.extend(pixmap.height().to_be_bytes());
    // 8-bit RGBA, no interlacing.
    header.extend([8, 6, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", header), (b"IDAT", zlib), (b"IEND", Vec::new())] {
        png.extend(u32::try_from(data.len()).expect("chunk").to_be_bytes());
        let start = png.len();
        png.extend(kind);
        png.extend(&data);
        let crc = crc32(&png[start..]);
        png.extend(crc.to_be_bytes());
    }
    std::fs::write(path, png).expect("writes the preview");
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1_u32, 0_u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}
