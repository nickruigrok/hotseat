//! `hotseat-guest open`, which apps run as `xdg-open`: a web page opens in
//! the Seat's browser, a folder in Files and a file with its default app,
//! through the desktop's shell socket ([`crate::shell_ipc`]).
//!
//! What it is handed is checked here, and again by the desktop as it reads
//! the request: a target that starts with a URI scheme (RFC 3986's
//! `scheme ":"`) is a local `file:` URI (RFC 8089), opened as its path, or
//! a web address, which must be `http` or `https` and name a host; anything
//! else is a path.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::file_uri;
use crate::shell_ipc::{self, ShellClient, ShellRequest};

/// The longest web address opened.
pub const MAX_URL_BYTES: usize = 8 * 1024;

/// Why a target can't be opened.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TargetError {
    /// Nothing was named.
    #[error("there is nothing to open")]
    Empty,
    /// A web address that isn't text.
    #[error("the address isn't valid text")]
    NotText,
    /// An address with no scheme.
    #[error("the address names no scheme")]
    NoScheme,
    /// An address of another scheme than `http` or `https`.
    #[error("only http and https addresses open, not \"{0}:\"")]
    Scheme(String),
    /// An address longer than [`MAX_URL_BYTES`].
    #[error("the address is longer than {MAX_URL_BYTES} bytes")]
    TooLong,
    /// An address holding a control character.
    #[error("the address holds a control character")]
    Control,
    /// An address holding a space, which an address never does unescaped.
    #[error("the address holds a space")]
    Whitespace,
    /// An address that names no host.
    #[error("the address names no host")]
    NoHost,
    /// A `file:` address that names no absolute path on this computer.
    #[error("the file address names no local path")]
    NotLocal,
}

/// Why `hotseat-guest open` failed.
#[derive(Debug, Error)]
pub enum OpenError {
    /// The target can't be opened.
    #[error(transparent)]
    Target(#[from] TargetError),
    /// There is no `XDG_RUNTIME_DIR` to find the desktop in.
    #[error("XDG_RUNTIME_DIR isn't set")]
    NoRuntimeDir,
    /// The desktop couldn't be reached, or refused.
    #[error("the desktop didn't open it: {0}")]
    Shell(#[from] io::Error),
}

/// An `http` or `https` address naming a host, at most [`MAX_URL_BYTES`]
/// long and free of control characters and spaces: what the desktop opens
/// in the Seat's browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WebUrl(String);

impl WebUrl {
    /// The address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for WebUrl {
    type Error = TargetError;

    fn try_from(url: String) -> Result<Self, TargetError> {
        if url.len() > MAX_URL_BYTES {
            return Err(TargetError::TooLong);
        }
        if url.chars().any(char::is_control) {
            return Err(TargetError::Control);
        }
        if url.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(TargetError::Whitespace);
        }
        let scheme = scheme(url.as_bytes()).ok_or(TargetError::NoScheme)?;
        let scheme = String::from_utf8_lossy(scheme).into_owned();
        if !["http", "https"]
            .iter()
            .any(|web| scheme.eq_ignore_ascii_case(web))
        {
            return Err(TargetError::Scheme(scheme));
        }
        let rest = &url[scheme.len() + 1..];
        let authority = rest.strip_prefix("//").ok_or(TargetError::NoHost)?;
        let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
        let host_port = authority.rsplit('@').next().unwrap_or_default();
        let host = match host_port.strip_prefix('[') {
            Some(literal) => {
                let (host, _) = literal.split_once(']').ok_or(TargetError::NoHost)?;
                host
            }
            None => host_port.split(':').next().unwrap_or_default(),
        };
        if host.is_empty() {
            return Err(TargetError::NoHost);
        }
        Ok(Self(url))
    }
}

impl From<WebUrl> for String {
    fn from(url: WebUrl) -> Self {
        url.0
    }
}

/// What `hotseat-guest open` was handed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    /// A file or folder, by its absolute path.
    Path(PathBuf),
    /// A web page.
    Url(WebUrl),
}

impl OpenTarget {
    /// What `target` names: the path of a local `file:` URI, a web
    /// address when it starts with another scheme, else a path, made
    /// absolute from `cwd`.
    ///
    /// # Errors
    ///
    /// For an empty target, a `file:` URI naming no local path, or an
    /// address [`WebUrl`] refuses.
    pub fn parse(target: &OsStr, cwd: &Path) -> Result<Self, TargetError> {
        if target.is_empty() {
            return Err(TargetError::Empty);
        }
        let bytes = target.as_encoded_bytes();
        let Some(scheme) = scheme(bytes) else {
            let path = cwd.join(target).components().collect();
            return Ok(Self::Path(path));
        };
        if scheme.eq_ignore_ascii_case(b"file") {
            let path = file_uri::path(bytes).ok_or(TargetError::NotLocal)?;
            return Ok(Self::Path(path.components().collect()));
        }
        let url = target.to_str().ok_or(TargetError::NotText)?;
        WebUrl::try_from(url.to_owned()).map(Self::Url)
    }
}

