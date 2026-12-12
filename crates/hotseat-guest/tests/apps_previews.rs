//! The built-in apps' newer looks drawn in light and dark: Files' sidebar
//! with folders opened in place among files of every kind, its
//! Applications view and its Trash, Quick Look on a full folder with a
//! folder opened in place, on an empty one, on text and on a picture, the
//! Activity Monitor's row menu and failure notice, and the Image Viewer
//! opened on nothing. With `HOTSEAT_RENDER_PREVIEWS_DIR` set, each is also
//! written there as a PNG for review; `HOTSEAT_PREVIEW_FONT` names a font
//! file to draw them with instead of the system's.
#![cfg(test)]
#![cfg(unix)]

use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hotseat_guest::files_app::{self, FilesView};
use hotseat_guest::image_app::{self, ImageViewer};
use hotseat_guest::monitor_app::system::{CpuTimes, Process, Sample, SystemSource, Usage};
use hotseat_guest::monitor_app::{self, ActivityMonitor};
use hotseat_guest::preview_app::{self, QuickLook};
use hotseat_guest::shell::{ShellStyle, TextRenderer};
use hotseat_guest::shell_ipc::ShellInfo;
use hotseat_guest::trash;
use hotseat_guest::ui::draw::LabelCache;
use hotseat_guest::ui::shell_link::ShellLink;
use hotseat_guest::ui::window::{AppView, PointerEvent};
use hotseat_proto::{ColorScheme, Theme, Viewport};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tiny_skia::{Color, Pixmap, PixmapPaint, Transform};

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

/// An app's window `app` on its own, over the scheme's base surface.
fn alone(scheme: ColorScheme, app: &Pixmap) -> Pixmap {
    let surface = ShellStyle::resolve(&Theme::Mode(scheme)).palette.surface;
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

/// A built-in app's window `view` drawn at `size`, over the scheme's base
/// surface.
fn app_window(scheme: ColorScheme, view: &mut impl AppView, (width, height): (u32, u32)) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(text());
    view.on_resize(width, height);
    view.render(&mut pixmap, &mut labels, width, height);
    alone(scheme, &pixmap)
}

/// A home with a person's folders: reports opened in place, a project
/// pinned to the sidebar, and apps installed in a folder of its own.
/// Removed when dropped.
struct SampleHome(PathBuf);

