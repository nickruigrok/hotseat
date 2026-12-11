//! Quick Look's own socket, `$XDG_RUNTIME_DIR/hotseat-preview.sock`: while
//! it is open, Files tells it what is selected, so it follows the
//! selection in place rather than another window opening. Each message is
//! a connection carrying one line: a letter for what is asked, then the
//! item's absolute path. Only the person's own processes reach it: it is
//! theirs alone (`0600`) in their own runtime folder.

use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{Errno, FdFlags, fcntl_setfd, ioctl_fionbio};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket, sockopt};

/// The socket's name in the runtime folder.
pub const SOCKET: &str = "hotseat-preview.sock";
/// The longest message taken: a path as long as Linux allows, its letter
/// and its newline.
const MAX_MESSAGE: usize = 4096 + 2;
/// How long a message may take to be sent: the two ends are on one
/// machine, so a slow one is stuck.
const TIMEOUT: Duration = Duration::from_millis(200);
/// The most messages taken at one wake, and how long they may take to
/// arrive, all of them together: a sender that sends nothing, or a flood
/// of them, holds the window up no longer. What is left waits for the
/// next wake.
const MAX_DRAINED: usize = 64;
const DRAIN_TIME: Duration = Duration::from_millis(40);

/// What a message asks of Quick Look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Show this item: the selection moved to it.
    Show,
    /// Close on this item when it is the one shown, and show it otherwise:
    /// `Space` pressed on it.
    Toggle,
}

impl Ask {
    const fn letter(self) -> u8 {
        match self {
            Self::Show => b's',
            Self::Toggle => b't',
        }
    }

    const fn from_letter(letter: u8) -> Option<Self> {
        match letter {
            b's' => Some(Self::Show),
            b't' => Some(Self::Toggle),
            _ => None,
        }
    }
}

/// Tells the Quick Look listening at `socket` that the selection moved to
/// `path`. Nothing happens when none is open.
pub fn notify_selection(socket: &Path, path: &Path) {
    // None open is the usual case, and not a failure.
    let _ = send(socket, Ask::Show, path);
}

/// Hands `Space` on `path` to the Quick Look listening at `socket`;
/// returns whether one took it, so that otherwise a new one opens.
#[must_use]
pub fn toggle(socket: &Path, path: &Path) -> bool {
    send(socket, Ask::Toggle, path).is_ok()
}

