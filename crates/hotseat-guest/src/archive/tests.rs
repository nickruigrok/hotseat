use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};
use lzma_rust2::{XzOptions, XzWriter};
use tar::{EntryType, Header};

use super::*;

/// A folder of its own for each test, removed after it.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("hotseat-archive-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("mkdir");
        Self(path)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, bytes).expect("writes");
        path
    }

    /// Its names, sorted, hidden ones included.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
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

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One entry of a test archive: its path as given, even an unsafe one.
struct Item<'a> {
    path: &'a str,
    kind: EntryType,
    mode: u32,
    data: &'a [u8],
    link: &'a str,
}

const fn file<'a>(path: &'a str, data: &'a [u8]) -> Item<'a> {
    Item {
        path,
        kind: EntryType::Regular,
        mode: 0o644,
        data,
        link: "",
    }
}

const fn folder(path: &str) -> Item<'_> {
    Item {
        path,
        kind: EntryType::Directory,
        mode: 0o755,
        data: b"",
        link: "",
    }
}

const fn link<'a>(path: &'a str, target: &'a str) -> Item<'a> {
    Item {
        path,
        kind: EntryType::Symlink,
        mode: 0o777,
        data: b"",
        link: target,
    }
}

/// A tar archive of `items`, their names written as they are.
fn tar_of(items: &[Item<'_>]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for item in items {
        let mut header = Header::new_gnu();
        header.as_old_mut().name[..item.path.len()].copy_from_slice(item.path.as_bytes());
        header.as_old_mut().linkname[..item.link.len()].copy_from_slice(item.link.as_bytes());
        header.set_entry_type(item.kind);
        header.set_mode(item.mode);
        header.set_size(item.data.len() as u64);
        header.set_cksum();
        builder.append(&header, item.data).expect("appends");
    }
    builder.into_inner().expect("tar")
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).expect("compresses");
    encoder.finish().expect("gzip")
}

fn zstd_of(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(bytes, 1).expect("zstd")
}

fn xz_of(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = XzWriter::new(Vec::new(), XzOptions::with_preset(1)).expect("xz");
    encoder.write_all(bytes).expect("compresses");
    encoder.finish().expect("xz")
}

fn bzip2_of(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    encoder.write_all(bytes).expect("compresses");
    encoder.finish().expect("bzip2")
}

/// One entry of a test zip archive.
struct ZipItem<'a> {
    name: &'a [u8],
    data: &'a [u8],
    deflate: bool,
    /// A Unix mode, file type included; `None` for an archive made
    /// elsewhere.
    unix: Option<u32>,
    flags: u16,
}

const fn zip_file<'a>(name: &'a str, data: &'a [u8], deflate: bool) -> ZipItem<'a> {
    ZipItem {
        name: name.as_bytes(),
        data,
        deflate,
        unix: None,
        flags: 0,
    }
}

/// A Unix symbolic link at `name` to `target` in a zip archive.
const fn zip_link<'a>(name: &'a str, target: &'a str) -> ZipItem<'a> {
    ZipItem {
        unix: Some(0o120_777),
        ..zip_file(name, target.as_bytes(), false)
    }
}

