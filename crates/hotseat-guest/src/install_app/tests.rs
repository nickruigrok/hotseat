use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use hotseat_proto::ColorScheme;

use super::package::{
    InstallAction, PackageInfo, arch_compatible, failure_reason, holds_package_lists, install_args,
    parse_installed_status, parse_package_info,
};
use super::*;
use crate::ui::shell_link::test_info;

const SHOWN: &str = "ripgrep\n14.1.1-1\narm64\n4521\n\
recursively searches directories for a regex pattern\n \
ripgrep is a line-oriented search tool that recursively searches\n \
the current directory for a regex pattern.\n \
.\n \
A second paragraph, left out.\n";

/// The package built for `architecture`, with `installed` and how its
/// version compares with that one.
fn package(architecture: &str, installed: Option<(&str, Ordering)>) -> Package {
    Package {
        path: PathBuf::from("/home/seat/Downloads/ripgrep_14.1.1-1_arm64.deb"),
        info: parse_package_info(&SHOWN.replace("arm64", architecture)).expect("parses"),
        host_architecture: "arm64".to_owned(),
        installed: installed.map(|(version, _)| version.to_owned()),
        action: InstallAction::against(installed.map(|(_, ordering)| ordering)),
    }
}

fn installer(package: Result<Package, String>) -> Installer {
    let link = ShellLink::offline(test_info(ColorScheme::Light));
    Installer::with_package(link, "ripgrep_14.1.1-1_arm64.deb".to_owned(), package)
}

#[test]
fn what_dpkg_deb_shows_is_read() {
    assert_eq!(
        parse_package_info(SHOWN),
        Some(PackageInfo {
            name: "ripgrep".to_owned(),
            version: "14.1.1-1".to_owned(),
            architecture: "arm64".to_owned(),
            installed_size: Some(4521 * 1024),
            summary: "recursively searches directories for a regex pattern".to_owned(),
            description: "ripgrep is a line-oriented search tool that recursively searches \
                          the current directory for a regex pattern."
                .to_owned(),
        })
    );
    let bare = parse_package_info("tool\n1.0\nall\n\n").expect("parses");
    assert_eq!(bare.installed_size, None);
    assert_eq!(bare.summary, "");
    assert_eq!(bare.description, "");
    // Not a package's name, or fields missing.
    assert_eq!(parse_package_info("-rf\n1.0\nall\n1\nx\n"), None);
    assert_eq!(parse_package_info("Tool\n1.0\nall\n1\nx\n"), None);
    assert_eq!(parse_package_info("tool\n\nall\n1\nx\n"), None);
    assert_eq!(parse_package_info("tool\n1.0\n"), None);
    assert_eq!(parse_package_info(""), None);
}

#[test]
fn only_an_installed_package_has_a_version_installed() {
    assert_eq!(
        parse_installed_status("install ok installed\t14.0.3-1\n"),
        Some("14.0.3-1".to_owned())
    );
    assert_eq!(
        parse_installed_status("hold ok installed\t2.0\n"),
        Some("2.0".to_owned())
    );
    assert_eq!(
        parse_installed_status("deinstall ok config-files\t1.0\n"),
        None
    );
    assert_eq!(parse_installed_status("unknown ok not-installed\t\n"), None);
    assert_eq!(parse_installed_status(""), None);
}

#[test]
fn a_package_runs_on_its_own_architecture_or_any() {
    assert!(arch_compatible("arm64", "arm64"));
    assert!(arch_compatible("all", "amd64"));
    assert!(!arch_compatible("amd64", "arm64"));
    assert!(!arch_compatible("i386", "amd64"));
}

#[test]
fn package_lists_are_told_by_their_names() {
    let names = |names: &[&str]| names.iter().map(OsString::from).collect::<Vec<_>>();
    assert!(!holds_package_lists(names(&[])));
    assert!(!holds_package_lists(names(&[
        "lock", "partial", "auxfiles"
    ])));
    assert!(holds_package_lists(names(&[
        "deb.debian.org_debian_dists_trixie_main_binary-arm64_Packages.lz4"
    ])));
    assert!(holds_package_lists(names(&[
        "deb.debian.org_debian_dists_trixie_InRelease"
    ])));
}

#[test]
fn a_failure_is_told_by_apts_first_error() {
    let output = "Reading package lists...\n\
                  Some packages could not be installed.\n\
                  E: Unable to correct problems, you have held broken packages.\n\
                  E: The following information may help.\n";
    assert_eq!(
        failure_reason(output),
        "Unable to correct problems, you have held broken packages."
    );
    assert_eq!(
        failure_reason("sudo: a password is required\n\n"),
        "sudo: a password is required"
    );
    assert_eq!(failure_reason(""), "apt-get stopped without saying why");
    let long = format!("E: {}", "é".repeat(300));
    assert_eq!(failure_reason(&long).chars().count(), 201);
}

#[test]
fn a_package_for_this_machine_installs_updates_reinstalls_or_downgrades() {
    let view = installer(Ok(package("arm64", None)));
    assert_eq!(view.title(), "Install ripgrep");
    assert_eq!(
        view.buttons(),
        [("Cancel", Action::Close), ("Install", Action::Install)]
    );
    assert_eq!(view.status(), None);
    let view = installer(Ok(package("all", Some(("14.1.1-1", Ordering::Equal)))));
    assert_eq!(view.buttons()[1], ("Reinstall", Action::Install));
    assert_eq!(
        view.status(),
        Some(("Installed (version 14.1.1-1)".to_owned(), false))
    );
    let view = installer(Ok(package("arm64", Some(("13.0.0-2", Ordering::Greater)))));
    assert_eq!(view.buttons()[1], ("Update", Action::Install));
    let view = installer(Ok(package("arm64", Some(("15.0.0-1", Ordering::Less)))));
    assert_eq!(view.buttons()[1], ("Downgrade", Action::Install));
}