impl SampleHome {
    fn new() -> Self {
        let home =
            std::env::temp_dir().join(format!("hotseat-apps-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        Self::make_files(&home);
        Self::make_desktop(&home);
        Self(home)
    }

    /// The person's folders and files: reports, a launch to look at,
    /// scripts, packages, archives and links.
    fn make_files(home: &Path) {
        let files = home.join("Documents");
        for folder in [
            "Desktop",
            "Downloads",
            "Documents/Projects/hotseat",
            "Documents/Reports/2026/Q3",
            "Documents/Reports/2026/Q4",
            "Documents/Reports/Archive",
            "Documents/Exports",
        ] {
            std::fs::create_dir_all(home.join(folder)).expect("folder");
        }
        for (name, bytes) in [
            ("Reports/2026/Q4/board-deck.pdf", 2_412_096),
            ("Reports/2026/Q4/revenue.csv", 84_210),
            ("Reports/2026/summary.md", 3_187),
            ("Reports/README.md", 1_204),
            ("Projects/hotseat/notes.md", 912),
            ("dashboard.png", 248_312),
            ("deploy.rs", 4_210),
            ("ripgrep_14.1.0_arm64.deb", 1_842_116),
            ("site-backup.tar.gz", 18_204_811),
            ("Launch/Brand/logo-dark.svg", 18_220),
            ("Launch/Brand/logo-light.svg", 18_164),
            ("Launch/Brand/palette.png", 96_400),
            ("Launch/Invoices/2026-11.pdf", 142_330),
            ("Launch/Invoices/2026-12.pdf", 138_906),
            ("Launch/Screens/home.png", 1_204_512),
            ("Launch/Screens/checkout.png", 988_101),
            ("Launch/hero-banner.png", 3_482_101),
            ("Launch/team-photo.jpg", 5_120_884),
            ("Launch/launch-plan.md", 12_480),
            ("Launch/budget.csv", 8_412),
            ("Launch/deploy.rs", 6_204),
            ("Launch/config.yaml", 1_206),
            ("Launch/hotseat_0.9.2_arm64.deb", 24_811_420),
            ("Launch/assets-2026.tar.xz", 13_377_210),
            ("Launch/release-notes.txt", 4_096),
        ] {
            let path = files.join(name);
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder).expect("folder");
            }
            File::create(path)
                .and_then(|file| file.set_len(bytes))
                .expect("file");
        }
        std::fs::create_dir_all(files.join("Launch/Archive 2025")).expect("folder");
        // A script someone may run, and a link to the latest report.
        for script in ["install.sh", "Launch/install.sh"] {
            let path = files.join(script);
            std::fs::write(&path, "#!/bin/sh\necho installing\n").expect("script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        }
        std::os::unix::fs::symlink(
            files.join("Reports/2026/Q4/board-deck.pdf"),
            files.join("latest-deck.pdf"),
        )
        .expect("link");
        std::os::unix::fs::symlink(
            files.join("Launch/assets-2026.tar.xz"),
            files.join("Launch/latest-assets.tar.xz"),
        )
        .expect("link");
    }

    /// What the desktop knows of the person: icons of their own, a PNG and
    /// an SVG, a shortcut and a file in the Trash, the sidebar's Favorites
    /// and the apps installed.
    fn make_desktop(home: &Path) {
        let files = home.join("Documents");
        let icons = home.join(".local/share/icons/hicolor");
        std::fs::create_dir_all(icons.join("128x128/apps")).expect("folder");
        std::fs::create_dir_all(icons.join("scalable/apps")).expect("folder");
        std::fs::write(icons.join("128x128/apps/chromium.png"), browser_icon()).expect("icon");
        std::fs::write(icons.join("scalable/apps/gimp.svg"), GIMP_SVG).expect("icon");
        // In the Trash: a shortcut to an app, and a file.
        std::fs::create_dir_all(home.join(".local/share/applications")).expect("folder");
        let shortcut = files.join("hotseat-editor.desktop");
        std::fs::write(
            &shortcut,
            "[Desktop Entry]\nType=Application\nName=Text Editor\nExec=hotseat-editor\n",
        )
        .expect("shortcut");
        let old = files.join("old-notes.txt");
        File::create(&old)
            .and_then(|file| file.set_len(2_048))
            .expect("file");
        for gone in [shortcut, old] {
            trash::move_to_trash(home, &gone).expect("trashes");
        }
        // A brief and a mark to look at, with something in them.
        std::fs::write(files.join("Launch/Brand/brief.md"), BRIEF).expect("brief");
        std::fs::write(files.join("Launch/Brand/mark.png"), browser_icon()).expect("mark");
        let bookmarks = home.join(".config/gtk-3.0");
        std::fs::create_dir_all(&bookmarks).expect("folder");
        std::fs::write(
            bookmarks.join("bookmarks"),
            format!(
                "file://{home}/Desktop\nfile://{home}/Downloads\nfile://{home}/Documents\n\
                 file://{home}/Documents/Projects/hotseat Hotseat\napplications:///\n",
                home = home.display()
            ),
        )
        .expect("bookmarks");
        let apps = home.join("apps");
        std::fs::create_dir_all(&apps).expect("folder");
        for (id, name) in [
            ("hotseat-files", "Files"),
            ("hotseat-image", "Image Viewer"),
            ("hotseat-editor", "Text Editor"),
            ("hotseat-monitor", "Activity Monitor"),
            ("foot", "Terminal"),
            ("gimp", "GNU Image Manipulation Program"),
            ("hotseat-deb", "Package Installer"),
        ] {
            std::fs::write(
                apps.join(format!("{id}.desktop")),
                format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec={id}\nIcon={id}\n{}",
                    if id == "hotseat-deb" {
                        "NoDisplay=true\n"
                    } else {
                        ""
                    }
                ),
            )
            .expect("entry");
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
            apps_count: 6,
            browser: "/usr/bin/chromium".to_owned(),
            version: "0.0.0".to_owned(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

/// A browser's icon of its own: a blue disc.
fn browser_icon() -> Vec<u8> {
    let mut pixmap = Pixmap::new(128, 128).expect("pixmap");
    let path = tiny_skia::PathBuilder::from_circle(64.0, 64.0, 58.0).expect("circle");
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(37, 99, 235, 255);
    pixmap.fill_path(
        &path,
        &paint,
        tiny_skia::FillRule::Winding,
        Transform::identity(),
        None,
    );
    let inner = tiny_skia::PathBuilder::from_circle(64.0, 64.0, 24.0).expect("circle");
    paint.set_color_rgba8(255, 255, 255, 255);
    pixmap.fill_path(
        &inner,
        &paint,
        tiny_skia::FillRule::Winding,
        Transform::identity(),
        None,
    );
    pixmap.encode_png().expect("png")
}

/// A short brief, as Quick Look shows text.
const BRIEF: &str = "# Launch brief\n\nShip the Seat to the first ten teams in January.\n\n\
## Goals\n\n- Install in under five minutes\n- Files, Quick Look and the Terminal polished\n\
- Zero data loss across restarts\n\n## Owners\n\nBrand: Mia · Docs: Sam · Release: Alex\n";

/// An app's scalable icon: a rounded tile with a brush stroke.
const GIMP_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48">
<rect x="4" y="4" width="40" height="40" rx="9" fill="#5C5543"/>
<circle cx="18" cy="20" r="7" fill="#F2C14E"/>
<path d="M14 36 C22 26 30 30 36 14" stroke="#F7F3E8" stroke-width="4" fill="none" stroke-linecap="round"/>
</svg>"##;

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

/// Files on Documents, its reports opened in place two deep and a
/// file in them chosen, tall enough to show every kind of file below:
/// a picture, code, a script, a link, a package and an archive.
fn files_tree(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let mut view = FilesView::new(home.info(scheme), home.0.clone())
        .with_home_skeleton(&home.skeleton())
        .with_apps_dirs(vec![home.path("apps")])
        .expand(Path::new("Reports"))
        .expand(Path::new("Reports/2026"));
    view.on_focus(true);
    let size = (files_app::WINDOW_SIZE.0, 720);
    app_window(scheme, &mut view, size);
    // Rows of 36 pixels from 84: Exports, Launch, Projects, Reports, 2026,
    // Q3, Q4, summary.md.
    let (x, y) = (480, 84 + 36 * 7 + 18);
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Release { x, y });
    view.on_pointer(PointerEvent::Leave);
    view.finish_animations();
    app_window(scheme, &mut view, size)
}

/// Files on the Applications view.
fn files_applications(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let mut view = FilesView::new(home.info(scheme), home.0.clone())
        .with_home_skeleton(&home.skeleton())
        .with_apps_dirs(vec![home.path("apps")])
        .applications();
    view.on_focus(true);
    view.finish_animations();
    app_window(scheme, &mut view, files_app::WINDOW_SIZE)
}

/// Files on the Trash: a shortcut shown as its app, and a file.
fn files_trash(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    let mut view = FilesView::new(home.info(scheme), home.0.clone())
        .with_home_skeleton(&home.skeleton())
        .trash();
    view.on_focus(true);
    view.finish_animations();
    app_window(scheme, &mut view, files_app::WINDOW_SIZE)
}

/// Quick Look on the item at `rel` in the home, its folder's size
/// counted, woken through the pipe it watches as its window is, then
/// `then` done with it.
fn quick_look(
    home: &SampleHome,
    scheme: ColorScheme,
    rel: &str,
    then: impl FnOnce(&mut QuickLook),
) -> Pixmap {
    let link = ShellLink::offline(home.info(scheme));
    let mut look =
        QuickLook::new(link, home.path("Documents/Reports/2026/Q4")).with_home(home.0.clone());
    look.show(home.path(rel));
    look.on_focus(true);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !look.watch_fds().is_empty() {
        assert!(Instant::now() < deadline, "the folder's size is counted");
        let watched = look.watch_fds();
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
        look.on_watch();
    }
    app_window(scheme, &mut look, preview_app::WINDOW_SIZE);
    then(&mut look);
    look.finish_animations();
    app_window(scheme, &mut look, preview_app::WINDOW_SIZE)
}

/// A click at `x`, `y` in `view`, the pointer then gone.
fn click(view: &mut impl AppView, (x, y): (i32, i32)) {
    view.on_pointer(PointerEvent::Motion { x, y });
    view.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
    view.on_pointer(PointerEvent::Release { x, y });
    view.on_pointer(PointerEvent::Leave);
}

/// Quick Look on the launch folder, its Brand folder opened in place by
/// its chevron and a logo in it chosen: rows of 36 pixels from 88, under
/// the header and the columns' header: Archive 2025, Brand, brief.md,
/// logo-dark.svg.
fn quick_look_folder(home: &SampleHome, scheme: ColorScheme) -> Pixmap {
    quick_look(home, scheme, "Documents/Launch", |look| {
        let row = |index: i32| 52 + 32 + 4 + 36 * index + 18;
        click(look, (26, row(1)));
        click(look, (320, row(3)));
    })
}

/// Quick Look on a short Markdown file and on a picture, as the folder's
/// header frames them too.
fn quick_look_file(home: &SampleHome, scheme: ColorScheme, name: &str) -> Pixmap {
    let rel = format!("Documents/Launch/Brand/{name}");
    quick_look(home, scheme, &rel, |_| {})
}

/// A system that works steadily, every process using its own share, and
/// that refuses to end any.
struct Steady {
    samples: u64,
}

/// The processes, each with the ticks it uses per sample.
const PROCESSES: [(u32, &str, u32, u64, u64); 7] = [
    (1, "hotseat-guest", 0, 1, 18_400_000),
    (212, "Xwayland", 1000, 3, 61_200_000),
    (380, "chromium", 1000, 22, 412_000_000),
    (402, "foot", 1000, 1, 24_800_000),
    (511, "hotseat-guest monitor", 1000, 2, 21_300_000),
    (530, "node", 1000, 9, 148_000_000),
    (611, "cargo", 1000, 14, 302_000_000),
];

/// The monitor's own process among them.
const OWN: (u32, u32) = (511, 1000);

impl SystemSource for Steady {
    fn sample(&mut self) -> Sample {
        self.samples += 1;
        Sample {
            cpu: CpuTimes {
                busy: self.samples * 47,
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
        Err(std::io::Error::from_raw_os_error(1))
    }
}

/// The Activity Monitor after half a minute.
fn monitor(scheme: ColorScheme) -> ActivityMonitor<Steady> {
    let start = Instant::now();
    let link = ShellLink::offline(ShellInfo {
        theme: Theme::Mode(scheme),
        scheme,
        locked: hotseat_guest::shell::LockedTheme::default(),
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir: PathBuf::from("/home/seat"),
        apps_count: 6,
        browser: "/usr/bin/chromium".to_owned(),
        version: "0.0.0".to_owned(),
    });
    let mut monitor = ActivityMonitor::new(link, Steady { samples: 0 }, OWN, start);
    for second in 1..=30 {
        monitor.on_deadline(start + monitor_app::TICK * second);
    }
    monitor
}

/// The Activity Monitor with its own row's menu open: it can't quit
/// itself, so Quit is dimmed there and in the footer, and the pointer
/// lights Copy PID.
fn monitor_menu(scheme: ColorScheme) -> Pixmap {
    let mut monitor = monitor(scheme);
    let index = monitor
        .rows()
        .iter()
        .position(|row| row.process.pid == OWN.0)
        .and_then(|index| i32::try_from(index).ok())
        .expect("listed");
    // Rows of 28 pixels under the cards and the table's header.
    let at = (220, 16 + 104 + 16 + 28 * (index + 1) + 14);
    monitor.open_menu(OWN.0, at);
    let size = monitor_app::WINDOW_SIZE;
    app_window(scheme, &mut monitor, size);
    // The pointer rests on the menu's last line, below two lines of 32
    // pixels and the divider.
    let (x, y) = (at.0 + 40, at.1 + 92);
    monitor.on_pointer(PointerEvent::Motion { x, y });
    app_window(scheme, &mut monitor, size)
}

/// The Activity Monitor after it failed to force-quit the browser.
fn monitor_error(scheme: ColorScheme) -> Pixmap {
    let mut monitor = monitor(scheme);
    monitor.select(380);
    assert!(!monitor.force_quit());
    app_window(scheme, &mut monitor, monitor_app::WINDOW_SIZE)
}

/// The Image Viewer opened on nothing.
fn image_viewer_empty(scheme: ColorScheme) -> Pixmap {
    let link = ShellLink::offline(ShellInfo {
        theme: Theme::Mode(scheme),
        scheme,
        locked: hotseat_guest::shell::LockedTheme::default(),
        viewport: Viewport::default(),
        xwayland_active: false,
        files_dir: PathBuf::from("/home/seat"),
        apps_count: 6,
        browser: "/usr/bin/chromium".to_owned(),
        version: "0.0.0".to_owned(),
    });
    let mut viewer = ImageViewer::empty(link);
    app_window(scheme, &mut viewer, image_app::WINDOW_SIZE)
}

#[test]
fn render_apps_previews() {
    let out = std::env::var_os("HOTSEAT_RENDER_PREVIEWS_DIR").map(PathBuf::from);
    if let Some(out) = &out {
        std::fs::create_dir_all(out).expect("preview folder");
    }
    let home = SampleHome::new();
    for (scheme, name) in [(ColorScheme::Light, "light"), (ColorScheme::Dark, "dark")] {
        let previews = [
            (
                format!("files-sidebar-tree-{name}.png"),
                files_tree(&home, scheme),
            ),
            (
                format!("files-applications-{name}.png"),
                files_applications(&home, scheme),
            ),
            (
                format!("files-trash-{name}.png"),
                files_trash(&home, scheme),
            ),
            (
                format!("quicklook-folder-{name}.png"),
                quick_look_folder(&home, scheme),
            ),
            (
                format!("quicklook-folder-empty-{name}.png"),
                quick_look(&home, scheme, "Documents/Launch/Archive 2025", |_| {}),
            ),
            (
                format!("quicklook-text-{name}.png"),
                quick_look_file(&home, scheme, "brief.md"),
            ),
            (
                format!("quicklook-image-{name}.png"),
                quick_look_file(&home, scheme, "mark.png"),
            ),
            (
                format!("activity-monitor-menu-{name}.png"),
                monitor_menu(scheme),
            ),
            (
                format!("activity-monitor-error-{name}.png"),
                monitor_error(scheme),
            ),
            (
                format!("image-viewer-empty-{name}.png"),
                image_viewer_empty(scheme),
            ),
        ];
        for (file, pixmap) in previews {
            let first = pixmap.pixels().first().copied();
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
