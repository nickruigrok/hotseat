use hotseat_proto::ColorScheme;
use tiny_skia::Color;

use super::*;
use crate::shell::TextRenderer;
use crate::ui::image_view::Picture;
use crate::ui::shell_link::test_info;
use crate::wayland::keys::{KEY_0, KEY_1, KEY_EQUAL};

/// A fresh folder of pictures and other files, deleted when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-image-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dir");
        Self(path)
    }

    /// A PNG of `width` by `height` called `name`.
    fn picture(&self, name: &str, (width, height): (u32, u32)) -> PathBuf {
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        pixmap.fill(Color::from_rgba8(20, 120, 220, 255));
        let path = self.0.join(name);
        std::fs::write(&path, pixmap.encode_png().expect("png")).expect("writes");
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn viewer(path: &Path) -> ImageViewer {
    let mut viewer = ImageViewer::new(ShellLink::offline(test_info(ColorScheme::Light)), path);
    render(&mut viewer);
    viewer
}

fn render(viewer: &mut ImageViewer) {
    let (width, height) = WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    viewer.render(&mut pixmap, &mut labels, width, height);
}

fn name(path: &Path) -> String {
    label(path)
}

#[test]
fn the_folders_pictures_are_listed_as_files_sorts_them() {
    let folder = Folder::new("siblings");
    let ten = folder.picture("shot 10.png", (4, 4));
    folder.picture("shot 2.png", (4, 4));
    folder.picture("Shot 1.PNG", (4, 4));
    folder.picture("icon.webp", (4, 4));
    std::fs::write(folder.0.join("notes.txt"), "text").expect("writes");
    std::fs::create_dir(folder.0.join("album.png")).expect("a folder named like a picture");
    std::os::unix::fs::symlink(&ten, folder.0.join("link.png")).expect("link");
    let (pictures, index) = siblings(&ten);
    let names: Vec<String> = pictures.iter().map(|path| name(path)).collect();
    assert_eq!(
        names,
        ["icon.webp", "Shot 1.PNG", "shot 2.png", "shot 10.png"]
    );
    assert_eq!(index, 3);
    let (alone, index) = siblings(&folder.0.join("nowhere/missing.png"));
    assert_eq!(
        (alone.len(), index),
        (1, 0),
        "a picture not listed is still shown"
    );
}

#[test]
fn arrows_cycle_through_the_folder_and_zoom_keys_reach_the_picture() {
    let folder = Folder::new("cycle");
    let first = folder.picture("a.png", (1200, 900));
    folder.picture("b.png", (10, 10));
    folder.picture("c.png", (20, 20));
    let mut viewer = viewer(&first);
    assert_eq!(name(viewer.path()), "a.png");
    assert!(viewer.on_key(KEY_RIGHT, true, 0));
    assert_eq!(name(viewer.path()), "b.png");
    assert_eq!(viewer.image().picture().map(Picture::size), Some((10, 10)));
    assert!(viewer.on_key(KEY_LEFT, true, 0));
    assert!(viewer.on_key(KEY_LEFT, true, 0));
    assert_eq!(name(viewer.path()), "c.png", "round from the start");
    assert!(viewer.on_key(KEY_RIGHT, true, 0));
    assert_eq!(name(viewer.path()), "a.png", "round from the end");
    assert!(
        !viewer.on_key(KEY_RIGHT, false, 0),
        "a key let go does nothing"
    );

    render(&mut viewer);
    assert_eq!(viewer.image().zoom(), Zoom::Fit);
    assert!(viewer.image().scale() < 1.0, "a large picture fits");
    assert!(viewer.on_key(KEY_1, true, 0));
    assert_eq!(viewer.image().zoom(), Zoom::Scale(1.0));
    assert!(viewer.on_key(KEY_EQUAL, true, 0));
    assert!(viewer.on_key(KEY_0, true, 0));
    assert_eq!(viewer.image().zoom(), Zoom::Fit);
    viewer.on_modifiers(CONTROL);
    assert!(
        viewer.on_scroll(450, 330, (0.0, -48.0), true),
        "Ctrl+scroll zooms"
    );
    assert!(matches!(viewer.image().zoom(), Zoom::Scale(_)));
}

#[test]
fn escape_and_ctrl_w_close_and_a_lone_picture_has_no_neighbors() {
    let folder = Folder::new("close");
    let only = folder.picture("only.png", (8, 8));
    let mut viewer = viewer(&only);
    assert!(!viewer.on_key(KEY_RIGHT, true, 0), "nothing to step to");
    assert!(viewer.on_key(KEY_ESC, true, 0));
    assert_eq!(viewer.take_request(), Some(Request::Close));
    assert!(viewer.on_key(KEY_W, true, CONTROL));
    assert_eq!(viewer.take_request(), Some(Request::Close));
    assert_eq!(viewer.take_request(), None);
}

#[test]
fn the_toolbar_steps_and_zooms_when_its_buttons_are_clicked() {
    let folder = Folder::new("toolbar");
    let first = folder.picture("a.png", (1200, 900));
    folder.picture("b.png", (8, 8));
    let mut viewer = viewer(&first);
    let click = |viewer: &mut ImageViewer, (x, y): (i32, i32)| {
        viewer.on_pointer(PointerEvent::Motion { x, y });
        viewer.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        viewer.on_pointer(PointerEvent::Release { x, y });
        render(viewer);
    };
    let next = (
        TOOLBAR_INSET + TOOL_BUTTON + GAP + TOOL_BUTTON / 2,
        TOOLBAR_HEIGHT / 2,
    );
    viewer.on_pointer(PointerEvent::Motion {
        x: next.0,
        y: next.1,
    });
    assert_eq!(viewer.cursor(), "pointer");
    click(&mut viewer, next);
    assert_eq!(name(viewer.path()), "b.png");
    click(&mut viewer, next);
    assert_eq!(name(viewer.path()), "a.png");
    // The `100%` button, left of `+`, shows the actual size.
    let toggle = |viewer: &ImageViewer| {
        let y = TOOLBAR_HEIGHT / 2;
        (0..900)
            .find(|&x| viewer.targets.at(x, y) == Some(Action::ZoomToggle))
            .map(|x| (x + 4, y))
            .expect("the toggle")
    };
    let at = toggle(&viewer);
    click(&mut viewer, at);
    assert_eq!(viewer.image().zoom(), Zoom::Scale(1.0));
    let at = toggle(&viewer);
    click(&mut viewer, at);
    assert_eq!(viewer.image().zoom(), Zoom::Fit);
}
