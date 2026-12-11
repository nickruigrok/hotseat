//! `file:` URIs (RFC 8089) for local paths, and the lists that carry
//! them: `text/uri-list`s (RFC 2483), what the compositor hands an app for
//! files dropped on it and what the browser is asked to open, and
//! `x-special/gnome-copied-files`, the clipboard's files with whether they
//! were cut or copied.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use hotseat_proto::{MAX_DROP_PATHS, MAX_FILE_PATH_LEN};

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// The type of a list of files, one `file:` URI a line.
pub const URI_LIST: &str = "text/uri-list";
/// The type of the clipboard's files: `copy` or `cut` on the first line,
/// then one `file:` URI a line.
pub const COPIED_FILES: &str = "x-special/gnome-copied-files";
/// The most files a list of either type names: far more than are copied
/// or dragged at once, so only an absurd list is refused, whole, never cut
/// short.
pub const MAX_LIST_PATHS: usize = 4096;
/// The longest list of files read, of either type: [`MAX_LIST_PATHS`] of
/// 1 KiB each, far longer than paths are, encoded; and at least a host's
/// drop of the longest paths, every byte percent-encoded. A longer one is
/// refused whole, never cut short.
pub const MAX_LIST_BYTES: usize = MAX_LIST_PATHS * 1024;
// Linux's longest path is `MAX_FILE_PATH_LEN` bytes, the whole of it.
const _: () = assert!(
    MAX_LIST_PATHS >= MAX_DROP_PATHS
        && MAX_LIST_BYTES
            >= "copy\n".len()
                + MAX_DROP_PATHS * ("file://".len() + 3 * MAX_FILE_PATH_LEN + "\r\n".len())
);
/// What a person is told of a list of files too long to take.
pub const TOO_MANY: &str = "too many items";

/// `path` as a `file:` URI with an empty authority.
#[must_use]
pub fn encode(path: &Path) -> String {
    format!("file://{}", escape(path))
}

/// `paths` as a `text/uri-list`, a `file:` URI a line, each ending in CRLF.
#[must_use]
pub fn uri_list<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Vec<u8> {
    let mut list = Vec::new();
    for path in paths {
        list.extend_from_slice(encode(path.as_ref()).as_bytes());
        list.extend_from_slice(b"\r\n");
    }
    list
}

/// `path` with RFC 3986's unreserved characters and `/` as they are, and
/// every other byte as `%XX`: a URI's path, and a `.trashinfo`'s `Path`.
#[must_use]
pub fn escape(path: &Path) -> String {
    let mut uri = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(byte));
        } else {
            uri.extend([
                '%',
                char::from(HEX[usize::from(byte >> 4)]),
                char::from(HEX[usize::from(byte & 0xF)]),
            ]);
        }
    }
    uri
}

/// The local paths in a `text/uri-list`: one URI per line, ending in LF or
/// CRLF, with blank lines and `#` comments skipped. Only `file:` URIs whose
/// authority is empty or `localhost` are kept; a line with a bad escape, a
/// NUL byte or a relative path is dropped. A list [`too_long`] holds none.
#[must_use]
pub fn paths(list: &[u8]) -> Vec<PathBuf> {
    if too_long(list) {
        return Vec::new();
    }
    lines(list)
        .filter(|line| !line.starts_with(b"#"))
        .filter_map(path)
        .collect()
}

/// Whether a list of files of either type is too long to take, and so
/// refused whole: longer than [`MAX_LIST_BYTES`], or naming more than
/// [`MAX_LIST_PATHS`] local files.
#[must_use]
pub fn too_long(list: &[u8]) -> bool {
    list.len() > MAX_LIST_BYTES
        || lines(list)
            .filter_map(path)
            .take(MAX_LIST_PATHS + 1)
            .count()
            > MAX_LIST_PATHS
}

/// `paths` as an `x-special/gnome-copied-files`: `cut` or `copy`, then a
/// `file:` URI a line, the lines apart by LF.
#[must_use]
pub fn copied_files<P: AsRef<Path>>(cut: bool, paths: impl IntoIterator<Item = P>) -> Vec<u8> {
    let mut body = if cut {
        b"cut".to_vec()
    } else {
        b"copy".to_vec()
    };
    for path in paths {
        body.push(b'\n');
        body.extend_from_slice(encode(path.as_ref()).as_bytes());
    }
    body
}

/// What an `x-special/gnome-copied-files` holds: whether its files were
/// cut, and their local paths, lines ending in LF or CRLF. `None` for a
/// body [`too_long`], one whose first line is neither `copy` nor `cut`,
/// one that names no file, or one with any line that isn't a local `file:`
/// URI.
#[must_use]
pub fn read_copied_files(body: &[u8]) -> Option<(bool, Vec<PathBuf>)> {
    if too_long(body) {
        return None;
    }
    let mut lines = lines(body);
    let cut = match lines.next()? {
        b"cut" => true,
        b"copy" => false,
        _ => return None,
    };
    let paths: Vec<PathBuf> = lines.map(path).collect::<Option<_>>()?;
    (!paths.is_empty()).then_some((cut, paths))
}

/// The lines of `list` that aren't blank, each without its LF or CRLF.
fn lines(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
}