/// The scheme `text` starts with, by RFC 3986's `scheme ":"`: a letter,
/// then letters, digits, `+`, `-` and `.`.
fn scheme(text: &[u8]) -> Option<&[u8]> {
    let colon = text.iter().position(|&byte| byte == b':')?;
    let scheme = &text[..colon];
    let (first, rest) = scheme.split_first()?;
    let valid = first.is_ascii_alphabetic()
        && rest
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    valid.then_some(scheme)
}

/// Opens `target` on the Seat's desktop: a web page in its browser; a
/// path, relative to the working directory, or a local `file:` URI, a
/// folder in Files and a file with its default app.
///
/// # Errors
///
/// When the target can't be opened, or the desktop can't be reached or
/// refuses it.
pub fn run(target: &OsStr) -> Result<(), OpenError> {
    let cwd = std::env::current_dir()?;
    let request = match OpenTarget::parse(target, &cwd)? {
        OpenTarget::Path(path) => ShellRequest::Open { path, app_id: None },
        OpenTarget::Url(url) => ShellRequest::OpenUrl { url },
    };
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or(OpenError::NoRuntimeDir)?;
    ShellClient::connect(&shell_ipc::socket_path(Path::new(&runtime_dir)))?.request(&request)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(target: &str) -> Result<OpenTarget, TargetError> {
        OpenTarget::parse(OsStr::new(target), Path::new("/home/seat/Files"))
    }

    fn url(text: &str) -> OpenTarget {
        OpenTarget::Url(WebUrl(text.to_owned()))
    }

    #[test]
    fn web_addresses_open_as_pages_in_either_case() {
        for text in [
            "http://example.com",
            "https://example.com/a?b=c#d",
            "HTTPS://Example.com",
            "hTtP://user@[::1]:8080/",
            "https://example.com:443",
        ] {
            assert_eq!(parse(text), Ok(url(text)), "{text}");
        }
    }

    #[test]
    fn other_schemes_and_bad_addresses_are_refused() {
        let refused = [
            (
                "javascript:alert(1)",
                TargetError::Scheme("javascript".to_owned()),
            ),
            ("ftp://example.com", TargetError::Scheme("ftp".to_owned())),
            (
                "mailto:a@example.com",
                TargetError::Scheme("mailto".to_owned()),
            ),
            ("https://exa\nmple.com", TargetError::Control),
            ("https://example.com/\u{7f}", TargetError::Control),
            ("http://", TargetError::NoHost),
            ("https:///path", TargetError::NoHost),
            ("https://user@:80/", TargetError::NoHost),
            ("https://[]/", TargetError::NoHost),
            ("https://[foo/", TargetError::NoHost),
            ("https://[::1/", TargetError::NoHost),
            ("https://exa mple.com", TargetError::Whitespace),
            ("https://example.com/a b", TargetError::Whitespace),
            ("https:example.com", TargetError::NoHost),
            ("", TargetError::Empty),
        ];
        for (text, error) in refused {
            assert_eq!(parse(text), Err(error), "{text:?}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
        assert_eq!(parse(&long), Err(TargetError::TooLong));
    }

    #[test]
    fn a_local_file_uri_opens_as_its_path() {
        let path = |text: &str| OpenTarget::Path(PathBuf::from(text));
        assert_eq!(
            parse("file:///home/seat/x.pdf"),
            Ok(path("/home/seat/x.pdf"))
        );
        assert_eq!(
            parse("FILE://localhost/home/seat/Q4%20Summary.pdf"),
            Ok(path("/home/seat/Q4 Summary.pdf"))
        );
        assert_eq!(parse("file:///home/seat/"), Ok(path("/home/seat")));
        for refused in [
            "file://example.com/home/seat/x.pdf",
            "file:home/seat/x.pdf",
            "file:/home/seat/x.pdf",
            "file:///home/seat/%zz",
            "file:///home/%00seat",
        ] {
            assert_eq!(parse(refused), Err(TargetError::NotLocal), "{refused}");
        }
    }

    #[test]
    fn what_starts_with_no_scheme_is_a_path_from_the_working_directory() {
        let path = |text: &str| OpenTarget::Path(PathBuf::from(text));
        assert_eq!(parse("./a"), Ok(path("/home/seat/Files/a")));
        assert_eq!(parse("a.txt"), Ok(path("/home/seat/Files/a.txt")));
        assert_eq!(parse("/abs"), Ok(path("/abs")));
        assert_eq!(
            parse("2026:report.txt"),
            Ok(path("/home/seat/Files/2026:report.txt"))
        );
        assert_eq!(parse("../up"), Ok(path("/home/seat/Files/../up")));
    }

    #[test]
    fn a_web_address_read_from_the_socket_is_checked_too() {
        let read = |json: &str| serde_json::from_str::<WebUrl>(json);
        assert_eq!(
            read(r#""https://example.com""#).expect("valid").as_str(),
            "https://example.com"
        );
        for refused in [r#""file:///etc/passwd""#, r#""https://""#, r#""a b""#] {
            assert!(read(refused).is_err(), "{refused}");
        }
    }
}
