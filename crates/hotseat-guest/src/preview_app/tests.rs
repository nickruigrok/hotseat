use hotseat_proto::ColorScheme;
use tiny_skia::Color;

use super::*;
use crate::shell::TextRenderer;
use crate::ui::shell_link::test_info;
use crate::wayland::keys::{KEY_A, KEY_F};

/// A fresh folder, deleted when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-preview-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dir");
        Self(path)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).expect("writes");
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> QuickLook {
    let mut look = QuickLook::new(
        ShellLink::offline(test_info(ColorScheme::Light)),
        path.to_path_buf(),
    );
    let (width, height) = WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    look.render(&mut pixmap, &mut labels, width, height);
    look
}

fn png() -> Vec<u8> {
    let mut pixmap = Pixmap::new(8, 6).expect("pixmap");
    pixmap.fill(Color::from_rgba8(200, 40, 40, 255));
    pixmap.encode_png().expect("png")
}

#[test]
fn each_kind_of_file_shows_in_its_own_way_and_opens_in_its_app() {
    let folder = Folder::new("kinds");
    let picture = open(&folder.file("photo.png", &png()));
    assert!(matches!(picture.body(), Body::Image(view) if view.picture().is_some()));
    assert_eq!(
        picture.opener(),
        ("Open in Image Viewer", Some(IMAGE_VIEWER))
    );

    let text = open(&folder.file("main.rs", b"fn main() {}\n"));
    assert!(matches!(text.body(), Body::Text(view) if view.buffer().text() == "fn main() {}\n"));
    assert_eq!(text.opener(), ("Open in Text Editor", Some(TEXT_EDITOR)));
    assert_eq!(
        text.open_request(),
        ShellRequest::Open {
            path: folder.0.join("main.rs"),
            app_id: Some(TEXT_EDITOR.to_owned()),
        }
    );

    let other = open(&folder.file("archive.zip", b"PK\x03\x04"));
    assert!(matches!(other.body(), Body::Other(Some(details)) if details.name == "archive.zip"));
    assert_eq!(other.opener(), ("Open", None));

    let binary = open(&folder.file("blob.txt", b"a\0b"));
    assert!(
        matches!(binary.body(), Body::Other(Some(_))),
        "a text file that isn't text shows its details"
    );
}

#[test]
fn long_text_shows_its_first_part_only_without_editing() {
    let folder = Folder::new("long");
    let line = "0123456789abcdef".repeat(4) + "\n";
    let long = line.repeat(usize::try_from(MAX_TEXT).expect("fits") / line.len() + 10);
    let mut look = open(&folder.file("log.txt", long.as_bytes()));
    let Body::Text(view) = look.body() else {
        panic!("shows as text");
    };
    assert_eq!(
        view.buffer().text().len(),
        usize::try_from(MAX_TEXT).expect("fits")
    );
    assert!(!view.buffer().editable());
    assert!(!look.on_key(KEY_A, true, 0), "typing changes nothing");
    assert!(look.on_key(KEY_F, true, CONTROL), "Ctrl+F finds");
    assert!(
        look.on_paste("aaaa"),
        "pasting while the find bar is open fills the search query"
    );
    assert!(
        look.on_key(KEY_SPACE, true, 0),
        "the find field takes Space"
    );
    assert!(
        look.on_key(KEY_ESC, true, 0),
        "Escape closes the find bar first"
    );
    assert_eq!(look.take_request(), None);
    assert!(look.on_key(KEY_SPACE, true, 0));
    assert_eq!(
        look.take_request(),
        Some(Request::Close),
        "then Space closes"
    );
}

#[test]
fn space_escape_and_ctrl_w_close_and_a_missing_file_says_so() {
    let folder = Folder::new("close");
    let path = folder.file("photo.png", &png());
    for (key, modifiers) in [(KEY_SPACE, 0), (KEY_ESC, 0), (KEY_W, CONTROL)] {
        let mut look = open(&path);
        assert!(look.on_key(key, true, modifiers));
        assert_eq!(look.take_request(), Some(Request::Close));
    }
    let mut missing = open(&folder.0.join("gone.bin"));
    assert!(matches!(missing.body(), Body::Other(None)));
    missing.act(Action::Open, (0, 0));
    assert_eq!(
        missing.take_request(),
        None,
        "a refused open keeps it showing"
    );
    assert!(missing.error.is_some());
}
