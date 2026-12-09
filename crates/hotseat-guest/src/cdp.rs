//! The browser's `DevTools` protocol (CDP), on the Seat's loopback.
//!
//! The browser listens on `127.0.0.1` at [`Browser::port`]. Its targets are
//! found over its HTTP endpoints, `/json/list` and `/json/version`, and
//! driven over a WebSocket. Whatever those endpoints name, the guest dials
//! only that address and port: a target URL anywhere else is refused, so
//! nothing on the Seat that answers on the port can turn the guest into a
//! way out of it.

use std::fmt;
use std::net::Ipv4Addr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hotseat_proto::{
    BudgetedReceiver, CdpMethod, CdpTarget, GuestMessage, MAX_CDP_MESSAGE_BYTES, MAX_MESSAGE_LEN,
    Received, encode_guest_message,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// The port the browser's `DevTools` listen on unless configured otherwise.
pub const DEFAULT_CDP_PORT: u16 = 9222;
/// How long the browser's HTTP endpoints and WebSocket handshake get.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest answer read from the HTTP endpoints, head included.
const MAX_HTTP_RESPONSE: usize = 1024 * 1024;
/// Bytes read from the HTTP endpoints at a time.
const HTTP_CHUNK: usize = 16 * 1024;
/// How long a `cdp` action waits for its answer, connecting included.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// The id of a `cdp` action's one command on its own connection.
const COMMAND_ID: u64 = 1;

/// A WebSocket to a browser target.
pub type CdpSocket = WebSocketStream<TcpStream>;

/// Why a CDP command or session failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpFailure {
    /// A stable code: `target_not_found`, `cdp_error`, `payload_too_large`
    /// or `cdp_unavailable`.
    pub code: &'static str,
    /// Why, for people.
    pub message: String,
}

impl CdpFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new("cdp_unavailable", message)
    }
}

impl fmt::Display for CdpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<WsError> for CdpFailure {
    fn from(error: WsError) -> Self {
        match error {
            WsError::Capacity(_) => Self::new(
                "payload_too_large",
                format!("a CDP message holds at most {MAX_CDP_MESSAGE_BYTES} bytes"),
            ),
            other => {
                Self::unavailable(format!("the browser's DevTools connection failed: {other}"))
            }
        }
    }
}

/// What a connection that names no target reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultTarget {
    /// The browser itself, from `/json/version`: a CDP client's session,
    /// which finds and attaches to pages with the browser-wide `Target`
    /// commands.
    Browser,
    /// The first page, or the browser when there is none: a one-shot
    /// command, which runs where a page is.
    FirstPage,
}

/// The browser's `DevTools` on the Seat's loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Browser {
    port: u16,
}

impl Browser {
    /// The browser whose `DevTools` listen on `127.0.0.1:port`.
    #[must_use]
    pub const fn new(port: u16) -> Self {
        Self { port }
    }

    /// The `DevTools` port.
    #[must_use]
    pub const fn port(self) -> u16 {
        self.port
    }