/// The local path one `file:` URI names: `None` unless its authority is
/// empty or `localhost` and its path absolute, well escaped and free of
/// NUL bytes.
#[must_use]
pub fn path(uri: &[u8]) -> Option<PathBuf> {
    let scheme = uri.get(..7)?;
    if !scheme.eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let rest = &uri[7..];
    let slash = rest.iter().position(|&byte| byte == b'/')?;
    let (authority, encoded) = rest.split_at(slash);
    if !authority.is_empty() && !authority.eq_ignore_ascii_case(b"localhost") {
        return None;
    }
    let decoded = unescape(encoded)?;
    (!decoded.contains(&0)).then(|| PathBuf::from(OsString::from_vec(decoded)))
}

/// `encoded` with its `%XX` escapes undone; `None` for a bad escape.
#[must_use]
pub fn unescape(encoded: &[u8]) -> Option<Vec<u8>> {
    let hex = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|digit| u8::try_from(digit).ok())
    };
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut bytes = encoded.iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'%' {
            let high = hex(*bytes.next()?)?;
            let low = hex(*bytes.next()?)?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    Some(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip_through_file_uris() {
        let odd =
            OsString::from_vec(b"/home/seat/Documents/q1 report%/\xC3\xBC\xFF #?.pdf".to_vec());
        for path in [
            PathBuf::from("/home/seat/Documents/notes.md"),
            PathBuf::from(odd),
        ] {
            let uri = encode(&path);
            assert!(uri.is_ascii(), "{uri}");
            assert_eq!(paths(uri.as_bytes()), [path]);
        }
        assert_eq!(
            encode(Path::new("/a b/ü~.txt")),
            "file:///a%20b/%C3%BC~.txt"
        );
    }

    #[test]
    fn uri_lists_read_as_rfc_2483_says() {
        let list = b"# dropped from the viewer\r\n\
            file:///home/seat/Documents/a.txt\r\n\
            \r\n\
            FILE://localhost/home/seat/Documents/b%20c.txt\n\
            file://elsewhere/etc/passwd\n\
            https://example.test/x\n\
            file:///bad%2escape%zz\n\
            file:///nul%00byte\n\
            file:///cut%4\n\
            file:relative\n\
            file:///last";
        assert_eq!(
            paths(list),
            [
                PathBuf::from("/home/seat/Documents/a.txt"),
                PathBuf::from("/home/seat/Documents/b c.txt"),
                PathBuf::from("/last"),
            ]
        );
        assert_eq!(paths(b""), Vec::<PathBuf>::new());
        let long = [b"file:///a\r\n".as_slice(), &vec![b'#'; MAX_LIST_BYTES]].concat();
        assert_eq!(paths(&long), Vec::<PathBuf>::new(), "refused whole");
        assert!(too_long(&long));
        let most: Vec<PathBuf> = (0..MAX_LIST_PATHS)
            .map(|n| PathBuf::from(format!("/f{n}")))
            .collect();
        assert_eq!(paths(&uri_list(&most)), most);
        assert!(!too_long(&uri_list(&most)));
        let more = [most.clone(), vec![PathBuf::from("/one-more")]].concat();
        assert_eq!(paths(&uri_list(&more)), Vec::<PathBuf>::new(), "too many");
        assert!(too_long(&uri_list(&more)));
    }

    #[test]
    fn copied_files_say_whether_they_were_cut_and_name_only_local_files() {
        let files = [PathBuf::from("/home/seat/a b.txt"), PathBuf::from("/x")];
        assert_eq!(
            copied_files(false, &files),
            b"copy\nfile:///home/seat/a%20b.txt\nfile:///x"
        );
        assert_eq!(copied_files(true, &files[1..]), b"cut\nfile:///x");
        for cut in [false, true] {
            let body = copied_files(cut, &files);
            assert_eq!(read_copied_files(&body), Some((cut, files.to_vec())));
        }
        // CRLF and a last line ending, as some apps write them.
        assert_eq!(
            read_copied_files(b"cut\r\nfile://localhost/x\r\n"),
            Some((true, vec![PathBuf::from("/x")]))
        );
        for bad in [
            b"".as_slice(),
            b"copy",
            b"move\nfile:///x",
            b"file:///x",
            b"copy\nhttps://example.test/x",
            b"copy\nfile:///x\nfile://elsewhere/etc/passwd",
            b"cut\nfile:///bad%zz",
        ] {
            assert_eq!(read_copied_files(bad), None, "{}", bad.escape_ascii());
        }
        let long = [b"copy\nfile:///".as_slice(), &vec![b'a'; MAX_LIST_BYTES]].concat();
        assert_eq!(read_copied_files(&long), None, "refused whole");
        let most: Vec<PathBuf> = (0..MAX_LIST_PATHS)
            .map(|n| PathBuf::from(format!("/f{n}")))
            .collect();
        assert_eq!(
            read_copied_files(&copied_files(true, &most)),
            Some((true, most.clone()))
        );
        let more = [most, vec![PathBuf::from("/one-more")]].concat();
        assert_eq!(
            read_copied_files(&copied_files(true, &more)),
            None,
            "too many"
        );
    }
}