/// Sends `ask` about `path` to the Quick Look listening at `socket` without
/// blocking past [`TIMEOUT`] even if the listener stopped accepting.
///
/// # Errors
///
/// When none listens there, or `path` can't be told within [`TIMEOUT`].
pub fn send(socket_path: &Path, ask: Ask, path: &Path) -> io::Result<()> {
    let message = encode(ask, path)?;
    let addr = SocketAddrUnix::new(socket_path)?;
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
    ioctl_fionbio(&fd, true)?;
    let deadline = Instant::now() + TIMEOUT;
    match connect(&fd, &addr) {
        Ok(()) => {}
        Err(Errno::INPROGRESS | Errno::AGAIN) => {
            wait_writable(&fd, deadline)?;
            if let Err(error) = sockopt::socket_error(&fd)? {
                return Err(error.into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    let mut written = 0;
    while written < message.len() {
        match rustix::io::write(&fd, &message[written..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => wait_writable(&fd, deadline)?,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Waits until `fd` is writable before `deadline`, or returns `TimedOut`.
fn wait_writable(fd: &OwnedFd, deadline: Instant) -> io::Result<()> {
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        let timeout = Timespec {
            tv_sec: i64::try_from(left.as_secs()).unwrap_or(0),
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut fds = [PollFd::new(fd, PollFlags::OUT)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// `ask` about `path` as its line; a path that isn't absolute, or that a
/// line can't carry, is refused.
fn encode(ask: Ask, path: &Path) -> io::Result<Vec<u8>> {
    if !valid(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only an absolute path can be shown",
        ));
    }
    let mut message = vec![ask.letter()];
    message.extend_from_slice(path.as_os_str().as_bytes());
    message.push(b'\n');
    Ok(message)
}

/// The ask and path a message carries, when it is one.
fn decode(message: &[u8]) -> Option<(Ask, PathBuf)> {
    let (&letter, rest) = message.split_first()?;
    let path = PathBuf::from(std::ffi::OsString::from_vec(
        rest.strip_suffix(b"\n")?.to_vec(),
    ));
    valid(&path).then_some((Ask::from_letter(letter)?, path))
}

/// Whether `path` is absolute, holds no `..`, and fits on one line.
fn valid(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    path.is_absolute()
        && !bytes.iter().any(|&byte| matches!(byte, b'\n' | b'\0'))
        && !path
            .components()
            .any(|component| component == Component::ParentDir)
}

/// Quick Look's end of the socket, removed when dropped unless another
/// Quick Look has taken its place since.
#[derive(Debug)]
pub struct Listener {
    socket: UnixListener,
    path: PathBuf,
    /// The socket file's device and inode, to know it is still this one.
    id: (u64, u64),
}

impl Listener {
    /// Listens at `path`, taking the place of a socket already there: of a
    /// Quick Look that closed without removing it, or of an open one, which
    /// the newest replaces. Anything there that isn't a socket is left.
    ///
    /// # Errors
    ///
    /// When it can't be bound, or something else is at `path`.
    pub fn bind(path: &Path) -> io::Result<Self> {
        let socket = match UnixListener::bind(path) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                if !fs::symlink_metadata(path)?.file_type().is_socket() {
                    return Err(error);
                }
                fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            bound => bound?,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        socket.set_nonblocking(true)?;
        let found = fs::symlink_metadata(path)?;
        Ok(Self {
            socket,
            path: path.to_path_buf(),
            id: (found.dev(), found.ino()),
        })
    }

    /// What wakes the window when a message comes.
    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// Reads the messages waiting, at most [`MAX_DRAINED`] of them within
    /// [`DRAIN_TIME`]; returns the last one that is sound, as the newest
    /// selection is the one to show.
    #[must_use]
    pub fn drain(&self) -> Option<(Ask, PathBuf)> {
        let deadline = Instant::now() + DRAIN_TIME;
        let mut last = None;
        for _ in 0..MAX_DRAINED {
            let Ok((stream, _)) = self.socket.accept() else {
                break;
            };
            if let Some(message) = read_message(stream, deadline) {
                last = Some(message);
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        last
    }
}

/// The message on `stream`: its first line, read until its newline, at
/// most [`MAX_MESSAGE`] bytes and no later than `deadline`.
fn read_message(mut stream: UnixStream, deadline: Instant) -> Option<(Ask, PathBuf)> {
    // Some systems refuse these once the sender has closed its end, which
    // a short message often has by now; its bytes are all there then, and
    // reading them can't wait.
    let _ = stream.set_nonblocking(false);
    let mut message = Vec::new();
    let mut chunk = [0; 512];
    loop {
        if let Some(line) = message.iter().position(|&byte| byte == b'\n') {
            return decode(message.get(..=line)?);
        }
        if message.len() > MAX_MESSAGE {
            return None;
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())?;
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut chunk) {
            // Ended before its line did.
            Ok(0) => return None,
            Ok(read) => message.extend_from_slice(chunk.get(..read)?),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let ours = fs::symlink_metadata(&self.path)
            .is_ok_and(|found| (found.dev(), found.ino()) == self.id);
        if ours {
            // Gone already is fine: nothing else is left to clean.
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// A fresh folder, deleted when dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("hotseat-look-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("dir");
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn messages_reach_the_listener_and_the_newest_is_shown() {
        let folder = Folder::new("send");
        let socket = folder.0.join(SOCKET);
        let listener = Listener::bind(&socket).expect("binds");
        let mode = fs::metadata(&socket).expect("there").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(listener.drain(), None);
        send(&socket, Ask::Show, Path::new("/home/seat/a.txt")).expect("sends");
        send(&socket, Ask::Toggle, Path::new("/home/seat/b c")).expect("sends");
        assert_eq!(
            listener.drain(),
            Some((Ask::Toggle, PathBuf::from("/home/seat/b c")))
        );
        assert_eq!(listener.drain(), None);
    }

    #[test]
    fn a_message_is_taken_at_its_newline_and_a_flood_a_few_at_a_time() {
        let folder = Folder::new("drain");
        let socket = folder.0.join(SOCKET);
        let listener = Listener::bind(&socket).expect("binds");
        // A sender that keeps its end open is read up to its newline.
        let mut open = UnixStream::connect(&socket).expect("connects");
        open.write_all(b"s/home/seat/a\n").expect("writes");
        assert_eq!(
            listener.drain(),
            Some((Ask::Show, PathBuf::from("/home/seat/a")))
        );
        drop(open);
        let flood = MAX_DRAINED + 6;
        for index in 0..flood {
            let path = PathBuf::from(format!("/home/seat/{index}"));
            send(&socket, Ask::Show, &path).expect("sends");
        }
        let first = listener.drain();
        assert_eq!(
            first,
            Some((
                Ask::Show,
                PathBuf::from(format!("/home/seat/{}", MAX_DRAINED - 1))
            )),
            "one wake takes no more than its share"
        );
        assert_eq!(
            listener.drain(),
            Some((
                Ask::Show,
                PathBuf::from(format!("/home/seat/{}", flood - 1))
            )),
            "the rest wait for the next"
        );
        assert_eq!(listener.drain(), None);
    }

    #[test]
    fn only_absolute_plain_paths_are_sent_or_taken() {
        for path in ["a.txt", "/home/seat/../etc", "/home/seat/a\nb"] {
            assert!(encode(Ask::Show, Path::new(path)).is_err(), "{path:?}");
        }
        for message in [
            &b"s/home/seat/a"[..],
            b"x/home/seat/a\n",
            b"srelative\n",
            b"s/home/../etc\n",
            b"",
        ] {
            assert_eq!(decode(message), None, "{message:?}");
        }
        assert_eq!(
            decode(b"s/home/seat/a\n"),
            Some((Ask::Show, PathBuf::from("/home/seat/a")))
        );
    }

    #[test]
    fn the_newest_listener_replaces_the_last_and_only_its_own_is_removed() {
        let folder = Folder::new("replace");
        let socket = folder.0.join(SOCKET);
        let old = Listener::bind(&socket).expect("binds");
        let new = Listener::bind(&socket).expect("replaces");
        drop(old);
        assert!(socket.exists(), "the newest keeps its socket");
        send(&socket, Ask::Show, Path::new("/home/seat/a")).expect("sends");
        assert!(new.drain().is_some());
        drop(new);
        assert!(!socket.exists());
        assert!(send(&socket, Ask::Show, Path::new("/home/seat/a")).is_err());
    }

    #[test]
    fn a_file_that_isnt_a_socket_is_never_replaced() {
        let folder = Folder::new("file");
        let socket = folder.0.join(SOCKET);
        fs::write(&socket, b"mine").expect("writes");
        assert!(Listener::bind(&socket).is_err());
        assert_eq!(fs::read(&socket).expect("kept"), b"mine");
    }
}
