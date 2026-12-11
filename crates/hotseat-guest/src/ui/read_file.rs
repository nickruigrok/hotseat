//! Reading a file a built-in app shows: only a regular file, never
//! through a link nor waiting on a pipe, and never more than a limit.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use rustix::fs::{Mode, OFlags};

/// What was read of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBytes {
    /// Its first bytes, at most the limit asked for.
    pub bytes: Vec<u8>,
    /// Whether the file holds more than that.
    pub truncated: bool,
}

/// Reads at most `max` bytes of the file at `path`: a regular file
/// itself, not a link to one, opened without blocking so a FIFO named
/// like a file can't hang the app.
///
/// # Errors
///
/// When the file can't be opened or read, is a link, or isn't a regular
/// file.
pub fn read_regular(path: &Path, max: u64) -> io::Result<FileBytes> {
    let file = File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    let limit = usize::try_from(max).unwrap_or(usize::MAX);
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    Ok(FileBytes { bytes, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_regular_file_is_read_and_only_up_to_the_limit() {
        let dir = std::env::temp_dir().join(format!("hotseat-read-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("notes.txt");
        std::fs::write(&file, "hello world").expect("writes");
        std::os::unix::fs::symlink(&file, dir.join("link.txt")).expect("link");
        let fifo = dir.join("pipe.txt");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo")
                .success()
        );

        let whole = read_regular(&file, 64).expect("reads");
        assert_eq!(whole.bytes, b"hello world");
        assert!(!whole.truncated);
        let exact = read_regular(&file, 11).expect("reads");
        assert!(!exact.truncated, "exactly the limit is whole");
        let cut = read_regular(&file, 5).expect("reads");
        assert_eq!(cut.bytes, b"hello");
        assert!(cut.truncated);
        assert!(read_regular(&dir.join("link.txt"), 64).is_err(), "a link");
        assert!(read_regular(&fifo, 64).is_err(), "a pipe, not waited on");
        assert!(read_regular(&dir, 64).is_err(), "a folder");
        assert!(read_regular(&dir.join("missing"), 64).is_err());
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }
}
