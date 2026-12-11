use std::os::unix::fs::PermissionsExt;

use hotseat_proto::ColorScheme;

use super::*;
use crate::shell::TextRenderer;
use crate::ui::shell_link::test_info;
use crate::wayland::keys::{KEY_A, KEY_SPACE};

/// A fresh folder, deleted when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-editor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("dir");
        Self(path)
    }

    /// The names in the folder, sorted.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .expect("lists")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o7777
}

fn open(path: Option<PathBuf>, files_dir: &Path) -> TextEditor {
    let mut info = test_info(ColorScheme::Light);
    info.files_dir = files_dir.to_path_buf();
    let mut editor = TextEditor::new(ShellLink::offline(info), path);
    render(&mut editor);
    editor
}

fn render(editor: &mut TextEditor) {
    let (width, height) = WINDOW_SIZE;
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    let mut labels = LabelCache::new(TextRenderer::bitmap());
    editor.render(&mut pixmap, &mut labels, width, height);
}

fn type_keys(editor: &mut TextEditor, keys: &[u32]) {
    for &key in keys {
        assert!(editor.on_key(key, true, 0), "types");
    }
}

#[test]
fn a_save_replaces_the_file_whole_keeping_its_permissions() {
    let folder = Folder::new("save");
    let notes = folder.0.join("notes.txt");
    std::fs::write(&notes, "old").expect("writes");
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    save(&notes, b"new text").expect("saves");
    assert_eq!(std::fs::read_to_string(&notes).expect("reads"), "new text");
    assert_eq!(mode(&notes), 0o600, "keeps its permissions");

    let fresh = folder.0.join("fresh.txt");
    save(&fresh, b"made").expect("saves a new file");
    assert_eq!(mode(&fresh), 0o644);
    assert_eq!(
        folder.names(),
        ["fresh.txt", "notes.txt"],
        "nothing left beside them"
    );
}

#[test]
fn a_save_refuses_a_link_or_a_folder_where_the_file_was() {
    let folder = Folder::new("links");
    let target = folder.0.join("target.txt");
    std::fs::write(&target, "kept").expect("writes");
    let link = folder.0.join("link.txt");
    std::os::unix::fs::symlink(&target, &link).expect("link");
    assert!(save(&link, b"through the link").is_err());
    assert_eq!(std::fs::read_to_string(&target).expect("reads"), "kept");
    assert!(
        link.symlink_metadata()
            .expect("still there")
            .file_type()
            .is_symlink()
    );
    std::fs::create_dir(folder.0.join("folder")).expect("dir");
    assert!(save(&folder.0.join("folder"), b"x").is_err());
    assert!(save(&folder.0.join("missing/file.txt"), b"x").is_err());
    assert_eq!(
        folder.names(),
        ["folder", "link.txt", "target.txt"],
        "no file left behind"
    );
}

#[test]
fn ctrl_s_saves_and_the_dot_and_status_follow() {
    let folder = Folder::new("ctrl-s");
    let notes = folder.0.join("notes.txt");
    std::fs::write(&notes, "hello\nworld").expect("writes");
    let mut editor = open(Some(notes.clone()), &folder.0);
    assert_eq!(
        editor.position().as_deref(),
        Some("Ln 1, Col 1 \u{00B7} 2 lines \u{00B7} UTF-8")
    );
    type_keys(&mut editor, &[KEY_A, KEY_S]);
    assert!(editor.dirty());
    assert_eq!(
        editor.position().as_deref(),
        Some("Ln 1, Col 3 \u{00B7} 2 lines \u{00B7} UTF-8")
    );
    assert!(editor.on_key(KEY_S, true, CONTROL));
    assert!(!editor.dirty());
    assert_eq!(
        std::fs::read_to_string(&notes).expect("reads"),
        "ashello\nworld"
    );
    let until = editor.deadline().expect("Saved shows for a while");
    assert!(
        !editor.on_deadline(
            until
                .checked_sub(Duration::from_millis(1))
                .expect("a moment before")
        )
    );
    assert!(editor.on_deadline(until));
    assert_eq!(editor.deadline(), None, "then nothing wakes the window");
}

#[test]
fn an_untitled_text_is_saved_into_documents_under_a_free_name() {
    let folder = Folder::new("untitled");
    let documents = folder.0.join("Documents");
    std::fs::create_dir_all(&documents).expect("documents");
    std::fs::write(documents.join(UNTITLED), "taken").expect("writes");
    let mut editor = open(None, &folder.0);
    assert_eq!(editor.title(), UNTITLED);
    type_keys(&mut editor, &[KEY_A]);
    assert!(editor.save());
    let path = editor.path().expect("has a file now").to_path_buf();
    assert_eq!(path.parent(), Some(documents.as_path()));
    assert_ne!(label(&path), UNTITLED, "the taken name is left alone");
    assert_eq!(editor.title(), label(&path));
    assert_eq!(std::fs::read_to_string(&path).expect("reads"), "a");
    assert_eq!(
        std::fs::read_to_string(documents.join(UNTITLED)).expect("reads"),
        "taken"
    );
}

