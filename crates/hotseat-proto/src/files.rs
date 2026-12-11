//! Paths of files moved in and out of a Seat (`PUT` and
//! `GET /v1/seats/:id/files/*path`), checked the same way by the host and
//! the guest. A path is relative to the Seat user's home, so
//! `Documents/report.pdf` is the file Files shows there; no segment may
//! start with `.`, so dotfiles and hidden folders (`.ssh`, `.config`,
//! `.bashrc`) are never reached.

use thiserror::Error;

/// The largest file a transfer carries: 8 MiB, which stays inside
/// [`crate::MAX_MESSAGE_LEN`] once base64 on the control channel.
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
/// The longest file path, in bytes.
pub const MAX_FILE_PATH_LEN: usize = 4096;
/// The longest segment of a file path, in bytes.
pub const MAX_FILE_SEGMENT_LEN: usize = 255;

/// A path that can't name a file under a Seat's home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "a file path is 1 to 4096 bytes of `/`-separated names, each 1 to 255 bytes, none starting with `.`, with no `\\` or control character"
)]
pub struct InvalidFilePath;

/// The segments of `path`, a relative path under a Seat's home: not
/// empty, not absolute, at most [`MAX_FILE_PATH_LEN`] bytes, and no segment
/// empty, starting with `.` (which also refuses `.` and `..`), over
/// [`MAX_FILE_SEGMENT_LEN`] bytes, or holding a `\` or an ASCII control
/// character (NUL to U+001F, and DEL).
///
/// # Errors
///
/// [`InvalidFilePath`] for any other path.
pub fn file_path_segments(path: &str) -> Result<Vec<&str>, InvalidFilePath> {
    if path.is_empty() || path.len() > MAX_FILE_PATH_LEN {
        return Err(InvalidFilePath);
    }
    let segments: Vec<&str> = path.split('/').collect();
    let valid = segments.iter().all(|segment| {
        !segment.is_empty()
            && !segment.starts_with('.')
            && segment.len() <= MAX_FILE_SEGMENT_LEN
            && !segment.chars().any(|c| c == '\\' || c.is_ascii_control())
    });
    if valid {
        Ok(segments)
    } else {
        Err(InvalidFilePath)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_names_pass() {
        assert_eq!(file_path_segments("q1.bin"), Ok(vec!["q1.bin"]));
        assert_eq!(
            file_path_segments("reports/2026/q1.bin"),
            Ok(vec!["reports", "2026", "q1.bin"])
        );
        assert_eq!(
            file_path_segments("Documents/a.b/x..y"),
            Ok(vec!["Documents", "a.b", "x..y"])
        );
        let longest = "a".repeat(MAX_FILE_SEGMENT_LEN);
        assert!(file_path_segments(&longest).is_ok());
    }

    #[test]
    fn traversal_and_odd_names_are_refused() {
        let long_segment = "a".repeat(MAX_FILE_SEGMENT_LEN + 1);
        let long_path = "a/".repeat(MAX_FILE_PATH_LEN / 2 + 1);
        for path in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../../b",
            "a/./b",
            ".",
            "..",
            "a//b",
            "a/",
            "a/\0b",
            "a/b\nc",
            "a\x1fb",
            "a\x7fb",
            "a\\..\\b",
            ".bashrc",
            ".ssh/id_ed25519",
            "a/.config/x",
            "..a",
            ".hotseat-upload-1-2",
            &long_segment,
            &long_path,
        ] {
            assert_eq!(file_path_segments(path), Err(InvalidFilePath), "{path:?}");
        }
    }
}