    /// The `DevTools` WebSocket URL of `target` or, without one, of what
    /// `default` names.
    ///
    /// # Errors
    ///
    /// `target_not_found` when there is no such target; `cdp_unavailable`
    /// when the browser can't be reached, answers nonsense or names an
    /// address off the Seat's loopback.
    pub async fn target_url(
        self,
        target: Option<&CdpTarget>,
        default: DefaultTarget,
    ) -> Result<String, CdpFailure> {
        let found = match (target, default) {
            (Some(target), _) => self
                .targets()
                .await?
                .into_iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(target.as_str()))
                .ok_or_else(|| {
                    CdpFailure::new(
                        "target_not_found",
                        format!("the browser has no target {target}"),
                    )
                })?,
            (None, DefaultTarget::FirstPage) => {
                let page = self
                    .targets()
                    .await?
                    .into_iter()
                    .find(|entry| entry.get("type").and_then(Value::as_str) == Some("page"));
                match page {
                    Some(page) => page,
                    None => self.get_json("/json/version").await?,
                }
            }
            (None, DefaultTarget::Browser) => self.get_json("/json/version").await?,
        };
        let url = found
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| CdpFailure::unavailable("the target has no DevTools address"))?;
        self.check_url(url)
    }

    /// The browser's targets, from `/json/list`.
    async fn targets(self) -> Result<Vec<Value>, CdpFailure> {
        match self.get_json("/json/list").await? {
            Value::Array(targets) => Ok(targets),
            _ => Err(CdpFailure::unavailable(
                "the browser's target list isn't a list",
            )),
        }
    }

    /// Opens a WebSocket to `target`, as [`Browser::target_url`] finds it.
    ///
    /// # Errors
    ///
    /// As [`Browser::target_url`], and `cdp_unavailable` when the
    /// WebSocket doesn't open.
    pub async fn connect(
        self,
        target: Option<&CdpTarget>,
        default: DefaultTarget,
    ) -> Result<(String, CdpSocket), CdpFailure> {
        let url = self.target_url(target, default).await?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_CDP_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_CDP_MESSAGE_BYTES));
        let handshake = async {
            let stream = self.dial().await?;
            let (socket, _) =
                tokio_tungstenite::client_async_with_config(url.as_str(), stream, Some(config))
                    .await?;
            Ok::<_, CdpFailure>(socket)
        };
        let socket = timeout(HTTP_TIMEOUT, handshake).await.map_err(|_| {
            CdpFailure::unavailable("the browser's DevTools didn't answer in time")
        })??;
        Ok((url, socket))
    }

    /// Sends `method` with `params` to `target`, or the first page, on a
    /// connection of its own and returns its result, skipping the events
    /// that come before it.
    ///
    /// # Errors
    ///
    /// As [`Browser::connect`]; `cdp_error` when the browser answers with an
    /// error, and `cdp_unavailable` when it doesn't answer within
    /// [`COMMAND_TIMEOUT`].
    pub async fn command(
        self,
        method: &CdpMethod,
        params: &Value,
        target: Option<&CdpTarget>,
    ) -> Result<Value, CdpFailure> {
        timeout(COMMAND_TIMEOUT, self.run_command(method, params, target))
            .await
            .unwrap_or_else(|_| {
                Err(CdpFailure::unavailable(format!(
                    "the browser didn't answer within {} s",
                    COMMAND_TIMEOUT.as_secs()
                )))
            })
    }

    async fn run_command(
        self,
        method: &CdpMethod,
        params: &Value,
        target: Option<&CdpTarget>,
    ) -> Result<Value, CdpFailure> {
        let (_, mut socket) = self.connect(target, DefaultTarget::FirstPage).await?;
        let mut request = serde_json::Map::new();
        request.insert("id".to_owned(), COMMAND_ID.into());
        request.insert("method".to_owned(), method.as_str().into());
        if !params.is_null() {
            request.insert("params".to_owned(), params.clone());
        }
        socket
            .send(Message::text(Value::Object(request).to_string()))
            .await?;
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message? else {
                continue;
            };
            let Ok(Value::Object(mut reply)) = serde_json::from_str::<Value>(text.as_str()) else {
                continue;
            };
            if reply.get("id").and_then(Value::as_u64) != Some(COMMAND_ID) {
                continue;
            }
            let _ = socket.close(None).await;
            if let Some(error) = reply.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the browser refused the command");
                return Err(CdpFailure::new("cdp_error", message));
            }
            return Ok(reply.remove("result").unwrap_or(Value::Null));
        }
        Err(CdpFailure::unavailable(
            "the browser closed the connection before answering",
        ))
    }

    /// Refuses a WebSocket URL anywhere but the `DevTools`' own address: only
    /// `ws://127.0.0.1:<port>/` and a plain path.
    fn check_url(self, url: &str) -> Result<String, CdpFailure> {
        let prefix = format!("ws://127.0.0.1:{}/", self.port);
        let plain = |path: &str| {
            !path.is_empty()
                && path
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        };
        match url.strip_prefix(&prefix) {
            Some(path) if plain(path) => Ok(url.to_owned()),
            _ => Err(CdpFailure::unavailable(
                "the browser named a DevTools address off the Seat's loopback",
            )),
        }
    }

    async fn dial(self) -> Result<TcpStream, CdpFailure> {
        TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))
            .await
            .map_err(|error| {
                CdpFailure::unavailable(format!("the browser's DevTools aren't reachable: {error}"))
            })
    }

    async fn get_json(self, path: &str) -> Result<Value, CdpFailure> {
        timeout(HTTP_TIMEOUT, self.fetch(path))
            .await
            .unwrap_or_else(|_| {
                Err(CdpFailure::unavailable(
                    "the browser's DevTools didn't answer in time",
                ))
            })
    }

    /// `GET path` over HTTP/1.1. The answer ends at its `Content-Length`
    /// when it gives one, as the browser's `DevTools` server keeps the
    /// connection open after it whatever the request asks; without one, it
    /// ends when the connection does.
    async fn fetch(self, path: &str) -> Result<Value, CdpFailure> {
        let failed = |error: std::io::Error| {
            CdpFailure::unavailable(format!("the browser's DevTools failed: {error}"))
        };
        let nonsense = || CdpFailure::unavailable("the browser's DevTools answered nonsense");
        let too_much = || CdpFailure::unavailable("the browser's DevTools answered too much");
        let mut stream = self.dial().await?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            self.port
        );
        stream.write_all(request.as_bytes()).await.map_err(failed)?;
        let mut response = Vec::new();
        let mut chunk = vec![0; HTTP_CHUNK];
        // Where the body starts and, if the head gives it, where it ends.
        let mut body: Option<(usize, Option<usize>)> = None;
        loop {
            let read = stream.read(&mut chunk).await.map_err(failed)?;
            if read == 0 {
                break;
            }
            response.extend_from_slice(&chunk[..read]);
            if body.is_none()
                && let Some(head_end) = response.windows(4).position(|window| window == b"\r\n\r\n")
            {
                let start = head_end + 4;
                let end = match http_head(&response[..head_end]).ok_or_else(nonsense)? {
                    BodyEnd::Length(length) => {
                        let end = start.checked_add(length).ok_or_else(too_much)?;
                        if end > MAX_HTTP_RESPONSE {
                            return Err(too_much());
                        }
                        Some(end)
                    }
                    BodyEnd::Close => None,
                };
                body = Some((start, end));
            }
            if let Some((start, Some(end))) = body
                && response.len() >= end
            {
                return parse_json(&response[start..end]).ok_or_else(nonsense);
            }
            if response.len() > MAX_HTTP_RESPONSE {
                return Err(too_much());
            }
        }
        // The connection ended: the answer is whole only without a length.
        match body {
            Some((start, None)) => parse_json(&response[start..]).ok_or_else(nonsense),
            _ => Err(nonsense()),
        }
    }
}

