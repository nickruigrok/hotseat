//! Saving a file whole or not at all: the text goes to a new file beside
//! it, made fresh and never through a link, which then takes the old
//! one's place in one rename. A crash mid-save leaves the old file as it
//! was, and a link where the file was is refused rather than followed.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};

/// The most names tried for the new file before giving up.
const ATTEMPTS: u32 = 64;

/// Writes `bytes` to `path` atomically: to a new file in the same
/// folder, with the old file's permissions (or `0o644` for a new one),
/// flushed to disk and then renamed over `path`.
///
/// # Errors
///
/// When `path` names no file in a folder, is a link or not a regular
/// file, or the folder can't be written.
pub fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mode = match rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Some(Mode::from_raw_mode(stat.st_mode)),
            FileType::Symlink => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the file is a link",
                ));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
        },
        Err(rustix::io::Errno::NOENT) => None,
        Err(error) => return Err(error.into()),
    };

    // For a new file, let the kernel apply the inherited umask to 0666.
    // For an existing file, start private (0600) and apply its mode before rename.
    let create_mode = if mode.is_some() {
        Mode::from_bits_truncate(0o600)
    } else {
        Mode::from_bits_truncate(0o666)
    };
    let (temp, file) = create_beside(&dir, create_mode)?;
    let written = write_through(file, mode, bytes)
        .and_then(|()| rustix::fs::renameat(&dir, &temp, &dir, name).map_err(io::Error::from));
    if let Err(error) = written {
        let _ = rustix::fs::unlinkat(&dir, &temp, AtFlags::empty());
        return Err(error);
    }
    // The rename itself is made durable with its folder.
    rustix::fs::fsync(&dir)?;
    Ok(())
}

/// Makes a new file in `dir` under a short free hidden name, never
/// through a link; returns its name and the file.
fn create_beside(dir: &impl rustix::fd::AsFd, mode: Mode) -> io::Result<(OsString, File)> {
    let pid = std::process::id();
    for attempt in 0..ATTEMPTS {
        let temp = OsString::from(format!(".hotseat-edit-{pid}-{attempt}.tmp"));
        match rustix::fs::openat(
            dir,
            &temp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        ) {
            Ok(fd) => return Ok((temp, File::from(fd))),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free name for the new file",
    ))
}

/// Gives `file` its existing `mode` when replacing a file, writes `bytes`
/// into it and flushes it to disk.
fn write_through(mut file: File, mode: Option<Mode>, bytes: &[u8]) -> io::Result<()> {
    if let Some(mode) = mode {
        rustix::fs::fchmod(&file, mode)?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}
