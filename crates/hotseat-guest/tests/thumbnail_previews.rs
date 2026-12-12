//! Pictures shown as themselves, drawn at 2x in light and dark: Files'
//! Documents with thumbnails of a landscape, a portrait and a transparent
//! picture and a picture's `Open with` submenu with each app's icon, the
//! Trash with apps moved there shown by their icons, the desktop's
//! pictures, and Quick Look on a folder of pictures. With
//! `HOTSEAT_RENDER_PREVIEWS_DIR` set, each is also written there as a PNG
//! for review; `HOTSEAT_PREVIEW_FONT` names a font file to draw them with
//! instead of the system's.
#![cfg(test)]
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hotseat_guest::app_trash;
use hotseat_guest::damage::Rect;
use hotseat_guest::files_app::{self, FilesView};
use hotseat_guest::mime::FileHandler;
use hotseat_guest::preview_app::{self, QuickLook};
use hotseat_guest::shell::desktop::DesktopDir;
use hotseat_guest::shell::{ShellRenderer, ShellStyle, TextRenderer, WindowManager};
use hotseat_guest::shell_ipc::{ShellClient, ShellInfo, ShellRequest, ShellResponse};
use hotseat_guest::trash;
use hotseat_guest::ui::draw::LabelCache;
use hotseat_guest::ui::shell_link::ShellLink;
use hotseat_guest::ui::window::{AppView, PointerEvent};
use hotseat_proto::{ColorScheme, SeatMode, Theme, Viewport};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, PixmapPaint, Point,
    SpreadMode, Transform,
};

/// The previews' buffer pixels to each screen pixel.
const SCALE: u32 = 2;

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