#[test]
fn a_dropped_file_opens_in_place_after_unsaved_changes_are_answered() {
    let folder = Folder::new("dropped");
    let notes = folder.0.join("notes.txt");
    let dropped = folder.0.join("dropped.md");
    std::fs::write(&notes, "text").expect("writes");
    std::fs::write(&dropped, "# dropped").expect("writes");
    let mut editor = open(Some(notes.clone()), &folder.0);
    const { assert!(!TextEditor::TAKES_MOVES, "a drop is only ever copied") };

    assert!(editor.on_drop(0, 0, vec![dropped.clone()], DropAction::Copy));
    assert_eq!(
        editor.path(),
        Some(dropped.as_path()),
        "clean, it opens at once"
    );
    assert_eq!(editor.title(), "dropped.md");

    type_keys(&mut editor, &[KEY_A]);
    assert!(editor.on_drop(0, 0, vec![notes.clone()], DropAction::Copy));
    assert!(
        editor.asks_to_save(),
        "unsaved changes are asked about first"
    );
    assert_eq!(editor.path(), Some(dropped.as_path()));
    assert!(editor.on_key(KEY_ESC, true, 0), "Escape keeps the text");
    assert_eq!(editor.path(), Some(dropped.as_path()));
    assert!(editor.dirty());

    assert!(editor.on_drop(0, 0, vec![notes.clone()], DropAction::Copy));
    editor.act(Action::GuardDiscard, (0, 0));
    assert_eq!(
        editor.path(),
        Some(notes.as_path()),
        "let go, the drop opens"
    );
    assert!(!editor.dirty());
    assert_eq!(editor.take_request(), None, "and the window stays");
    assert_eq!(
        std::fs::read_to_string(&dropped).expect("reads"),
        "# dropped",
        "not saved"
    );
}

#[test]
fn closing_unsaved_changes_asks_first() {
    let folder = Folder::new("guard");
    let notes = folder.0.join("notes.txt");
    std::fs::write(&notes, "text").expect("writes");

    let mut clean = open(Some(notes.clone()), &folder.0);
    assert!(clean.on_close(), "nothing to lose closes at once");
    assert!(clean.on_key(KEY_W, true, CONTROL));
    assert_eq!(clean.take_request(), Some(Request::Close));

    let mut editor = open(Some(notes.clone()), &folder.0);
    type_keys(&mut editor, &[KEY_A]);
    assert!(!editor.on_close(), "the titlebar's close asks");
    assert!(editor.asks_to_save());
    assert!(editor.on_key(KEY_ESC, true, 0), "Escape cancels");
    assert!(!editor.asks_to_save());
    assert_eq!(editor.take_request(), None);
    assert!(editor.on_key(KEY_W, true, CONTROL), "Ctrl+W asks too");
    assert!(editor.asks_to_save());
    assert!(
        !editor.on_key(KEY_SPACE, true, 0),
        "the text waits for the answer"
    );
    editor.act(Action::GuardDiscard, (0, 0));
    assert_eq!(editor.take_request(), Some(Request::Close));
    assert_eq!(
        std::fs::read_to_string(&notes).expect("reads"),
        "text",
        "not saved"
    );

    let mut editor = open(Some(notes.clone()), &folder.0);
    type_keys(&mut editor, &[KEY_S]);
    editor.on_close();
    assert!(editor.on_key(KEY_ENTER, true, 0), "Enter saves");
    assert_eq!(editor.take_request(), Some(Request::Close));
    assert_eq!(std::fs::read_to_string(&notes).expect("reads"), "stext");
}

#[test]
fn a_failed_save_keeps_the_window_open() {
    let folder = Folder::new("failed");
    // A file where the home's Documents would be made: nowhere to save.
    std::fs::write(folder.0.join("gone"), "").expect("writes");
    let mut editor = open(None, &folder.0.join("gone"));
    type_keys(&mut editor, &[KEY_A]);
    editor.on_close();
    editor.act(Action::GuardSave, (0, 0));
    assert_eq!(editor.take_request(), None, "stays open with the text");
    assert!(editor.dirty());
    assert!(matches!(editor.status, Some(Status::Failed(_))));
    render(&mut editor);
}

#[test]
fn a_file_that_isnt_text_isnt_edited() {
    let folder = Folder::new("binary");
    let binary = folder.0.join("blob.txt");
    std::fs::write(&binary, b"a\0b").expect("writes");
    let mut editor = open(Some(binary.clone()), &folder.0);
    assert_eq!(editor.document().err(), Some(TextError::Binary));
    assert!(!editor.save());
    assert!(!editor.on_key(KEY_A, true, 0));
    assert!(editor.on_close());
    assert_eq!(std::fs::read(&binary).expect("reads"), b"a\0b");

    let missing = folder.0.join("new.md");
    let editor = open(Some(missing), &folder.0);
    assert_eq!(
        editor
            .document()
            .map(|view| view.buffer().text().to_owned()),
        Ok(String::new())
    );
    assert_eq!(editor.title(), "new.md");
}

#[test]
fn saving_a_dropped_staged_file_writes_durably_to_documents() {
    let folder = Folder::new("staged-drop");
    let drops = folder.0.join(".cache/hotseat-drops");
    std::fs::create_dir_all(&drops).expect("drops");
    let staged = drops.join("notes.txt");
    std::fs::write(&staged, "draft").expect("writes");

    let mut editor = open(None, &folder.0);
    assert!(editor.on_drop(40, 80, vec![staged.clone()], DropAction::Copy));
    assert_eq!(editor.title(), "notes.txt");
    type_keys(&mut editor, &[KEY_A]);
    assert!(editor.save());

    let durable = folder.0.join("Documents/notes.txt");
    assert_eq!(editor.path(), Some(durable.as_path()));
    assert_eq!(
        std::fs::read_to_string(&durable).expect("durable"),
        "adraft"
    );
    assert_eq!(
        std::fs::read_to_string(&staged).expect("staged left untouched"),
        "draft"
    );
}
