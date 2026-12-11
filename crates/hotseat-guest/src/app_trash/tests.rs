use std::fs;

use super::*;

/// A fresh home, and a folder beside it, removed after the test.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-app-trash-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("home")).expect("mkdir");
        Self(path)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Draw\nExec=draw\nIcon=draw\n";

#[test]
fn a_packages_app_is_hidden_while_its_entrys_copy_is_in_the_trash() {
    let dir = Home::new("package");
    let home = dir.home();
    let system = dir.0.join("system");
    fs::create_dir_all(&system).expect("mkdir");
    fs::write(system.join("draw.desktop"), ENTRY).expect("writes");

    hide_package(&home, "draw", &system.join("draw.desktop")).expect("hidden");
    let own = home.join(".local/share/applications/draw.desktop");
    assert_eq!(fs::read_to_string(&own).expect("reads"), HIDDEN);
    let items = trash::list_trash(&home).expect("lists");
    let [item] = items.as_slice() else {
        panic!("one item: {items:?}");
    };
    let copy = trash::files_dir(&home).join(&item.name);
    assert_eq!(
        fs::read_to_string(copy).expect("reads"),
        ENTRY,
        "shown as the app"
    );
    let app = trashed_app(&home, item).expect("an app");
    assert_eq!(
        app,
        TrashedApp {
            id: "draw".to_owned(),
            package: true
        }
    );
    // Hidden twice, its name is taken.
    assert!(hide_package(&home, "draw", &system.join("draw.desktop")).is_err());

    unhide(&home, "draw").expect("shown");
    assert!(!own.exists());
    assert_eq!(trashed_app(&home, item).map(|app| app.package), Some(false));
    // The person's own entry is never taken for what hid it.
    fs::write(&own, ENTRY).expect("writes");
    unhide(&home, "draw").expect("nothing to do");
    assert!(own.exists());
    for id in ["", "../escape", ".hidden"] {
        assert!(
            hide_package(&home, id, &system.join("draw.desktop")).is_err(),
            "{id}"
        );
    }
}

#[test]
fn the_persons_own_entry_in_the_trash_is_their_app_and_nothing_else_is() {
    let dir = Home::new("own");
    let home = dir.home();
    let applications = home.join(".local/share/applications");
    fs::create_dir_all(&applications).expect("mkdir");
    fs::write(applications.join("notes.desktop"), ENTRY).expect("writes");
    fs::write(home.join("notes.desktop"), ENTRY).expect("writes");
    trash::move_to_trash(&home, &applications.join("notes.desktop")).expect("trashed");
    trash::move_to_trash(&home, &home.join("notes.desktop")).expect("trashed");
    let mut apps: Vec<Option<TrashedApp>> = trash::list_trash(&home)
        .expect("lists")
        .iter()
        .map(|item| trashed_app(&home, item))
        .collect();
    apps.sort_by_key(Option::is_none);
    assert_eq!(
        apps,
        [
            Some(TrashedApp {
                id: "notes".to_owned(),
                package: false
            }),
            None
        ]
    );
}

#[test]
fn an_apps_folders_are_cleared_but_never_a_shared_one_or_through_a_link() {
    let dir = Home::new("sweep");
    let home = dir.home();
    let outside = dir.0.join("outside");
    fs::create_dir_all(outside.join("kept")).expect("mkdir");
    for data in [".config", ".cache", ".local/share"] {
        fs::create_dir_all(home.join(data).join("org.example.Draw/deep")).expect("mkdir");
    }
    fs::create_dir_all(home.join(".local/share/Trash/files")).expect("mkdir");
    fs::write(home.join(".config/draw"), "a file of that name").expect("writes");
    std::os::unix::fs::symlink(&outside, home.join(".config/linked")).expect("symlink");

    sweep_data(
        &home,
        &[
            "org.example.Draw",
            "Trash",
            "linked",
            "draw",
            "..",
            ".config",
            "",
        ],
    );
    for data in [".config", ".cache", ".local/share"] {
        assert!(!home.join(data).join("org.example.Draw").exists(), "{data}");
    }
    assert!(home.join(".local/share/Trash/files").is_dir(), "shared");
    assert!(
        home.join(".config/draw").is_file(),
        "only a folder is cleared"
    );
    assert!(outside.join("kept").is_dir(), "never through a link");
    assert!(home.join(".config").is_dir() && home.join(".cache").is_dir());
}
