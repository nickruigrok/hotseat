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

#[test]
fn a_folder_shows_what_it_holds_and_opens_in_files() {
    let folder = Folder::new("folder");
    folder.file("b.txt", b"hello");
    std::fs::create_dir_all(folder.0.join("Sub")).expect("dir");
    let look = open(&folder.0);
    let Body::Folder(shown) = look.body() else {
        panic!("a folder's look");
    };
    assert_eq!(
        shown.names(),
        [("Sub", "Folder"), ("b.txt", "TXT document")]
    );
    assert_eq!(look.opener(), ("Open in Files", None));
    assert_eq!(
        look.open_request(),
        ShellRequest::Open {
            path: folder.0.clone(),
            app_id: None
        }
    );
}

#[test]
fn the_selection_in_files_changes_it_in_place_and_space_on_it_closes_it() {
    let folder = Folder::new("follows");
    let notes = folder.file("notes.txt", b"hello");
    let photo = folder.file("photo.png", &png());
    // Short, as a socket's path must be on some systems.
    let socket = folder.0.join("q.sock");
    let mut look = open(&notes)
        .with_home(folder.0.clone())
        .with_socket(Listener::bind(&socket).expect("binds"));
    assert!(!look.on_watch(), "nothing asked yet");

    send(&socket, Ask::Show, &photo).expect("sends");
    assert!(look.on_watch());
    assert_eq!(look.title(), "photo.png");
    assert_eq!(look.path(), photo);
    assert!(matches!(look.body(), Body::Image(_)));
    assert!(look.take_request().is_none(), "the window stays");

    send(&socket, Ask::Show, &photo).expect("sends");
    assert!(!look.on_watch(), "the same item stays as it is");
    send(&socket, Ask::Toggle, &notes).expect("sends");
    assert!(look.on_watch());
    assert_eq!(look.title(), "notes.txt");
    send(&socket, Ask::Toggle, &notes).expect("sends");
    assert!(!look.on_watch());
    assert_eq!(look.take_request(), Some(Request::Close));
    drop(look);
    assert!(!socket.exists(), "its socket goes with it");
}

#[test]
fn what_files_asks_is_shown_only_in_the_home_reached_through_no_link() {
    let home = Folder::new("home");
    let notes = home.file("notes.txt", b"hello");
    let outside = Folder::new("outside");
    let secret = outside.file("passwd", b"root:x:0:0");
    std::os::unix::fs::symlink(&outside.0, home.0.join("elsewhere")).expect("links");
    std::fs::create_dir_all(home.0.join("Sub")).expect("dir");
    let inside = home.file("Sub/photo.png", &png());
    let socket = home.0.join("q.sock");
    let mut look = open(&notes)
        .with_home(home.0.clone())
        .with_socket(Listener::bind(&socket).expect("binds"));
    for refused in [
        PathBuf::from("/etc/hosts"),
        secret.clone(),
        home.0.join("elsewhere/passwd"),
        home.0.join("Sub/../../outside/passwd"),
    ] {
        // Unsendable paths aren't sent at all; the rest are refused.
        let _ = send(&socket, Ask::Show, &refused);
        assert!(!look.on_watch(), "{} is refused", refused.display());
        assert_eq!(look.path(), notes, "it still shows what it showed");
    }
    send(&socket, Ask::Show, &inside).expect("sends");
    assert!(look.on_watch());
    assert_eq!(look.path(), inside);
}

#[test]
fn a_folder_is_listed_at_once_and_its_size_follows_from_its_own_thread() {
    let folder = Folder::new("sized");
    folder.file("a.bin", &[0; 1500]);
    std::fs::create_dir_all(folder.0.join("Sub")).expect("dir");
    folder.file("Sub/b.bin", &[0; 500]);
    let mut look = open(&folder.0);
    let Body::Folder(shown) = look.body() else {
        panic!("a folder's look");
    };
    assert_eq!(shown.names(), [("Sub", "Folder"), ("a.bin", "BIN file")]);
    // The window wakes for the count through the pipe it watches.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !look.watch_fds().is_empty() {
        assert!(std::time::Instant::now() < deadline, "the count ends");
        let fds = look.watch_fds();
        let mut polled: Vec<_> = fds
            .iter()
            .map(|fd| rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN))
            .collect();
        rustix::event::poll(&mut polled, None).expect("polls");
        drop(polled);
        drop(fds);
        look.on_watch();
    }
    let Body::Folder(shown) = look.body() else {
        panic!("a folder's look");
    };
    assert_eq!(
        shown.summary(),
        format!(
            "2 items \u{00B7} {} \u{00B7} Modified just now",
            crate::files_app::size_label(2000)
        )
    );
}

#[test]
fn a_folder_sorts_and_opens_its_folders_in_place_under_the_same_header() {
    let folder = Folder::new("tree");
    folder.file("a.txt", b"a");
    folder.file("b.txt", b"b");
    std::fs::create_dir_all(folder.0.join("Sub")).expect("dir");
    folder.file("Sub/inner.txt", b"inner");
    let mut look = open(&folder.0);
    let (width, height) = WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    let mut click = |look: &mut QuickLook, (x, y): (i32, i32)| {
        look.render(&mut pixmap, &mut labels, width, height);
        look.on_pointer(PointerEvent::Motion { x, y });
        look.on_pointer(PointerEvent::Press { x, y, modifiers: 0 });
        look.on_pointer(PointerEvent::Release { x, y })
    };
    let names = |look: &QuickLook| -> Vec<String> {
        let Body::Folder(shown) = look.body() else {
            panic!("a folder's look");
        };
        shown
            .names()
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect()
    };
    // The header is the one every look has: its close button at the
    // window's top right.
    let right = i32::try_from(width).expect("fits");
    assert!(click(&mut look, (right - 20, HEADER / 2)));
    assert_eq!(look.take_request(), Some(Request::Close));
    // Under it, the table: the first row's chevron, in the left margin beside
    // the icon, opens Sub in place.
    let first_row = HEADER + 32 + 4 + 18;
    assert!(click(&mut look, (16, first_row)));
    assert_eq!(names(&look), ["Sub", "inner.txt", "a.txt", "b.txt"]);
    // The Name column's header sorts the other way, folders still first.
    assert!(click(&mut look, (40, HEADER + 16)));
    assert_eq!(names(&look), ["Sub", "inner.txt", "b.txt", "a.txt"]);
    assert!(look.on_key(KEY_SPACE, true, 0), "Space still closes");
    assert_eq!(look.take_request(), Some(Request::Close));
}