/// A built-in app's window `view` drawn at `size` and [`SCALE`], over the
/// scheme's base surface.
fn app_window(scheme: ColorScheme, view: &mut impl AppView, (width, height): (u32, u32)) -> Pixmap {
    let surface = ShellStyle::resolve(&Theme::Mode(scheme)).palette.surface;
    let mut app = Pixmap::new(width * SCALE, height * SCALE).expect("pixmap");
    let mut labels = LabelCache::new(text());
    labels.set_scale(i32::try_from(SCALE).expect("scale"));
    view.on_resize(width, height);
    view.render(&mut app, &mut labels, width, height);
    let mut pixmap = Pixmap::new(app.width(), app.height()).expect("pixmap");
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

/// Waits until `view` watches no more than `idle` things: what it counts
/// and the thumbnails it asked for are done, each taken as it wakes the
/// window.
fn settle(view: &mut impl AppView, idle: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while view.watch_fds().len() > idle {
        assert!(Instant::now() < deadline, "the window settles");
        let watched = view.watch_fds();
        let mut fds: Vec<PollFd<'_>> = watched
            .iter()
            .map(|fd| PollFd::new(fd, PollFlags::IN))
            .collect();
        let second = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        poll(&mut fds, Some(&second)).expect("polls");
        drop(fds);
        drop(watched);
        view.on_watch();
    }
}

/// A landscape at dusk, `width` by `height`: a sky, a sun and hills.
fn landscape(width: u16, height: u16) -> Pixmap {
    let mut pixmap = Pixmap::new(width.into(), height.into()).expect("pixmap");
    let (w, h) = (f32::from(width), f32::from(height));
    let sky = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, h),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(36, 59, 125, 255)),
            GradientStop::new(0.6, Color::from_rgba8(240, 140, 98, 255)),
            GradientStop::new(1.0, Color::from_rgba8(252, 214, 140, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .expect("gradient");
    let mut paint = Paint {
        shader: sky,
        ..Paint::default()
    };
    pixmap.fill_rect(
        tiny_skia::Rect::from_xywh(0.0, 0.0, w, h).expect("rect"),
        &paint,
        Transform::identity(),
        None,
    );
    let sun = PathBuilder::from_circle(w * 0.68, h * 0.52, h * 0.13).expect("circle");
    paint.set_color_rgba8(255, 236, 190, 255);
    pixmap.fill_path(&sun, &paint, FillRule::Winding, Transform::identity(), None);
    for (top, color) in [
        (0.58, (92, 70, 120)),
        (0.7, (58, 46, 92)),
        (0.82, (30, 26, 58)),
    ] {
        let mut hills = PathBuilder::new();
        hills.move_to(0.0, h);
        hills.line_to(0.0, h * top);
        hills.cubic_to(
            w * 0.3,
            h * (top - 0.12),
            w * 0.55,
            h * (top + 0.1),
            w,
            h * (top - 0.05),
        );
        hills.line_to(w, h);
        hills.close();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        pixmap.fill_path(
            &hills.finish().expect("hills"),
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    pixmap
}

/// A portrait of a shore, `width` by `height`, as a JPEG.
fn portrait_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut pixmap = Pixmap::new(width.into(), height.into()).expect("pixmap");
    let (w, h) = (f32::from(width), f32::from(height));
    for (top, bottom, color) in [
        (0.0, 0.55, (126, 196, 232)),
        (0.55, 0.72, (34, 132, 170)),
        (0.72, 1.0, (232, 210, 168)),
    ] {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.0, color.1, color.2, 255);
        pixmap.fill_rect(
            tiny_skia::Rect::from_ltrb(0.0, h * top, w, h * bottom).expect("band"),
            &paint,
            Transform::identity(),
            None,
        );
    }
    let mut paint = Paint::default();
    paint.set_color_rgba8(255, 255, 255, 220);
    let cloud = PathBuilder::from_oval(
        tiny_skia::Rect::from_xywh(w * 0.15, h * 0.15, w * 0.5, h * 0.08).expect("oval"),
    )
    .expect("cloud");
    pixmap.fill_path(
        &cloud,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    let rgba = image::RgbaImage::from_raw(width.into(), height.into(), pixmap.data().to_vec())
        .expect("image");
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .to_rgb8()
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .expect("encodes");
    jpeg.into_inner()
}

/// A mark on nothing, `side` pixels square: a rounded badge with a ring.
fn transparent_mark(side: u16) -> Pixmap {
    let mut pixmap = Pixmap::new(side.into(), side.into()).expect("pixmap");
    let s = f32::from(side);
    let mut paint = Paint::default();
    paint.set_color_rgba8(16, 163, 127, 255);
    let ring = PathBuilder::from_circle(s / 2.0, s / 2.0, s * 0.42).expect("ring");
    pixmap.fill_path(
        &ring,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    paint.set_color_rgba8(0, 0, 0, 0);
    paint.blend_mode = tiny_skia::BlendMode::Clear;
    let hole = PathBuilder::from_circle(s / 2.0, s / 2.0, s * 0.22).expect("hole");
    pixmap.fill_path(
        &hole,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    pixmap
}

/// An app's scalable icon: a rounded tile with a pencil stroke.
const SKETCHBOOK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48">
<rect x="4" y="4" width="40" height="40" rx="10" fill="#F59E0B"/>
<path d="M13 35 L31 17 L35 21 L17 39 Z" fill="#FFF7E6"/>
<path d="M31 17 L34 14 L38 18 L35 21 Z" fill="#7C2D12"/>
</svg>"##;

/// A drawing, as a picture of its own.
const SKETCH_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 80">
<rect width="120" height="80" fill="#EEF2FF"/>
<circle cx="38" cy="40" r="22" fill="#6366F1"/>
<rect x="66" y="20" width="38" height="40" rx="6" fill="#F472B6"/>
</svg>"##;

/// A home with pictures in Documents and on the desktop, apps of the
/// person's own and a package's, and apps and a picture in the Trash.
/// Removed when dropped.
struct SampleHome(PathBuf);

impl SampleHome {
    fn new() -> Self {
        // Its real path: icons of the person's own are never read through
        // a link on the way, as the system's temporary folder may be.
        let temp = std::fs::canonicalize(std::env::temp_dir()).expect("a temporary folder");
        let home = temp.join(format!("hotseat-thumbs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let this = Self(home);
        this.make_pictures();
        this.make_apps();
        this.make_trash();
        this
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        std::fs::write(path, bytes).expect("writes");
    }

    /// Pictures of every shape in Documents, its Album and on the desktop,
    /// among files that aren't pictures.
    fn make_pictures(&self) {
        let wide = landscape(1600, 1000).encode_png().expect("png");
        let tall = portrait_jpeg(900, 1350);
        let mark = transparent_mark(512).encode_png().expect("png");
        for folder in ["Documents", "Desktop"] {
            self.write(&format!("{folder}/mountains.png"), &wide);
            self.write(&format!("{folder}/beach-portrait.jpg"), &tall);
            self.write(&format!("{folder}/logo.png"), &mark);
            self.write(&format!("{folder}/sketch.svg"), SKETCH_SVG.as_bytes());
            self.write(&format!("{folder}/notes.md"), b"# Notes\n");
        }
        self.write("Documents/budget.csv", b"month,amount\n");
        std::fs::create_dir_all(self.path("Desktop/Projects")).expect("folder");
        std::fs::create_dir_all(self.path("Downloads")).expect("folder");
        for (index, (width, height)) in [(1600, 1000), (1000, 1600), (1200, 1200), (1800, 900)]
            .into_iter()
            .enumerate()
        {
            let picture = landscape(width, height).encode_png().expect("png");
            self.write(&format!("Documents/Album/trip-{}.png", index + 1), &picture);
        }
        self.write("Documents/Album/shore.jpg", &tall);
        self.write("Documents/Album/mark.png", &mark);
    }

    /// Apps that open pictures, each with its own icon: two of the
    /// person's own, one the app container's packages installed.
    fn make_apps(&self) {
        let icons = ".local/share/icons/hicolor";
        self.write(
            &format!("{icons}/scalable/apps/sketchbook.svg"),
            SKETCHBOOK_SVG.as_bytes(),
        );
        self.write(
            &format!("{icons}/scalable/apps/draw.svg"),
            SKETCHBOOK_SVG.replace("#F59E0B", "#7C3AED").as_bytes(),
        );
        self.write(
            ".local/share/applications/draw.desktop",
            b"[Desktop Entry]\nType=Application\nName=Draw\nExec=draw %f\nIcon=draw\n\
              MimeType=image/png;\n",
        );
        let paint_icon = transparent_mark(128).encode_png().expect("png");
        self.write(&format!("{icons}/128x128/apps/paint.png"), &paint_icon);
        self.write(
            ".local/share/applications/sketchbook.desktop",
            b"[Desktop Entry]\nType=Application\nName=Sketchbook\nExec=sketchbook %f\n\
              Icon=sketchbook\nMimeType=image/png;\n",
        );
        self.write(
            "apps/paint.desktop",
            b"[Desktop Entry]\nType=Application\nName=Paint\nExec=paint %f\nIcon=paint\n\
              MimeType=image/png;\n",
        );
        self.write(
            "apps/hotseat-image.desktop",
            b"[Desktop Entry]\nType=Application\nName=Image Viewer\nExec=hotseat-image\n\
              Icon=hotseat-image\n",
        );
    }

    /// The person's own app, a package's app, a picture and a note in the
    /// Trash.
    fn make_trash(&self) {
        trash::move_to_trash(
            &self.0,
            &self.path(".local/share/applications/sketchbook.desktop"),
        )
        .expect("trashes the app");
        app_trash::hide_package(&self.0, "paint", &self.path("apps/paint.desktop"))
            .expect("trashes the package's app");
        for (name, bytes) in [
            (
                "holiday.png",
                landscape(1200, 800).encode_png().expect("png"),
            ),
            ("old-notes.txt", b"draft\n".to_vec()),
        ] {
            self.write(&format!("Downloads/{name}"), &bytes);
            trash::move_to_trash(&self.0, &self.path(&format!("Downloads/{name}")))
                .expect("trashes");
        }
    }

    fn info(&self, scheme: ColorScheme) -> ShellInfo {
        ShellInfo {
            theme: Theme::Mode(scheme),
            scheme,
            locked: hotseat_guest::shell::LockedTheme::default(),
            viewport: Viewport::default(),
            xwayland_active: false,
            files_dir: self.0.clone(),
            apps_count: 3,
            browser: String::new(),
            version: "0.0.0".to_owned(),
        }
    }

    /// The desktop's side of the shell link, answering which apps open a
    /// file, until the client is dropped.
    fn shell(&self) -> (ShellClient, JoinHandle<()>) {
        let path = self.path("shell.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("binds");
        let handlers = [
            ("hotseat-image", "Image Viewer"),
            ("paint", "Paint"),
            ("draw", "Draw"),
        ]
        .map(|(id, name)| FileHandler {
            id: id.to_owned(),
            name: name.to_owned(),
        })
        .to_vec();
        let desktop = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accepts");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).expect("reads") > 0 {
                let request: ShellRequest = serde_json::from_str(&line).expect("a request");
                line.clear();
                let response = if matches!(request, ShellRequest::Handlers { .. }) {
                    ShellResponse::Handlers(handlers.clone())
                } else {
                    ShellResponse::Error("not in the preview".to_owned())
                };
                let mut answer = serde_json::to_vec(&response).expect("json");
                answer.push(b'\n');
                reader.get_mut().write_all(&answer).expect("answers");
            }
        });
        (ShellClient::connect(&path).expect("connects"), desktop)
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

/// Files on Documents, its pictures' thumbnails made, the landscape's
/// menu open with the pointer on `Open with`, showing its apps' icons.
fn files_thumbnails(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let (client, desktop) = home.shell();
    let mut view = FilesView::new(home.info(scheme), home.0.clone())
        .with_home_skeleton(&home.skeleton())
        .with_apps_dirs(vec![
            home.path("apps"),
            home.path(".local/share/applications"),
        ])
        .with_client(client);
    view.on_focus(true);
    let idle = view.watch_fds().len();
    let size = files_app::WINDOW_SIZE;
    app_window(scheme, &mut view, size);
    settle(&mut view, idle);
    // Rows of 36 pixels from 84: Album, beach-portrait.jpg, budget.csv,
    // logo.png, mountains.png.
    let (x, y) = (360, 84 + 36 * 4 + 18);
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Release { x, y });
    view.on_pointer(PointerEvent::Menu { x, y });
    app_window(scheme, &mut view, size);
    // `Open with`, the menu's second item of 32 pixels after its padding.
    view.on_pointer(PointerEvent::Motion {
        x: x + 40,
        y: y + 4 + 32 + 16,
    });
    view.finish_animations();
    let pixmap = app_window(scheme, &mut view, size);
    drop(view);
    desktop.join().expect("the desktop's side ends");
    pixmap
}

/// Files on the Trash: an app of the person's own and a package's shown
/// by their icons, beside a picture's thumbnail and a note.
fn files_trash(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let mut view = FilesView::new(home.info(scheme), home.0.clone())
        .with_home_skeleton(&home.skeleton())
        .with_apps_dirs(vec![home.path("apps")])
        .trash();
    view.on_focus(true);
    let idle = view.watch_fds().len();
    let size = files_app::WINDOW_SIZE;
    app_window(scheme, &mut view, size);
    settle(&mut view, idle);
    view.finish_animations();
    app_window(scheme, &mut view, size)
}

/// The desktop, 1280 by 800, its pictures shown as themselves once their
/// thumbnails are made, the portrait chosen.
fn desktop_thumbnails(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let (width, height) = (1280, 800);
    let mut wm = WindowManager::new(width, height, Theme::Mode(scheme), SeatMode::Human);
    wm.set_clock("09:41", "Friday, 11 December 2026", 20_798);
    let desktop = DesktopDir::new(
        &home.0,
        None,
        vec![home.path(".local/share/icons")],
        "".into(),
    );
    wm.set_desktop(desktop.path().to_path_buf(), desktop.scan());
    wm.select_desktop_item("beach-portrait.jpg");
    let mut renderer = ShellRenderer::with_text(&wm, text()).expect("renderer");
    renderer.set_scale(i32::try_from(SCALE).expect("scale"));
    let screen = [Rect::new_clamped(0, 0, width.into(), height.into())];
    renderer.render(&wm, &screen);
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Some(fd) = renderer.thumbnails_fd() {
        assert!(Instant::now() < deadline, "the thumbnails are made");
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let second = Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        poll(&mut fds, Some(&second)).expect("polls");
        if renderer.take_thumbnails() {
            wm.damage_desktop();
        }
    }
    renderer.render(&wm, &screen);
    renderer.frame().clone()
}

/// Quick Look on the Album, its size counted and its pictures' thumbnails
/// made.
fn quick_look_folder(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let link = ShellLink::offline(home.info(scheme));
    let mut look = QuickLook::new(link, home.path("Documents")).with_home(home.0.clone());
    look.show(home.path("Documents/Album"));
    look.on_focus(true);
    settle(&mut look, 0);
    let size = preview_app::WINDOW_SIZE;
    app_window(scheme, &mut look, size);
    settle(&mut look, 0);
    look.finish_animations();
    app_window(scheme, &mut look, size)
}

#[test]
fn render_thumbnail_previews() {
    let out = std::env::var_os("HOTSEAT_RENDER_PREVIEWS_DIR").map(PathBuf::from);
    if let Some(out) = &out {
        std::fs::create_dir_all(out).expect("preview folder");
    }
    let home = SampleHome::new();
    for (scheme, name) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
        let previews = [
            (
                format!("files-thumbnails-{name}.png"),
                files_thumbnails(&home, scheme),
            ),
            (
                format!("files-trash-icons-{name}.png"),
                files_trash(&home, scheme),
            ),
            (
                format!("desktop-thumbnails-{name}.png"),
                desktop_thumbnails(&home, scheme),
            ),
            (
                format!("quicklook-folder-thumbs-{name}.png"),
                quick_look_folder(&home, scheme),
            ),
        ];
        for (file, pixmap) in previews {
            let first = pixmap.pixels().first().copied();
            assert!(
                pixmap.pixels().iter().any(|&pixel| Some(pixel) != first),
                "{file} draws something"
            );
            if let Some(out) = &out {
                write_png(out, &file, &pixmap);
            }
        }
    }
}

/// Writes `pixmap` as the PNG `file` in `out`.
fn write_png(out: &Path, file: &str, pixmap: &Pixmap) {
    let png = pixmap.encode_png().expect("encodes the preview");
    std::fs::write(out.join(file), png).expect("writes the preview");
}