#[test]
fn apt_get_reinstalls_or_downgrades_only_when_asked() {
    let path = PathBuf::from("/home/seat/Downloads/ripgrep_14.1.1-1_arm64.deb");
    let args = |action| {
        install_args(&path, action)
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    let common = [
        "install",
        "-y",
        "-o",
        "Dpkg::Options::=--force-confdef",
        "-o",
        "Dpkg::Options::=--force-confold",
    ];
    let with = |extra: &[&str]| {
        common
            .iter()
            .chain(extra)
            .chain(&["--", "/home/seat/Downloads/ripgrep_14.1.1-1_arm64.deb"])
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(args(InstallAction::Install), with(&[]));
    assert_eq!(args(InstallAction::Update), with(&[]));
    assert_eq!(args(InstallAction::Reinstall), with(&["--reinstall"]));
    assert_eq!(
        args(InstallAction::Downgrade),
        with(&["--allow-downgrades"])
    );
    assert_eq!(
        install_args(&path, InstallAction::Install).last(),
        Some(&OsStr::new(
            "/home/seat/Downloads/ripgrep_14.1.1-1_arm64.deb"
        ))
    );
}

#[test]
fn a_package_for_another_machine_or_unread_only_closes() {
    let mut view = installer(Ok(package("amd64", None)));
    assert_eq!(view.buttons(), [("Close", Action::Close)]);
    assert_eq!(
        view.status(),
        Some((
            "This package is built for amd64, but this machine is arm64.".to_owned(),
            true
        ))
    );
    // Enter installs nothing.
    assert!(view.on_key(KEY_ENTER, true, 0));
    assert_eq!(view.stage(), &Stage::Ready);
    assert!(view.on_key(KEY_ESC, true, 0));
    assert_eq!(view.take_request(), Some(Request::Close));

    let view = installer(Err("This package is damaged or can't be read.".to_owned()));
    assert_eq!(view.title(), "Package Installer");
    assert_eq!(view.buttons(), [("Close", Action::Close)]);
    assert_eq!(
        view.status(),
        Some(("This package is damaged or can't be read.".to_owned(), true))
    );
}

#[test]
fn a_file_that_isnt_a_package_is_refused_before_anything_runs() {
    let dir = std::env::temp_dir().join(format!("hotseat-install-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("made");
    let text = dir.join("notes.txt");
    std::fs::write(&text, "").expect("written");
    let folder = dir.join("folder.deb");
    std::fs::create_dir_all(&folder).expect("made");
    // `apt-get` would take this one for a package's name.
    let shouting = dir.join("tool.DEB");
    std::fs::write(&shouting, "").expect("written");
    for path in [text, folder, shouting, dir.join("missing.deb")] {
        assert!(Package::read(&path).is_err(), "{}", path.display());
    }
    std::fs::remove_dir_all(&dir).expect("removed");
}

#[test]
fn a_failed_install_shows_and_copies_its_full_reason() {
    let reason = "The following packages have unmet dependencies: ripgrep : Depends: libc6 (>= 2.99) but 2.41 is installed";
    let mut view = installer(Ok(package("arm64", None))).with_stage(Stage::Failed(reason.into()));
    assert_eq!(view.status(), Some((reason.to_owned(), true)));
    let mut labels = LabelCache::new(crate::shell::TextRenderer::bitmap());
    let lines = wrap(&mut labels, reason, CAPTION, 380, NOTICE_LINES);
    assert!(lines.len() >= 2, "wraps onto multiple lines: {lines:?}");
    assert!(view.on_key(KEY_C, true, CONTROL));
    assert_eq!(
        view.take_request(),
        Some(Request::Copy(Copied::Text(reason.to_owned())))
    );
}

#[test]
fn only_one_package_that_the_system_doesnt_need_is_uninstalled() {
    use super::package::{needed_by_system, owning_package};
    let entry = "/usr/share/applications/draw.desktop";
    let owner = |owners: &str| owning_package(owners, Path::new(entry));
    assert_eq!(owner(&format!("draw: {entry}\n")), Ok("draw".to_owned()));
    assert_eq!(
        owner(&format!("draw:amd64: {entry}\n")),
        Ok("draw".to_owned())
    );
    for refused in [
        String::new(),
        format!("draw, paint: {entry}\n"),
        format!("draw: {entry}\npaint: {entry}\n"),
        format!("-rf: {entry}\n"),
        format!("Draw: {entry}\n"),
        "draw: /usr/share/applications/other.desktop\n".to_owned(),
        "dpkg-query: no path found matching pattern\n".to_owned(),
    ] {
        assert!(owner(&refused).is_err(), "{refused}");
    }
    assert!(needed_by_system("yes\noptional\n"));
    assert!(needed_by_system("\nrequired\n"));
    assert!(needed_by_system("no\nimportant\n"));
    assert!(!needed_by_system("\noptional\n"));
    assert!(!needed_by_system("no\nstandard\n"));
}