/// A zip archive of `items`; `declared` changes each entry's declared
/// size, as a lying archive would.
fn zip_with(items: &[ZipItem<'_>], declared: impl Fn(u64) -> u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for item in items {
        let offset = u32::try_from(out.len()).expect("small");
        let mut crc = flate2::Crc::new();
        crc.update(item.data);
        let stored = if item.deflate {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(item.data).expect("deflates");
            encoder.finish().expect("deflate")
        } else {
            item.data.to_vec()
        };
        let method: u16 = if item.deflate { 8 } else { 0 };
        let size = u32::try_from(declared(item.data.len() as u64)).expect("small");
        let compressed = u32::try_from(stored.len()).expect("small");
        let name_len = u16::try_from(item.name.len()).expect("short");
        // The local header.
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        for value in [20_u16, item.flags, method, 0, 0] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        for value in [crc.sum(), compressed, size] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(item.name);
        out.extend_from_slice(&stored);
        // Its central directory entry.
        let made_by: u16 = if item.unix.is_some() {
            3 << 8 | 0x14
        } else {
            0x14
        };
        directory.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        for value in [made_by, 20, item.flags, method, 0, 0] {
            directory.extend_from_slice(&value.to_le_bytes());
        }
        for value in [crc.sum(), compressed, size] {
            directory.extend_from_slice(&value.to_le_bytes());
        }
        for value in [name_len, 0, 0, 0, 0] {
            directory.extend_from_slice(&value.to_le_bytes());
        }
        directory.extend_from_slice(&(item.unix.unwrap_or(0) << 16).to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(item.name);
    }
    let start = u32::try_from(out.len()).expect("small");
    let len = u32::try_from(directory.len()).expect("small");
    let count = u16::try_from(items.len()).expect("few");
    out.extend_from_slice(&directory);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    for value in [0_u16, 0, count, count] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn zip_of(items: &[ZipItem<'_>]) -> Vec<u8> {
    zip_with(items, |size| size)
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).expect("reads")
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("stat")
        .permissions()
        .mode()
        & 0o7777
}

/// Extracts `archive` within small limits, as a bomb would meet them.
fn extract_small(archive: &Path, bytes: u64) -> Result<PathBuf> {
    let limits = Limits { bytes, entries: 8 };
    extract_within(archive, limits, &AtomicBool::new(false), &mut |_| {})
}

#[test]
fn a_tar_gz_of_one_folder_extracts_as_that_folder_with_its_modes() {
    let dir = Dir::new("tar-gz-one");
    let tool = Item {
        mode: 0o4755,
        ..file("tool-1.0/bin/tool", b"#!/bin/sh\n")
    };
    let archive = dir.write(
        "tool-1.0-linux-x64.tar.gz",
        &gzip(&tar_of(&[
            folder("tool-1.0/"),
            folder("tool-1.0/bin/"),
            tool,
            file("tool-1.0/README", b"read me"),
        ])),
    );
    let out = extract(&archive).expect("extracts");

    assert_eq!(out, dir.0.join("tool-1.0"));
    assert_eq!(read(&out.join("README")), "read me");
    assert_eq!(
        mode(&out.join("bin/tool")),
        0o755,
        "executable, never setuid"
    );
    assert_eq!(
        dir.names(),
        ["tool-1.0", "tool-1.0-linux-x64.tar.gz"],
        "no staging left"
    );
}

#[test]
fn several_items_extract_to_a_folder_named_after_the_archive_numbered_when_taken() {
    let dir = Dir::new("tgz-several");
    let archive = dir.write(
        "notes.tgz",
        &gzip(&tar_of(&[
            file("a.txt", b"a"),
            folder("docs/"),
            file("docs/b.txt", b"b"),
            // macOS's metadata is left out.
            file("__MACOSX/._a.txt", b"junk"),
        ])),
    );
    fs::create_dir(dir.0.join("notes")).expect("taken");
    let out = extract(&archive).expect("extracts");

    assert_eq!(out, dir.0.join("notes 2"));
    assert_eq!(read(&out.join("a.txt")), "a");
    assert_eq!(read(&out.join("docs/b.txt")), "b");
    assert!(!out.join("__MACOSX").exists());
    assert_eq!(mode(&out), 0o755);
    let again = extract(&archive).expect("extracts again");
    assert_eq!(again, dir.0.join("notes 3"));
}

#[test]
fn every_compressed_and_plain_tar_archive_extracts_by_any_of_its_names() {
    let dir = Dir::new("tar-kinds");
    let tar = tar_of(&[folder("pkg/"), file("pkg/x", b"x")]);
    let names = [
        ("1.tar.zst", zstd_of(&tar)),
        ("2.TZST", zstd_of(&tar)),
        ("3.tar", tar.clone()),
        ("4.tar.xz", xz_of(&tar)),
        ("5.TXZ", xz_of(&tar)),
        ("6.tar.bz2", bzip2_of(&tar)),
        ("7.tbz2", bzip2_of(&tar)),
    ];
    for (name, bytes) in &names {
        let out = extract(&dir.write(name, bytes)).expect(name);
        assert_eq!(read(&out.join("x")), "x", "{name}");
    }
    let mut expected: Vec<String> = names.iter().map(|(name, _)| (*name).to_owned()).collect();
    expected.push("pkg".to_owned());
    expected.extend((2..=names.len()).map(|n| format!("pkg {n}")));
    expected.sort();
    assert_eq!(dir.names(), expected);
}

#[test]
fn a_single_compressed_file_extracts_beside_its_archive() {
    let dir = Dir::new("single");
    let cases = [
        ("data.json.gz", gzip(b"{}"), "data.json", "{}"),
        ("data.json.zst", zstd_of(b"[]"), "data 2.json", "[]"),
        ("notes.txt.xz", xz_of(b"xz"), "notes.txt", "xz"),
        ("notes.txt.bz2", bzip2_of(b"bz2"), "notes 2.txt", "bz2"),
    ];
    for (name, bytes, out, text) in cases {
        let archive = dir.write(name, &bytes);
        assert_eq!(extract(&archive).expect(name), dir.0.join(out));
        assert_eq!(read(&dir.0.join(out)), text);
    }
}

#[test]
fn several_concatenated_streams_extract_as_one_file() {
    let dir = Dir::new("streams");
    for (name, bytes) in [
        ("both.xz", [xz_of(b"one "), xz_of(b"two")].concat()),
        ("both.bz2", [bzip2_of(b"one "), bzip2_of(b"two")].concat()),
    ] {
        let out = extract(&dir.write(name, &bytes)).expect(name);
        assert_eq!(read(&out), "one two", "{name}");
    }
}

#[test]
fn an_xz_that_needs_too_much_memory_is_refused_before_it_allocates() {
    let mut xz = xz_of(b"x");
    // The block header after the 12-byte stream header: its size, then its
    // LZMA2 filter (0x21) with one byte of properties, the dictionary's
    // size, here set to 3 GiB, and its CRC-32 at its end.
    let len = (usize::from(xz[12]) + 1) * 4;
    let header = 12..12 + len - 4;
    let filter = xz[header.clone()]
        .windows(2)
        .position(|pair| pair == [0x21, 0x01])
        .expect("an LZMA2 filter");
    xz[12 + filter + 2] = 39;
    let mut crc = flate2::Crc::new();
    crc.update(&xz[header.clone()]);
    xz[header.end..header.end + 4].copy_from_slice(&crc.sum().to_le_bytes());
    refused("huge.xz", &xz, |error| {
        matches!(error, ExtractError::Method)
    });
}

#[test]
fn zip_archives_extract_stored_and_deflated_with_unix_modes() {
    let dir = Dir::new("zip");
    let script = ZipItem {
        unix: Some(0o100_755),
        ..zip_file("app/run.sh", b"#!/bin/sh\necho hi\n", true)
    };
    let archive = dir.write(
        "app.zip",
        &zip_of(&[
            zip_file("app/", b"", false),
            zip_file("app/stored.txt", b"stored", false),
            zip_file("app\\deflated.txt", &b"deflated ".repeat(100), true),
            script,
            zip_file("__MACOSX/app/._run.sh", b"junk", false),
        ]),
    );
    let out = extract(&archive).expect("extracts");

    assert_eq!(out, dir.0.join("app"));
    assert_eq!(read(&out.join("stored.txt")), "stored");
    assert_eq!(read(&out.join("deflated.txt")), "deflated ".repeat(100));
    assert_eq!(mode(&out.join("run.sh")), 0o755);
    assert_eq!(mode(&out.join("stored.txt")), 0o644);
    assert_eq!(dir.names(), ["app", "app.zip"]);

    let loose = dir.write(
        "loose.zip",
        &zip_of(&[zip_file("a", b"1", false), zip_file("b", b"2", true)]),
    );
    let out = extract(&loose).expect("extracts");
    assert_eq!(out, dir.0.join("loose"));
    assert_eq!(read(&out.join("b")), "2");
}

#[test]
fn links_inside_the_archive_are_kept_and_hard_links_copied() {
    let dir = Dir::new("links");
    let hard = Item {
        kind: EntryType::Link,
        link: "node/lib/cli.js",
        ..file("node/bin/copy.js", b"")
    };
    let archive = dir.write(
        "node.tar.gz",
        &gzip(&tar_of(&[
            // A link may come before what it names.
            link("node/bin/npm", "../lib/cli.js"),
            file("node/lib/cli.js", b"cli"),
            link("node/latest", "lib"),
            link("node/bin/via", "../latest/cli.js"),
            hard,
        ])),
    );
    let out = extract(&archive).expect("extracts");

    assert_eq!(
        fs::read_link(out.join("bin/npm")).expect("link"),
        Path::new("../lib/cli.js")
    );
    assert_eq!(read(&out.join("bin/npm")), "cli");
    assert_eq!(read(&out.join("bin/via")), "cli");
    assert_eq!(read(&out.join("bin/copy.js")), "cli");
    assert!(
        !fs::symlink_metadata(out.join("bin/copy.js"))
            .expect("stat")
            .is_symlink()
    );
}

#[test]
fn a_zip_keeps_a_unix_link_inside_it() {
    let dir = Dir::new("zip-link");
    let target = ZipItem {
        unix: Some(0o120_777),
        ..zip_file("lib/current", b"v1", false)
    };
    let archive = dir.write(
        "lib.zip",
        &zip_of(&[zip_file("lib/v1/x", b"x", true), target]),
    );
    let out = extract(&archive).expect("extracts");
    assert_eq!(read(&out.join("current/x")), "x");
}

/// Extracting `bytes` as `name` fails with `expected`, leaving nothing but
/// the archive and `outside` untouched.
fn refused(name: &str, bytes: &[u8], expected: fn(&ExtractError) -> bool) {
    let parent = Dir::new(&format!("refused-{name}"));
    let dir = Dir(parent.0.join("in"));
    fs::create_dir(&dir.0).expect("mkdir");
    let archive = dir.write(name, bytes);
    let error = extract(&archive).expect_err(name);
    assert!(expected(&error), "{name}: {error:?}");
    assert_eq!(dir.names(), [name], "{name}: nothing left behind");
    assert_eq!(parent.names(), ["in"], "{name}: nothing outside");
}

#[test]
fn paths_out_of_the_archive_are_refused_and_leave_nothing() {
    let path = |error: &ExtractError| matches!(error, ExtractError::Path);
    refused(
        "slip.tar",
        &tar_of(&[file("ok", b"1"), file("../evil", b"x")]),
        path,
    );
    refused(
        "deep-slip.tar",
        &tar_of(&[file("a/../../evil", b"x")]),
        path,
    );
    refused("absolute.tar", &tar_of(&[file("/tmp/evil", b"x")]), path);
    refused(
        "slip.zip",
        &zip_of(&[zip_file("../evil", b"x", false)]),
        path,
    );
    refused(
        "back.zip",
        &zip_of(&[zip_file("a\\..\\..\\evil", b"x", true)]),
        path,
    );
    refused(
        "absolute.zip",
        &zip_of(&[zip_file("/evil", b"x", false)]),
        path,
    );
    refused(
        "nul.zip",
        &zip_of(&[ZipItem {
            name: b"a\0b",
            ..zip_file("", b"x", false)
        }]),
        path,
    );
    let too_deep = "d/".repeat(MAX_DEPTH) + "f";
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_size(1);
    builder
        .append_data(&mut header, &too_deep, &b"x"[..])
        .expect("long name");
    refused("deep.tar", &builder.into_inner().expect("tar"), path);
}

#[test]
fn links_that_lead_out_are_refused_and_a_path_through_a_link_too() {
    let link_out = |error: &ExtractError| matches!(error, ExtractError::Link);
    refused("up.tar", &tar_of(&[link("up", "../outside")]), link_out);
    refused(
        "absolute-link.tar",
        &tar_of(&[link("passwd", "/etc/passwd")]),
        link_out,
    );
    refused(
        "root.tar",
        &tar_of(&[folder("a/"), link("a/root", "..")]),
        link_out,
    );
    // Lexically inside, but out once `d/up` is followed.
    refused(
        "chain.tar",
        &tar_of(&[
            folder("d/e/"),
            link("d/up", ".."),
            link("d/e/esc", "../up/../.."),
        ]),
        link_out,
    );
    refused(
        "loop.tar",
        &tar_of(&[link("a", "b"), link("b", "a")]),
        link_out,
    );
    // Written through a link: the folder it would need is the link.
    refused(
        "through.tar",
        &tar_of(&[link("out", "x"), file("out/evil", b"x")]),
        link_out,
    );
    let zip_link = ZipItem {
        unix: Some(0o120_777),
        ..zip_file("escape", b"../../etc", false)
    };
    refused("link.zip", &zip_of(&[zip_link]), link_out);
}

#[test]
fn links_never_leave_a_lone_folder_nor_name_it_by_its_name() {
    let link_out = |error: &ExtractError| matches!(error, ExtractError::Link);
    // The folder lands beside the archive itself, so `..` from it is the
    // archive's own folder.
    refused(
        "escape.tar",
        &tar_of(&[folder("pkg/"), link("pkg/escape", "../outside")]),
        link_out,
    );
    // Even without an explicit folder or file entry before the link.
    refused(
        "link-only-escape.tar",
        &tar_of(&[link("pkg/escape", "../outside")]),
        link_out,
    );
    refused(
        "link-only-escape.zip",
        &zip_of(&[zip_link("pkg/escape", "../outside")]),
        link_out,
    );
    refused(
        "deep-escape.tar",
        &tar_of(&[folder("pkg/sub/"), link("pkg/sub/escape", "../../outside")]),
        link_out,
    );
    // Through its name, which is another folder's once it is renamed.
    refused(
        "by-name.tar",
        &tar_of(&[
            folder("pkg/"),
            file("pkg/file", b"x"),
            link("pkg/link", "../pkg/file"),
        ]),
        link_out,
    );
    refused(
        "by-name.zip",
        &zip_of(&[
            zip_file("pkg/file", b"x", false),
            zip_link("pkg/link", "../pkg/file"),
        ]),
        link_out,
    );
    // Taken, the folder is renamed, and a link inside it still leads to
    // its own file.
    let dir = Dir::new("lone-folder");
    fs::create_dir(dir.0.join("pkg")).expect("taken");
    let archive = dir.write(
        "pkg.tar",
        &tar_of(&[
            folder("pkg/sub/"),
            file("pkg/file", b"own"),
            link("pkg/sub/up", "../file"),
        ]),
    );
    let out = extract(&archive).expect("extracts");
    assert_eq!(out, dir.0.join("pkg 2"));
    assert_eq!(read(&out.join("sub/up")), "own");
}

#[test]
fn a_link_longer_than_a_link_or_than_it_declares_is_refused() {
    let link_out = |error: &ExtractError| matches!(error, ExtractError::Link);
    let long = "a/".repeat(2100) + "x";
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Symlink);
    header.set_mode(0o777);
    header.set_size(0);
    builder
        .append_link(&mut header, "long", &long)
        .expect("gnu long link");
    refused(
        "long-link.tar",
        &builder.into_inner().expect("tar"),
        link_out,
    );
    refused(
        "long-link.zip",
        &zip_of(&[zip_link("lib/current", &long)]),
        link_out,
    );
    // A link that holds more, or less, than it declares is damaged rather
    // than cut off.
    for (name, declared) in [("short.zip", 1), ("long.zip", 3)] {
        refused(
            name,
            &zip_with(&[zip_link("lib/current", "v1")], |_| declared),
            |error| matches!(error, ExtractError::Damaged),
        );
    }
}

#[test]
fn devices_and_pipes_are_refused() {
    let special = |error: &ExtractError| matches!(error, ExtractError::Special);
    for kind in [EntryType::Fifo, EntryType::Char, EntryType::Block] {
        let item = Item {
            kind,
            ..file("dev", b"")
        };
        refused("special.tar", &tar_of(&[item]), special);
    }
    let fifo = ZipItem {
        unix: Some(0o010_644),
        ..zip_file("fifo", b"", false)
    };
    refused("fifo.zip", &zip_of(&[fifo]), special);
}

#[test]
fn a_bomb_stops_at_the_byte_cap_and_leaves_nothing() {
    let dir = Dir::new("bomb");
    let zeros = vec![0; 1024 * 1024];
    let cases = [
        ("zeros.gz", gzip(&zeros)),
        ("zeros.tar.gz", gzip(&tar_of(&[file("big", &zeros)]))),
        ("zeros.xz", xz_of(&zeros)),
        ("zeros.tar.xz", xz_of(&tar_of(&[file("big", &zeros)]))),
        ("zeros.bz2", bzip2_of(&zeros)),
        ("zeros.tar.bz2", bzip2_of(&tar_of(&[file("big", &zeros)]))),
        ("zeros.zip", zip_of(&[zip_file("big", &zeros, true)])),
    ];
    for (name, bytes) in cases {
        let archive = dir.write(name, &bytes);
        assert!(bytes.len() < 64 * 1024, "{name} is small");
        assert!(
            matches!(
                extract_small(&archive, 64 * 1024),
                Err(ExtractError::TooLarge)
            ),
            "{name}"
        );
        fs::remove_file(&archive).expect("removes");
        assert!(dir.names().is_empty(), "{name}: {:?}", dir.names());
    }
    // A zip entry that holds more than it declares is cut off as damaged.
    let lying = dir.write(
        "lying.zip",
        &zip_with(&[zip_file("big", &zeros, true)], |_| 10),
    );
    assert!(matches!(
        extract_small(&lying, 64 * 1024),
        Err(ExtractError::Damaged)
    ));
    // What is left out counts against the bytes all the same.
    let metadata = dir.write(
        "metadata.tar.gz",
        &gzip(&tar_of(&[file("a", b"x"), file("__MACOSX/._a", &zeros)])),
    );
    assert!(matches!(
        extract_small(&metadata, 64 * 1024),
        Err(ExtractError::TooLarge)
    ));
    // As do records that are left out against the count.
    let folders: Vec<Item<'_>> = (0..40).map(|_| folder("./")).collect();
    let dots = dir.write("dots.tar", &tar_of(&folders));
    assert!(matches!(
        extract_small(&dots, 1024),
        Err(ExtractError::TooMany)
    ));
    // Many small items stop at the count.
    let items: Vec<Item<'_>> = ["a", "b", "c", "d", "e", "f", "g", "h", "i"]
        .iter()
        .map(|name| file(name, b"x"))
        .collect();
    let many = dir.write("many.tar", &tar_of(&items));
    assert!(matches!(
        extract_small(&many, 1024),
        Err(ExtractError::TooMany)
    ));
}

#[test]
fn a_folder_or_link_that_holds_data_is_damaged() {
    let damaged = |error: &ExtractError| matches!(error, ExtractError::Damaged);
    let hidden = b"hidden".as_slice();
    let items = [
        Item {
            data: hidden,
            ..folder("d/")
        },
        Item {
            data: hidden,
            ..link("l", "d")
        },
        Item {
            kind: EntryType::Link,
            link: "a",
            ..file("b", hidden)
        },
    ];
    for item in items {
        refused("data.tar", &tar_of(&[file("a", b"x"), item]), damaged);
    }
}

#[test]
fn a_failure_after_the_deepest_folder_leaves_no_staging_folder() {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    let deepest = vec!["d"; MAX_DEPTH].join("/");
    builder
        .append_data(&mut header, &deepest, io::empty())
        .expect("deep folder");
    let mut bytes = builder.into_inner().expect("tar");
    // Its end-of-archive blocks give way to an entry that fails.
    bytes.truncate(bytes.len() - 1024);
    bytes.extend_from_slice(&tar_of(&[file("../evil", b"x")]));
    refused("deepest.tar", &bytes, |error| {
        matches!(error, ExtractError::Path)
    });
}

#[test]
fn a_pipe_named_as_an_archive_is_refused_without_waiting() {
    let dir = Dir::new("pipe");
    let pipe = dir.0.join("stream.tar");
    let made = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    assert!(matches!(extract(&pipe), Err(ExtractError::Unsupported)));
    assert_eq!(dir.names(), ["stream.tar"]);
}

#[test]
fn encrypted_unsupported_and_damaged_archives_are_refused() {
    let encrypted = ZipItem {
        flags: 1,
        ..zip_file("secret", b"x", false)
    };
    refused("secret.zip", &zip_of(&[encrypted]), |error| {
        matches!(error, ExtractError::Encrypted)
    });
    let mut bzip = zip_of(&[zip_file("a", b"x", false)]);
    // The method, in the local header and the central directory.
    let central = bzip.len() - 22 - 47;
    for at in [8, central + 10] {
        bzip[at] = 12;
    }
    refused("bzip.zip", &bzip, |error| {
        matches!(error, ExtractError::Method)
    });
    let mut corrupt = zip_of(&[zip_file("a", b"hello", false)]);
    corrupt[31] = b'j';
    refused("crc.zip", &corrupt, |error| {
        matches!(error, ExtractError::Damaged)
    });
    let tar = tar_of(&[file("a", b"x")]);
    for (name, bytes) in [
        ("truncated.tar.gz", gzip(&tar)),
        ("truncated.tar.xz", xz_of(&tar)),
        ("truncated.tar.bz2", bzip2_of(&tar)),
    ] {
        refused(name, &bytes[..20], |error| {
            matches!(error, ExtractError::Damaged)
        });
    }
    let mut flipped = bzip2_of(&tar);
    let last = flipped.len() - 1;
    flipped[last] ^= 0xff;
    refused("crc.tar.bz2", &flipped, |error| {
        matches!(error, ExtractError::Damaged)
    });
    for name in ["notxz.xz", "notbz2.bz2"] {
        refused(name, b"not compressed", |error| {
            matches!(error, ExtractError::Damaged)
        });
    }
    refused("notazip.zip", b"PK nothing", |error| {
        matches!(error, ExtractError::Damaged)
    });
    refused("empty.tar", &tar_of(&[]), |error| {
        matches!(error, ExtractError::Empty)
    });
    refused("photo.rar", b"Rar!", |error| {
        matches!(error, ExtractError::Unsupported)
    });
}

#[test]
fn a_long_name_in_a_gnu_or_pax_header_is_read() {
    let dir = Dir::new("long");
    let long = format!("pkg/{}/file.txt", "n".repeat(150));
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_size(4);
    header.set_mode(0o644);
    builder
        .append_data(&mut header, &long, &b"gnu!"[..])
        .expect("gnu long name");
    // A PAX header names the next entry.
    let pax_path = format!("pkg/{}/pax.txt", "p".repeat(150));
    let record_body = format!(" path={pax_path}\n");
    let record_len = record_body.len() + 3;
    let record = format!("{record_len}{record_body}");
    assert_eq!(record.len(), record_len);
    let mut pax = Header::new_ustar();
    pax.set_entry_type(EntryType::XHeader);
    pax.set_size(record.len() as u64);
    pax.set_cksum();
    builder.append(&pax, record.as_bytes()).expect("pax");
    let mut short = Header::new_ustar();
    short.set_path("pkg/short").expect("path");
    short.set_size(4);
    short.set_mode(0o644);
    short.set_cksum();
    builder.append(&short, &b"pax!"[..]).expect("entry");
    let archive = dir.write("long.tar", &builder.into_inner().expect("tar"));
    let out = extract(&archive).expect("extracts");

    assert_eq!(read(&dir.0.join(&long)), "gnu!");
    assert_eq!(read(&dir.0.join(&pax_path)), "pax!");
    assert_eq!(out, dir.0.join("pkg"));
}

#[test]
fn an_archive_that_is_a_link_is_refused() {
    let dir = Dir::new("is-link");
    let real = dir.write("real.tar", &tar_of(&[file("a", b"x")]));
    let linked = dir.0.join("linked.tar");
    symlink(&real, &linked).expect("links");
    assert!(extract(&linked).is_err());
    assert_eq!(dir.names(), ["linked.tar", "real.tar"]);
}

#[test]
fn only_the_known_endings_name_a_format() {
    let format = |name: &str| {
        format_of(OsStr::new(name))
            .map(|(format, stem)| (format, stem.into_string().expect("utf-8")))
    };
    let tar = |codec, stem: &str| Some((Format::Tar(codec), stem.to_owned()));
    let single = |codec, stem: &str| Some((Format::Single(codec), stem.to_owned()));
    assert_eq!(format("a.TAR.GZ"), tar(Codec::Gz, "a"));
    assert_eq!(format("a.b.tgz"), tar(Codec::Gz, "a.b"));
    assert_eq!(format("x.tar.zst"), tar(Codec::Zst, "x"));
    assert_eq!(
        format("zen.linux-aarch64.tar.xz"),
        tar(Codec::Xz, "zen.linux-aarch64")
    );
    assert_eq!(format("x.txz"), tar(Codec::Xz, "x"));
    assert_eq!(format("x.Tar.Bz2"), tar(Codec::Bz2, "x"));
    assert_eq!(format("x.tbz2"), tar(Codec::Bz2, "x"));
    assert_eq!(format("x.tar"), tar(Codec::Plain, "x"));
    assert_eq!(format("x.gz"), single(Codec::Gz, "x"));
    assert_eq!(format("x.zst"), single(Codec::Zst, "x"));
    assert_eq!(format("x.xz"), single(Codec::Xz, "x"));
    assert_eq!(format("x.bz2"), single(Codec::Bz2, "x"));
    assert_eq!(format("x.Zip"), Some((Format::Zip, "x".to_owned())));
    for none in [".zip", ".tgz", ".xz", "x.7z", "x.lz", "zip"] {
        assert_eq!(format(none), None, "{none}");
    }
}

/// `len` bytes no compressor shrinks, the same every run.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

#[test]
fn progress_is_told_as_the_archive_is_read() {
    let dir = Dir::new("progress");
    let data = noise(512 * 1024);
    let archive = dir.write("data.tar.gz", &gzip(&tar_of(&[file("data", &data)])));
    let len = fs::metadata(&archive).expect("stat").len();
    let mut told = Vec::new();
    let out = extract_with_progress(&archive, &AtomicBool::new(false), |progress| {
        told.push(progress);
    })
    .expect("extracts");

    assert_eq!(fs::read(out.join("data")).expect("reads"), data);
    assert!(!told.is_empty(), "told at least once");
    assert!(told.iter().all(|progress| progress.total_bytes == len));
    assert!(
        told.windows(2)
            .all(|pair| pair[0].read_bytes < pair[1].read_bytes),
        "read on"
    );
    assert!(
        told.last().is_some_and(|progress| progress.read_bytes > 0),
        "advanced past zero"
    );
    assert!(told.iter().all(|progress| progress.read_bytes <= len));

    // A small archive under the 64 KiB read threshold still tells its size.
    let small = dir.write("tiny.zst", &zstd_of(b"hello"));
    let small_len = fs::metadata(&small).expect("stat").len();
    assert!(small_len < TELL_BYTES);
    let mut small_told = Vec::new();
    extract_with_progress(&small, &AtomicBool::new(false), |progress| {
        small_told.push(progress);
    })
    .expect("extracts");
    assert_eq!(
        small_told,
        [Progress {
            read_bytes: 0,
            total_bytes: small_len,
        }]
    );
}

#[test]
fn cancelling_while_reading_leaves_nothing_behind() {
    let data = noise(512 * 1024);
    let tar = tar_of(&[folder("pkg/"), file("pkg/a", &data), file("pkg/b", &data)]);
    let archives: [(&str, Vec<u8>); 10] = [
        ("pkg.tar", tar.clone()),
        ("pkg.tar.gz", gzip(&tar)),
        ("pkg.tar.zst", zstd_of(&tar)),
        ("pkg.tar.xz", xz_of(&tar)),
        ("pkg.tar.bz2", bzip2_of(&tar)),
        ("blob.gz", gzip(&data)),
        ("blob.zst", zstd_of(&data)),
        ("blob.xz", xz_of(&data)),
        ("blob.bz2", bzip2_of(&data)),
        (
            "pkg.zip",
            zip_of(&[
                zip_file("pkg/a", &data, true),
                zip_file("pkg/b", &data, false),
            ]),
        ),
    ];
    for (name, bytes) in archives {
        let parent = Dir::new(&format!("cancel-{name}"));
        let dir = Dir(parent.0.join("in"));
        fs::create_dir(&dir.0).expect("mkdir");
        let archive = dir.write(name, &bytes);
        let cancel = AtomicBool::new(false);
        // The person cancels once reading has started, halfway in.
        let error = extract_with_progress(&archive, &cancel, |progress| {
            if progress.read_bytes > 0 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .expect_err(name);

        assert!(
            matches!(error, ExtractError::Cancelled),
            "{name}: {error:?}"
        );
        assert_eq!(dir.names(), [name], "{name}: nothing left behind");
        assert_eq!(parent.names(), ["in"], "{name}: nothing outside");
    }
}

#[test]
fn copy_stops_mid_stream_when_cancelled() {
    struct CountingReader<'a> {
        reads: usize,
        cancel: &'a AtomicBool,
    }
    impl Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.cancel.store(true, Ordering::Relaxed);
            buf.fill(0);
            Ok(buf.len())
        }
    }
    let dir = Dir::new("cancel-copy");
    let cancel = AtomicBool::new(false);
    let mut out = File::create(dir.0.join("out")).expect("create");
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut source = CountingReader {
        reads: 0,
        cancel: &cancel,
    };
    let error = copy(&mut source, &mut out, 1024 * 1024, &mut buffer, &cancel).expect_err("stops");
    assert!(matches!(error, ExtractError::Cancelled), "{error:?}");
    assert_eq!(source.reads, 1, "stopped before reading a second chunk");
}

#[test]
fn an_archive_cancelled_before_it_starts_extracts_nothing() {
    let dir = Dir::new("cancel-first");
    // Folders only: nothing to read but their headers.
    let archive = dir.write(
        "dirs.zip",
        &zip_of(&[zip_file("a/", b"", false), zip_file("a/b/", b"", false)]),
    );
    let error = extract_with_progress(&archive, &AtomicBool::new(true), |_| {}).expect_err("zip");
    assert!(matches!(error, ExtractError::Cancelled), "{error:?}");
    assert_eq!(dir.names(), ["dirs.zip"]);
}