fn parse_json(body: &[u8]) -> Option<Value> {
    serde_json::from_slice(body).ok()
}

/// Checks the head of an HTTP/1.x response, without its blank line: a
/// `200` status, no `Transfer-Encoding` (the `DevTools` never send a
/// chunked body) and at most one `Content-Length` value, its digits
/// alone (RFC 9110, 8.6). Gives where the body ends.
fn http_head(head: &[u8]) -> Option<BodyEnd> {
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let mut status = lines.next()?.split(' ');
    if !status.next()?.starts_with("HTTP/1.") || status.next()? != "200" {
        return None;
    }
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length") {
            // A list of identical values is one value; different ones are
            // an error.
            for value in value
                .split(',')
                .map(|value| value.trim_matches([' ', '\t']))
            {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let value = value.parse::<usize>().ok()?;
                if length.is_some_and(|length| length != value) {
                    return None;
                }
                length = Some(value);
            }
        }
    }
    Some(length.map_or(BodyEnd::Close, BodyEnd::Length))
}

/// Where an HTTP answer's body ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyEnd {
    /// After this many bytes.
    Length(usize),
    /// When the connection does.
    Close,
}

/// Carries a session between the host and its target until either side
/// closes it: the host's text to the browser, the browser's back as
/// [`GuestMessage::CdpMessage`]. When the browser ends it, the host hears
/// [`GuestMessage::CdpClosed`], as it does when the browser sends a message
/// too large for the host; when the host ends it (`from_host` closes), the
/// WebSocket is closed quietly.
pub async fn relay(
    mut socket: CdpSocket,
    session: u64,
    mut from_host: BudgetedReceiver,
    to_host: &mpsc::Sender<GuestMessage>,
) {
    let failure = loop {
        tokio::select! {
            text = from_host.recv() => {
                let Some(Received::Message(text)) = text else {
                    let _ = socket.close(None).await;
                    return;
                };
                // Its bytes go back to the budget before the send waits on
                // a browser that fell behind.
                let text = text.into_text();
                if let Err(error) = socket.send(Message::text(text)).await {
                    break Some(CdpFailure::from(error));
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    let message = GuestMessage::CdpMessage {
                        session,
                        text: text.as_str().to_owned(),
                    };
                    // Escaped as JSON, a message within the WebSocket's
                    // limit can grow past the connection's: the session
                    // closes here, its slot freed, rather than lose it.
                    if encode_guest_message(&message).is_err() {
                        break Some(CdpFailure::new(
                            "payload_too_large",
                            format!(
                                "a message from the browser is larger than {MAX_MESSAGE_LEN} bytes once escaped"
                            ),
                        ));
                    }
                    if to_host.send(message).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break None,
                Some(Ok(_)) => {}
                Some(Err(error)) => break Some(CdpFailure::from(error)),
            },
        }
    };
    // Its slot frees before the host hears it closed.
    drop(from_host);
    let (code, reason) = match failure {
        Some(failure) => (Some(failure.code.to_owned()), Some(failure.message)),
        None => (None, Some("the browser closed the session".to_owned())),
    };
    let _ = to_host
        .send(GuestMessage::CdpClosed {
            session,
            code,
            reason,
        })
        .await;
}

#[cfg(test)]
#[path = "../tests/support/cdp.rs"]
pub(crate) mod fake;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::fake::{FakeCdp, page};
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn method(name: &str) -> CdpMethod {
        CdpMethod::try_from(name.to_owned()).expect("valid")
    }

    #[test]
    fn a_session_reaches_the_browser_and_a_command_the_first_page_unless_one_is_named() {
        runtime().block_on(async {
            let fake = FakeCdp::start(|port| {
                json!([
                    { "id": "W", "type": "service_worker", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/worker/W") },
                    page(port, "A"),
                    page(port, "B"),
                ])
            })
            .await;
            let browser = Browser::new(fake.port);
            let url = |path: &str| Ok(format!("ws://127.0.0.1:{}/devtools/{path}", fake.port));
            // A client's session finds pages itself, through the browser.
            assert_eq!(
                browser.target_url(None, DefaultTarget::Browser).await,
                url("browser/fake")
            );
            assert_eq!(
                browser.target_url(None, DefaultTarget::FirstPage).await,
                url("page/A")
            );
            let b: CdpTarget = "B".parse().expect("valid");
            let missing: CdpTarget = "Z".parse().expect("valid");
            for default in [DefaultTarget::Browser, DefaultTarget::FirstPage] {
                assert_eq!(browser.target_url(Some(&b), default).await, url("page/B"));
                assert_eq!(
                    browser
                        .target_url(Some(&missing), default)
                        .await
                        .map_err(|failure| failure.code),
                    Err("target_not_found")
                );
            }
            // A session to the browser runs browser-wide commands there.
            let (_, mut socket) = browser
                .connect(None, DefaultTarget::Browser)
                .await
                .expect("connects");
            let command = json!({ "id": 1, "method": "Target.getTargets" });
            socket
                .send(Message::text(command.to_string()))
                .await
                .expect("sends");
            let reply = loop {
                let Some(Ok(Message::Text(text))) = socket.next().await else {
                    panic!("the browser went");
                };
                let reply: Value = serde_json::from_str(text.as_str()).expect("JSON");
                if reply.get("id").is_some() {
                    break reply;
                }
            };
            assert_eq!(reply["result"]["target"], "fake");
        });
    }

    #[test]
    fn without_a_page_a_command_runs_in_the_browser_itself() {
        runtime().block_on(async {
            let fake = FakeCdp::start(|_| json!([])).await;
            assert_eq!(
                Browser::new(fake.port)
                    .target_url(None, DefaultTarget::FirstPage)
                    .await,
                Ok(format!(
                    "ws://127.0.0.1:{}/devtools/browser/fake",
                    fake.port
                ))
            );
        });
    }

    #[test]
    fn a_target_off_the_devtools_address_is_never_dialled() {
        runtime().block_on(async {
            for url in [
                "ws://10.0.0.1:9222/devtools/page/A".to_owned(),
                "ws://localhost:{port}/devtools/page/A".to_owned(),
                "ws://127.0.0.1:1/devtools/page/A".to_owned(),
                "ws://127.0.0.1:{port}@evil.test/devtools/page/A".to_owned(),
                "ws://127.0.0.1:{port}/devtools/page/A?x=@evil.test".to_owned(),
                "wss://127.0.0.1:{port}/devtools/page/A".to_owned(),
                "ws://127.0.0.1:{port}/".to_owned(),
            ] {
                let fake = FakeCdp::start(move |port| {
                    json!([{
                        "id": "A",
                        "type": "page",
                        "webSocketDebuggerUrl": url.replace("{port}", &port.to_string()),
                    }])
                })
                .await;
                let failure = Browser::new(fake.port)
                    .command(&method("Fake.echo"), &Value::Null, None)
                    .await
                    .expect_err("refused");
                assert_eq!(failure.code, "cdp_unavailable");
                assert!(failure.message.contains("loopback"), "{failure}");
                assert_eq!(fake.sockets(), 0);
            }
        });
    }

    #[test]
    fn a_command_skips_events_and_returns_its_result_or_error() {
        runtime().block_on(async {
            let fake = FakeCdp::start(|port| json!([page(port, "A"), page(port, "B")])).await;
            let browser = Browser::new(fake.port);
            let b: CdpTarget = "B".parse().expect("valid");
            assert_eq!(
                browser
                    .command(&method("Fake.echo"), &json!({ "n": 1 }), Some(&b))
                    .await,
                Ok(json!({ "target": "B", "method": "Fake.echo", "params": { "n": 1 } }))
            );
            assert_eq!(
                browser
                    .command(&method("Fake.fail"), &Value::Null, None)
                    .await,
                Err(CdpFailure::new("cdp_error", "no such method"))
            );
        });
    }

    #[test]
    fn nothing_listening_is_unavailable() {
        runtime().block_on(async {
            let port = {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds");
                listener.local_addr().expect("address").port()
            };
            let failure = Browser::new(port)
                .target_url(None, DefaultTarget::Browser)
                .await
                .expect_err("unreachable");
            assert_eq!(failure.code, "cdp_unavailable");
        });
    }

    /// Serves `response` once on a free port, then closes the connection,
    /// or holds it open until the client goes when `hold` is set.
    async fn raw_server(response: &'static [u8], hold: bool) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = vec![0; 4096];
            let _ = stream.read(&mut request).await;
            stream.write_all(response).await.expect("writes");
            if hold {
                let mut rest = [0; 256];
                while matches!(stream.read(&mut rest).await, Ok(read) if read > 0) {}
            }
        });
        port
    }

    #[test]
    fn an_http_answer_ends_at_its_length_or_else_with_the_connection() {
        runtime().block_on(async {
            // Read as soon as its length is in, the connection still open.
            let port =
                raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]junk", true).await;
            let started = std::time::Instant::now();
            assert_eq!(Browser::new(port).fetch("/json/list").await, Ok(json!([])));
            assert!(started.elapsed() < HTTP_TIMEOUT / 2);
            let port = raw_server(b"HTTP/1.1 200 OK\r\n\r\n[1]", false).await;
            assert_eq!(Browser::new(port).fetch("/json/list").await, Ok(json!([1])));
            // Cut short of its length.
            let port = raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n[]", false).await;
            let failure = Browser::new(port)
                .fetch("/json/list")
                .await
                .expect_err("cut");
            assert_eq!(failure.code, "cdp_unavailable");
            // A length past what is read at all, refused from the head.
            let port = raw_server(
                b"HTTP/1.1 200 OK\r\nContent-Length: 9999999\r\n\r\n[]",
                true,
            )
            .await;
            let failure = Browser::new(port)
                .fetch("/json/list")
                .await
                .expect_err("too long");
            assert!(failure.message.contains("too much"), "{failure}");
        });
    }

    #[test]
    fn an_http_head_needs_a_200_and_one_plain_length() {
        assert_eq!(
            http_head(b"HTTP/1.1 200 OK\r\nContent-Length: 2"),
            Some(BodyEnd::Length(2))
        );
        assert_eq!(http_head(b"HTTP/1.0 200 OK"), Some(BodyEnd::Close));
        assert_eq!(
            http_head(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\ncontent-length: 2, 2"),
            Some(BodyEnd::Length(2))
        );
        for head in [
            &b"HTTP/1.1 404 Not Found"[..],
            b"HTTP/2 200",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2, 3",
            b"HTTP/1.1 200 OK\r\nContent-Length: +2",
            b"HTTP/1.1 200 OK\r\nContent-Length:",
            b"HTTP/1.1 200 OK\r\nno colon",
        ] {
            assert_eq!(http_head(head), None, "{}", String::from_utf8_lossy(head));
        }
    }

    #[test]
    fn a_message_too_large_once_escaped_closes_its_session() {
        runtime().block_on(async {
            let fake = FakeCdp::start(|port| json!([page(port, "A")])).await;
            let (_, socket) = Browser::new(fake.port)
                .connect(None, DefaultTarget::Browser)
                .await
                .expect("connects");
            let (to_session, from_host) = hotseat_proto::budgeted_queue(4);
            let (to_host, mut replies) = mpsc::channel(4);
            let relay = tokio::spawn(async move { relay(socket, 7, from_host, &to_host).await });
            let budget = hotseat_proto::ByteBudget::new(MAX_CDP_MESSAGE_BYTES);
            let flood = json!({ "id": 1, "method": "Fake.flood" }).to_string();
            to_session
                .push(budget.charge(flood).expect("fits"))
                .expect("queued");
            let closed = timeout(COMMAND_TIMEOUT, replies.recv())
                .await
                .expect("in time")
                .expect("a message");
            let GuestMessage::CdpClosed {
                session: 7, code, ..
            } = closed
            else {
                panic!("expected the session to close, got {closed:?}");
            };
            assert_eq!(code.as_deref(), Some("payload_too_large"));
            timeout(COMMAND_TIMEOUT, relay)
                .await
                .expect("ends")
                .expect("no panic");
            // The guest's slot for it is free.
            assert!(to_session.is_closed());
            assert!(replies.recv().await.is_none());
        });
    }
}
