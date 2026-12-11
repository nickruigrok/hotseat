//! `file:` URIs (RFC 8089) for local paths, and the `text/uri-list`s
//! (RFC 2483) that carry them: what the compositor hands an app for files
//! dropped on it, and what the browser is asked to open.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

const HEX: &[u8; 16] = b"0123456789ABCDEF";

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
/// NUL byte or a relative path is dropped.
#[must_use]
pub fn paths(list: &[u8]) -> Vec<PathBuf> {
    list.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .filter_map(path)
        .collect()
}

/// The local path one `file:` URI names.
fn path(uri: &[u8]) -> Option<PathBuf> {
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
        let odd = OsString::from_vec(b"/home/seat/Files/q1 report%/\xC3\xBC\xFF #?.pdf".to_vec());
        for path in [
            PathBuf::from("/home/seat/Files/notes.md"),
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
            file:///home/seat/Files/a.txt\r\n\
            \r\n\
            FILE://localhost/home/seat/Files/b%20c.txt\n\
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
                PathBuf::from("/home/seat/Files/a.txt"),
                PathBuf::from("/home/seat/Files/b c.txt"),
                PathBuf::from("/last"),
            ]
        );
        assert_eq!(paths(b""), Vec::<PathBuf>::new());
    }
}
