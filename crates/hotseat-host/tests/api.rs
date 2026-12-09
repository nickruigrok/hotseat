//! The Seat API end to end: a real `hotseat-guest` (compositor, arbiter and
//! control server) in this process behind a test driver, the real
//! `SeatManager`, and the real HTTP and WebSocket server on a TCP port.
#![cfg(test)]

use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hotseat_guest::control::{self, Endpoint, GuestConfig, GuestError};
use hotseat_host::api::{self, ApiConfig};
use hotseat_host::profiles::{ProfileLease, Profiles};
use hotseat_host::{
    DriverKind, EgressGuard, GuestTransport, RunningSeat, SeatDriver, SeatManager, TokenSigner,
    ViewerScope,
};
use hotseat_proto::{
    ActionData, ActionOutcome, GuestMessage, HostMessage, InputEvent, SeatId, SeatMode, SeatSpec,
    StreamFrame, encode_guest_message, encode_host_message,
};
use http_body_util::{BodyExt, Full};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{HeaderMap, Method, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// The test host's token key, so tests can mint tokens of their own.
const KEY: [u8; 32] = [42; 32];
/// How long anything may take.
const TIMEOUT: Duration = Duration::from_secs(20);

// ---- A driver running the guest on a thread ----------------------------------

/// Starts each Seat as `hotseat-guest`'s control server on its own thread,
/// holding its profile, if it has one, as a real driver does. With
/// snapshots, a pause writes a stand-in snapshot to its target and keeps
/// the profile, and a restore starts a new guest that takes it over.
struct ThreadDriver {
    profiles: Profiles,
    snapshots: bool,
    /// How the next resume fails, if it is to.
    fail_resume: Mutex<Option<ResumeFailure>>,
}

/// Where a resume fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeFailure {
    /// The snapshot doesn't load.
    Restore,
    /// The restored guest speaks before it is ready.
    Boot,
    /// Discarding the pre-resume backup fails after boot.
    Commit,
}

impl ThreadDriver {
    fn with_snapshots() -> Self {
        Self {
            snapshots: true,
            ..Self::new()
        }
    }

    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let data = std::env::temp_dir().join(format!(
            "hs-api-data-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self {
            profiles: Profiles::new(&data),
            snapshots: false,
            fail_resume: Mutex::new(None),
        }
    }

    fn fail_next_resume(&self, failure: ResumeFailure) {
        *self.fail_resume.lock().expect("lock") = Some(failure);
    }

    /// A Seat holding `lease`, running a real guest or, when `broken`, one
    /// that speaks before it is ready.
    fn start(
        &self,
        spec: &SeatSpec,
        lease: Option<ProfileLease>,
        broken: bool,
        fail_commit: bool,
    ) -> hotseat_host::Result<Box<dyn RunningSeat>> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hs-api-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let socket = dir.join("host.sock");
        let thread = if broken {
            let listener = std::os::unix::net::UnixListener::bind(&socket)?;
            let early = encode_guest_message(&GuestMessage::ActionResult {
                id: 0,
                result: ActionOutcome::Ok {
                    data: ActionData::Empty,
                },
            })
            .expect("encodes");
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.write_all(&early);
                }
                Ok(())
            })
        } else {
            let config = GuestConfig {
                endpoint: Endpoint::Unix(socket.clone()),
                runtime_dir: dir.join("run"),
                viewport: spec.viewport,
                browser: "true".into(),
                browser_args: Vec::new(),
                egress: None,
                user: None,
                reap_children: false,
                xwayland: None,
            };
            std::thread::spawn(move || control::run(&config))
        };
        Ok(Box::new(ThreadSeat {
            snapshots: self.snapshots,
            transport: GuestTransport::Unix(socket.clone()),
            socket,
            dir,
            thread,
            lease: Mutex::new(lease),
            fail_commit,
        }))
    }
}

struct ThreadSeat {
    snapshots: bool,
    transport: GuestTransport,
    socket: PathBuf,
    dir: PathBuf,
    thread: JoinHandle<Result<(), GuestError>>,
    lease: Mutex<Option<ProfileLease>>,
    fail_commit: bool,
}

#[async_trait]
impl SeatDriver for ThreadDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Libkrun
    }

    fn supports_snapshots(&self) -> bool {
        self.snapshots
    }

    fn supports_egress(&self) -> bool {
        false
    }

    async fn create(
        &self,
        spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
    ) -> hotseat_host::Result<Box<dyn RunningSeat>> {
        let lease = spec
            .profile
            .as_ref()
            .map(|profile| self.profiles.acquire(profile.as_str()))
            .transpose()?;
        self.start(spec, lease, false, false)
    }

    async fn restore(
        &self,
        _snapshot: &Path,
        spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
        lease: &mut Option<ProfileLease>,
    ) -> hotseat_host::Result<Box<dyn RunningSeat>> {
        if !self.snapshots {
            return Err(hotseat_host::HostError::SnapshotsUnsupported(
                DriverKind::Libkrun,
            ));
        }
        let failure = self.fail_resume.lock().expect("lock").take();
        if failure == Some(ResumeFailure::Restore) {
            return Err(hotseat_host::HostError::Driver(
                "the snapshot didn't load".to_owned(),
            ));
        }
        let lease = match &spec.profile {
            Some(profile) => Some(match lease.take() {
                Some(held) => held,
                None => self.profiles.acquire(profile.as_str())?,
            }),
            None => None,
        };
        self.start(
            spec,
            lease,
            failure == Some(ResumeFailure::Boot),
            failure == Some(ResumeFailure::Commit),
        )
    }
}

#[async_trait]
impl RunningSeat for ThreadSeat {
    fn transport(&self) -> &GuestTransport {
        &self.transport
    }

    async fn pause(&self, target: &Path) -> hotseat_host::Result<()> {
        if !self.snapshots {
            return Err(hotseat_host::HostError::SnapshotsUnsupported(
                DriverKind::Libkrun,
            ));
        }
        std::fs::create_dir_all(target)?;
        std::fs::write(target.join("vm.mem"), "memory")?;
        Ok(())
    }

    fn take_profile_lease(&self) -> Option<ProfileLease> {
        self.lease.lock().expect("lock").take()
    }

    fn put_profile_lease(&self, lease: ProfileLease) {
        *self.lease.lock().expect("lock") = Some(lease);
    }

    fn commit_resume(&self) -> hotseat_host::Result<()> {
        if self.fail_commit {
            return Err(hotseat_host::HostError::Driver(
                "discarding the pre-resume backup failed".to_owned(),
            ));
        }
        Ok(())
    }

    async fn destroy(self: Box<Self>) -> hotseat_host::Result<()> {
        let ThreadSeat {
            socket,
            dir,
            thread,
            lease,
            ..
        } = *self;
        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            // A guest whose host hung up waits for the next one.
            if !thread.is_finished()
                && let Ok(mut host) = UnixStream::connect(&socket)
            {
                let shutdown = encode_host_message(&HostMessage::Shutdown).expect("encodes");
                let _ = host.write_all(&shutdown);
            }
            let _ = thread.join();
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await
        .expect("joins");
        drop(lease);
        Ok(())
    }
}

// ---- A driver whose guest stops reading ---------------------------------------

/// Starts each Seat as a guest that says `Ready`, then reads nothing until
/// the test hangs it up, as a stalled or crashing guest would.
#[derive(Default)]
struct SilentDriver {
    guest: Arc<Mutex<Option<UnixStream>>>,
}

impl SilentDriver {
    /// The guest goes, without the host asking.
    fn hang_up(&self) {
        drop(self.guest.lock().expect("lock").take());
    }
}

struct SilentSeat {
    transport: GuestTransport,
    dir: PathBuf,
    guest: Arc<Mutex<Option<UnixStream>>>,
}

#[async_trait]
impl SeatDriver for SilentDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Libkrun
    }

    fn supports_snapshots(&self) -> bool {
        false
    }

    fn supports_egress(&self) -> bool {
        false
    }

    async fn create(
        &self,
        spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
    ) -> hotseat_host::Result<Box<dyn RunningSeat>> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hs-silent-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let socket = dir.join("guest.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let ready = encode_guest_message(&GuestMessage::Ready {
            viewport: spec.viewport,
            mode: SeatMode::Agent,
        })
        .expect("encodes");
        let guest = Arc::clone(&self.guest);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept()
                && stream.write_all(&ready).is_ok()
            {
                *guest.lock().expect("lock") = Some(stream);
            }
        });
        Ok(Box::new(SilentSeat {
            transport: GuestTransport::Unix(socket),
            dir,
            guest: Arc::clone(&self.guest),
        }))
    }

    async fn restore(
        &self,
        _snapshot: &Path,
        _spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
        _lease: &mut Option<ProfileLease>,
    ) -> hotseat_host::Result<Box<dyn RunningSeat>> {
        Err(hotseat_host::HostError::SnapshotsUnsupported(
            DriverKind::Libkrun,
        ))
    }
}

#[async_trait]
impl RunningSeat for SilentSeat {
    fn transport(&self) -> &GuestTransport {
        &self.transport
    }

    async fn pause(&self, _target: &Path) -> hotseat_host::Result<()> {
        Err(hotseat_host::HostError::SnapshotsUnsupported(
            DriverKind::Libkrun,
        ))
    }

    async fn destroy(self: Box<Self>) -> hotseat_host::Result<()> {
        drop(self.guest.lock().expect("lock").take());
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

// ---- The host on a TCP port ----------------------------------------------------

struct Host {
    addr: SocketAddr,
    manager: Arc<SeatManager>,
    api_key: Option<String>,
}

impl Host {
    async fn start(api_key: Option<&str>) -> Self {
        Self::start_on(Arc::new(ThreadDriver::new()), api_key).await
    }

    async fn start_on(driver: Arc<dyn SeatDriver>, api_key: Option<&str>) -> Self {
        let manager = SeatManager::new(driver, TokenSigner::from_key(KEY)).expect("a manager");
        Self::serve(Arc::new(manager), api_key).await
    }

    async fn serve(manager: Arc<SeatManager>, api_key: Option<&str>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        let router = api::router(
            Arc::clone(&manager),
            ApiConfig {
                api_key: api_key.map(str::to_owned),
                listen: addr,
            },
        );
        tokio::spawn(api::serve(listener, router, std::future::pending()));
        Self {
            addr,
            manager,
            api_key: api_key.map(str::to_owned),
        }
    }

    async fn stop(self) {
        self.manager.shutdown_all().await;
    }

    /// Sends a request with the host's API key, if it has one.
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Answer {
        let auth = self.api_key.as_ref().map(|key| format!("Bearer {key}"));
        let headers: Vec<(&str, &str)> = auth
            .as_deref()
            .map(|auth| ("authorization", auth))
            .into_iter()
            .collect();
        self.request(method, path, &headers, body).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Answer {
        let stream = TcpStream::connect(self.addr).await.expect("connects");
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("handshakes");
        tokio::spawn(connection);
        let mut request = hyper::Request::builder().method(method).uri(path);
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            request = request.header("host", self.addr.to_string());
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Bytes::from(serde_json::to_vec(&body).expect("json"))
            }
            None => Bytes::new(),
        };
        let response = tokio::time::timeout(
            TIMEOUT,
            sender.send_request(request.body(Full::new(body)).expect("request")),
        )
        .await
        .expect("answers in time")
        .expect("answers");
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        Answer {
            status,
            headers,
            body,
        }
    }

    async fn create_seat(&self, spec: Value) -> SeatId {
        let answer = self.call(Method::POST, "/v1/seats", Some(spec)).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text());
        answer.json()["id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("valid id")
    }

    async fn viewer_token(&self, id: &SeatId, mode: &str) -> String {
        self.viewer_token_lasting(id, mode, 60).await
    }

    async fn viewer_token_lasting(&self, id: &SeatId, mode: &str, ttl_seconds: u64) -> String {
        let answer = self
            .call(
                Method::POST,
                &format!("/v1/seats/{id}/viewer-tokens"),
                Some(json!({ "mode": mode, "ttlSeconds": ttl_seconds })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.text());
        let body = answer.json();
        assert_eq!(
            body["streamUrl"],
            format!("ws://{}/v1/seats/{id}/stream", self.addr)
        );
        body["token"].as_str().expect("token").to_owned()
    }

    /// Opens a WebSocket with `protocols` and extra `headers`; the error
    /// answer's status when it is refused.
    async fn websocket(
        &self,
        path: &str,
        protocols: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Result<(Socket, Option<String>), StatusCode> {
        let mut request = format!("ws://{}{path}", self.addr)
            .into_client_request()
            .expect("request");
        if let Some(protocols) = protocols {
            request.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_str(protocols).expect("header"),
            );
        }
        for (name, value) in headers {
            request.headers_mut().insert(
                HeaderName::from_bytes(name.as_bytes()).expect("name"),
                HeaderValue::from_str(value).expect("value"),
            );
        }
        let stream = TcpStream::connect(self.addr).await.expect("connects");
        match tokio_tungstenite::client_async(request, stream).await {
            Ok((socket, response)) => {
                let protocol = response
                    .headers()
                    .get("sec-websocket-protocol")
                    .map(|value| value.to_str().expect("ascii").to_owned());
                Ok((socket, protocol))
            }
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => Err(response.status()),
            Err(error) => panic!("the handshake failed: {error}"),
        }
    }

    async fn stream(&self, id: &SeatId, token: &str) -> Socket {
        let (socket, protocol) = self
            .websocket(
                &format!("/v1/seats/{id}/stream"),
                Some(&format!("hotseat.v1, hotseat.token.{token}")),
                &[],
            )
            .await
            .expect("upgrades");
        assert_eq!(protocol.as_deref(), Some("hotseat.v1"));
        socket
    }

    async fn mode(&self, id: &SeatId) -> String {
        let answer = self
            .call(Method::GET, &format!("/v1/seats/{id}"), None)
            .await;
        answer.json()["mode"].as_str().expect("mode").to_owned()
    }
}

type Socket = WebSocketStream<TcpStream>;

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("json")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn error_code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .expect("error envelope")
            .to_owned()
    }
}

/// The next stream frame.
async fn next_frame(socket: &mut Socket) -> StreamFrame {
    loop {
        let message = tokio::time::timeout(TIMEOUT, socket.next())
            .await
            .expect("a frame in time")
            .expect("open")
            .expect("valid");
        if let Message::Binary(data) = message {
            let (frame, used) = StreamFrame::decode(&data).expect("decodes");
            assert_eq!(used, data.len());
            return frame;
        }
    }
}

/// The next event.
async fn next_event(socket: &mut Socket) -> Value {
    loop {
        let message = tokio::time::timeout(TIMEOUT, socket.next())
            .await
            .expect("an event in time")
            .expect("open")
            .expect("valid");
        if let Message::Text(text) = message {
            return serde_json::from_str(&text).expect("json");
        }
    }
}

/// Waits until the host has handed the guest everything `socket` sent:
/// it reads a viewer's messages in order, answering a ping only after the
/// frames before it.
async fn flushed(socket: &mut Socket) {
    socket
        .send(Message::Ping(Bytes::from_static(b"sync")))
        .await
        .expect("pings");
    loop {
        let message = tokio::time::timeout(TIMEOUT, socket.next())
            .await
            .expect("a pong in time")
            .expect("open")
            .expect("valid");
        if matches!(message, Message::Pong(_)) {
            return;
        }
    }
}

/// Reads until the host closes `socket`, within `within`; the close frame
/// it sent, if any.
async fn closed(socket: &mut Socket, within: Duration) -> Option<CloseFrame> {
    tokio::time::timeout(within, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => return frame,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return None,
            }
        }
    })
    .await
    .expect("closed in time")
}

fn mode_frame(mode: SeatMode) -> Message {
    let frame = StreamFrame::Mode {
        mode,
        actor_id: String::new(),
        reason: None,
    };
    Message::Binary(Bytes::from(frame.encode().expect("encodes")))
}

// ---- Tests ---------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_seat_lives_its_whole_life_over_http() {
    let host = Host::start(None).await;
    let health = host.call(Method::GET, "/v1/health", None).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(
        health.json(),
        json!({ "status": "ok", "driver": "libkrun", "seats": 0 })
    );

    let id = host
        .create_seat(json!({ "viewport": { "width": 800, "height": 600 } }))
        .await;
    let listed = host.call(Method::GET, "/v1/seats", None).await;
    assert_eq!(listed.status, StatusCode::OK);
    let listed = listed.json();
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert_eq!(listed[0]["id"], id.as_str());

    let seat = host
        .call(Method::GET, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(seat.status, StatusCode::OK);
    let seat = seat.json();
    assert_eq!(seat["status"], "running");
    assert_eq!(seat["mode"], "agent");
    assert_eq!(seat["spec"]["viewport"]["width"], 800);
    assert_eq!(seat["spec"]["theme"], "light");

    let updated = host
        .call(
            Method::PATCH,
            &format!("/v1/seats/{id}"),
            Some(json!({ "theme": "dark" })),
        )
        .await;
    assert_eq!(updated.status, StatusCode::OK, "{}", updated.text());
    assert_eq!(updated.json()["spec"]["theme"], "dark");

    let paused = host
        .call(Method::POST, &format!("/v1/seats/{id}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(paused.error_code(), "snapshots_unsupported");

    let deleted = host
        .call(Method::DELETE, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let gone = host
        .call(Method::GET, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(gone.error_code(), "seat_not_found");

    let invalid = host.call(Method::GET, "/v1/seats/Not%20Valid", None).await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid.error_code(), "invalid_seat_id");
    let bad_spec = host
        .call(
            Method::POST,
            "/v1/seats",
            Some(json!({ "viewport": { "width": 0, "height": 600 } })),
        )
        .await;
    assert_eq!(bad_spec.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_spec.error_code(), "invalid_request");
    let unknown = host
        .call(Method::POST, "/v1/seats", Some(json!({ "imgae": "x" })))
        .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert_eq!(unknown.error_code(), "invalid_request");
    assert_eq!(
        host.call(Method::GET, "/v1/health", None).await.json()["seats"],
        0
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_key_guards_every_route_but_health_and_the_stream() {
    let host = Host::start(Some("s3cret")).await;
    let none = host.request(Method::GET, "/v1/seats", &[], None).await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    assert_eq!(none.error_code(), "unauthorized");
    let wrong = host
        .request(
            Method::GET,
            "/v1/seats",
            &[("authorization", "Bearer s3cres")],
            None,
        )
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    let right = host.call(Method::GET, "/v1/seats", None).await;
    assert_eq!(right.status, StatusCode::OK);
    let health = host.request(Method::GET, "/v1/health", &[], None).await;
    assert_eq!(health.status, StatusCode::OK);

    // The events take the key, or a token; not nothing.
    let id = host.create_seat(json!({})).await;
    assert_eq!(
        host.websocket(&format!("/v1/seats/{id}/events"), None, &[])
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert!(
        host.websocket(
            &format!("/v1/seats/{id}/events"),
            None,
            &[("authorization", "Bearer s3cret")],
        )
        .await
        .is_ok()
    );
    let token = host.viewer_token(&id, "observe").await;
    assert!(
        host.websocket(
            &format!("/v1/seats/{id}/events"),
            Some(&format!("hotseat.v1, hotseat.token.{token}")),
            &[],
        )
        .await
        .is_ok()
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_from_elsewhere_and_rebound_names_are_refused() {
    let host = Host::start(None).await;
    let cross = host
        .request(
            Method::POST,
            "/v1/seats",
            &[("origin", "https://evil.example")],
            Some(json!({})),
        )
        .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN);
    assert_eq!(cross.error_code(), "forbidden");
    let rebound = host
        .request(
            Method::GET,
            "/v1/seats",
            &[("host", "rebound.example:7420")],
            None,
        )
        .await;
    assert_eq!(rebound.status, StatusCode::FORBIDDEN);
    let same = host
        .request(
            Method::GET,
            "/v1/health",
            &[("origin", &format!("http://{}", host.addr))],
            None,
        )
        .await;
    assert_eq!(same.status, StatusCode::OK);
    assert_eq!(host.manager.seat_count(), 0);

    let page = host.request(Method::GET, "/viewer/seat_1", &[], None).await;
    assert_eq!(page.status, StatusCode::OK);
    let policy = page
        .headers
        .get("content-security-policy")
        .and_then(|value| value.to_str().ok())
        .expect("a policy");
    assert!(
        policy.starts_with("default-src 'none'; script-src 'sha256-"),
        "{policy}"
    );
    assert!(page.text().contains("<canvas"));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn actions_reach_the_real_guest() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let actions = format!("/v1/seats/{id}/actions");

    let screenshot = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "screenshot" })),
        )
        .await;
    assert_eq!(screenshot.status, StatusCode::OK, "{}", screenshot.text());
    assert_eq!(
        screenshot
            .headers
            .get("content-type")
            .map(HeaderValue::as_bytes),
        Some(&b"image/webp"[..])
    );
    assert_eq!(&screenshot.body[..4], b"RIFF");
    assert_eq!(&screenshot.body[8..12], b"WEBP");

    let windows = host
        .call(Method::POST, &actions, Some(json!({ "type": "windows" })))
        .await;
    assert_eq!(windows.status, StatusCode::OK);
    assert_eq!(windows.json(), json!({ "windows": [] }));

    let tree = host
        .call(Method::POST, &actions, Some(json!({ "type": "a11y_tree" })))
        .await;
    assert_eq!(tree.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(tree.error_code(), "unsupported");

    let moved = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "move", "x": 10, "y": 10 })),
        )
        .await;
    assert_eq!(moved.json(), json!({ "ok": true }));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stream_takes_only_a_valid_token_for_its_seat() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let other = host.create_seat(json!({})).await;
    let path = format!("/v1/seats/{id}/stream");
    let with = |token: &str| format!("hotseat.v1, hotseat.token.{token}");

    assert_eq!(
        host.websocket(&path, None, &[]).await.err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        host.websocket(&path, Some(&with("bogus.token")), &[])
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    let for_other = host.viewer_token(&other, "human").await;
    assert_eq!(
        host.websocket(&path, Some(&with(&for_other)), &[])
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    let expired = TokenSigner::from_key(KEY)
        .sign(&id, ViewerScope::Human, 1, 1_000)
        .expect("signs")
        .token;
    assert_eq!(
        host.websocket(&path, Some(&with(&expired)), &[])
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );

    let token = host.viewer_token(&id, "observe").await;
    let mut socket = host.stream(&id, &token).await;
    let StreamFrame::Config { viewport, mode, .. } = next_frame(&mut socket).await else {
        panic!("the stream didn't start with its config");
    };
    assert_eq!((viewport.width, viewport.height), (1440, 900));
    assert_eq!(mode, SeatMode::Agent);
    // The whole screen follows, as a picture.
    loop {
        if matches!(
            next_frame(&mut socket).await,
            StreamFrame::Tile { .. } | StreamFrame::Video { .. }
        ) {
            break;
        }
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_observer_can_never_take_over() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let token = host.viewer_token(&id, "observe").await;
    let mut observer = host.stream(&id, &token).await;

    observer
        .send(mode_frame(SeatMode::Human))
        .await
        .expect("sends");
    let input = StreamFrame::Input(InputEvent::PointerMove { x: 5, y: 5 });
    observer
        .send(Message::Binary(Bytes::from(
            input.encode().expect("encodes"),
        )))
        .await
        .expect("sends");
    flushed(&mut observer).await;
    // Anything the observer's frames did reached the guest before this.
    host.call(
        Method::POST,
        &format!("/v1/seats/{id}/actions"),
        Some(json!({ "type": "windows" })),
    )
    .await;
    assert_eq!(host.mode(&id).await, "agent");

    // A driver's token can.
    let token = host.viewer_token(&id, "human").await;
    let mut driver = host.stream(&id, &token).await;
    driver
        .send(mode_frame(SeatMode::Human))
        .await
        .expect("sends");
    loop {
        if let StreamFrame::Mode { mode, actor_id, .. } = next_frame(&mut driver).await {
            assert_eq!(mode, SeatMode::Human);
            assert!(actor_id.starts_with("viewer_"), "{actor_id}");
            break;
        }
    }
    assert_eq!(host.mode(&id).await, "human");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_takes_over_and_hands_back_over_http() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let (mut events, _) = host
        .websocket(&format!("/v1/seats/{id}/events"), None, &[])
        .await
        .expect("upgrades");
    let actions = format!("/v1/seats/{id}/actions");
    let mode = format!("/v1/seats/{id}/mode");
    let click = json!({ "type": "click", "x": 100, "y": 100 });

    let human = host
        .call(
            Method::POST,
            &mode,
            Some(json!({ "mode": "human", "actorId": "user_1" })),
        )
        .await;
    assert_eq!(human.status, StatusCode::OK, "{}", human.text());
    assert_eq!(human.json()["mode"], "human");
    assert_eq!(
        next_event(&mut events).await,
        json!({ "type": "mode_changed", "from": "agent", "to": "human", "actorId": "user_1" })
    );

    let refused = host.call(Method::POST, &actions, Some(click.clone())).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.error_code(), "seat_in_human_mode");

    let agent = host
        .call(
            Method::POST,
            &mode,
            Some(json!({ "mode": "agent", "actorId": "user_1", "note": "MFA done" })),
        )
        .await;
    assert_eq!(agent.json()["mode"], "agent");
    assert_eq!(
        next_event(&mut events).await,
        json!({
            "type": "mode_changed",
            "from": "human",
            "to": "agent",
            "actorId": "user_1",
            "note": "MFA done"
        })
    );
    let clicked = host.call(Method::POST, &actions, Some(click)).await;
    assert_eq!(clicked.status, StatusCode::OK, "{}", clicked.text());
    assert_eq!(clicked.json(), json!({ "ok": true }));
    assert_eq!(next_event(&mut events).await["type"], "action_performed");

    // Destroying the Seat tells its listeners, then closes.
    host.call(Method::DELETE, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(
        next_event(&mut events).await,
        json!({ "type": "status_changed", "status": "stopped" })
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn viewers_go_when_their_tokens_expire() {
    let host = Host::start(Some("s3cret")).await;
    let id = host.create_seat(json!({})).await;
    let ttl = 2;
    let token = host.viewer_token_lasting(&id, "human", ttl).await;
    let connected = Instant::now();
    let mut stream = host.stream(&id, &token).await;
    let (mut events, _) = host
        .websocket(
            &format!("/v1/seats/{id}/events"),
            Some(&format!("hotseat.v1, hotseat.token.{token}")),
            &[],
        )
        .await
        .expect("upgrades");
    let (mut keyed, _) = host
        .websocket(
            &format!("/v1/seats/{id}/events"),
            None,
            &[("authorization", "Bearer s3cret")],
        )
        .await
        .expect("upgrades");

    // Each goes within a second of its token's expiry, which is at most
    // `ttl` seconds away.
    let within = Duration::from_secs(ttl + 1);
    for socket in [&mut stream, &mut events] {
        let frame = closed(socket, within).await.expect("a close frame");
        assert_eq!(frame.code, CloseCode::Policy);
        assert_eq!(frame.reason.as_str(), "the viewer token expired");
    }
    assert!(connected.elapsed() <= within);

    // The API key's listener doesn't expire.
    host.call(
        Method::POST,
        &format!("/v1/seats/{id}/mode"),
        Some(json!({ "mode": "human" })),
    )
    .await;
    assert_eq!(next_event(&mut keyed).await["type"], "mode_changed");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn egress_a_driver_cant_enforce_is_refused() {
    let host = Host::start(None).await;
    let allowlist = json!({ "policy": "allowlist", "hosts": ["example.com"] });
    let created = host
        .call(
            Method::POST,
            "/v1/seats",
            Some(json!({ "egress": allowlist })),
        )
        .await;
    assert_eq!(
        created.status,
        StatusCode::BAD_REQUEST,
        "{}",
        created.text()
    );
    assert_eq!(created.error_code(), "invalid_request");
    assert_eq!(host.manager.seat_count(), 0);

    let id = host.create_seat(json!({})).await;
    let updated = host
        .call(
            Method::PATCH,
            &format!("/v1/seats/{id}"),
            Some(json!({ "egress": allowlist })),
        )
        .await;
    assert_eq!(
        updated.status,
        StatusCode::BAD_REQUEST,
        "{}",
        updated.text()
    );
    let seat = host
        .call(Method::GET, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(seat.json()["spec"]["egress"], json!({ "policy": "deny" }));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_runs_in_one_seat_at_a_time() {
    let host = Host::start(None).await;
    let first = host.create_seat(json!({ "profile": "work" })).await;
    let refused = host
        .call(
            Method::POST,
            "/v1/seats",
            Some(json!({ "profile": "work" })),
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text());
    assert_eq!(refused.error_code(), "profile_in_use");
    assert_eq!(host.manager.seat_count(), 1);
    let _other = host.create_seat(json!({ "profile": "home" })).await;

    let destroyed = host
        .call(Method::DELETE, &format!("/v1/seats/{first}"), None)
        .await;
    assert_eq!(destroyed.status, StatusCode::NO_CONTENT);
    let _again = host.create_seat(json!({ "profile": "work" })).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_seat_keeps_its_profile_until_it_resumes_or_goes() {
    let host = Host::start_on(Arc::new(ThreadDriver::with_snapshots()), None).await;
    let id = host.create_seat(json!({ "profile": "work" })).await;
    let seat = format!("/v1/seats/{id}");
    let in_use = async || {
        let refused = host
            .call(
                Method::POST,
                "/v1/seats",
                Some(json!({ "profile": "work" })),
            )
            .await;
        refused.status == StatusCode::CONFLICT && refused.error_code() == "profile_in_use"
    };

    let paused = host
        .call(Method::POST, &format!("{seat}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());
    assert!(in_use().await, "a paused Seat keeps its profile");
    let resumed = host
        .call(Method::POST, &format!("{seat}/resume"), None)
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.text());
    assert_eq!(resumed.json()["status"], "running");
    assert!(in_use().await, "the resumed Seat holds it");

    let paused = host
        .call(Method::POST, &format!("{seat}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());
    let deleted = host.call(Method::DELETE, &seat, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    let _again = host.create_seat(json!({ "profile": "work" })).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_that_fails_leaves_the_seat_paused_with_its_profile() {
    let driver = Arc::new(ThreadDriver::with_snapshots());
    let host = Host::start_on(Arc::clone(&driver) as Arc<dyn SeatDriver>, None).await;
    let id = host.create_seat(json!({ "profile": "work" })).await;
    let seat = format!("/v1/seats/{id}");
    let paused = host
        .call(Method::POST, &format!("{seat}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());

    for failure in [
        ResumeFailure::Restore,
        ResumeFailure::Boot,
        ResumeFailure::Commit,
    ] {
        driver.fail_next_resume(failure);
        let failed = host
            .call(Method::POST, &format!("{seat}/resume"), None)
            .await;
        assert!(
            !failed.status.is_success(),
            "{failure:?}: {}",
            failed.text()
        );
        let status = host.call(Method::GET, &seat, None).await;
        assert_eq!(status.json()["status"], "paused", "{failure:?}");
        let refused = host
            .call(
                Method::POST,
                "/v1/seats",
                Some(json!({ "profile": "work" })),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{failure:?}: {}",
            refused.text()
        );
        assert_eq!(refused.error_code(), "profile_in_use", "{failure:?}");
    }

    let resumed = host
        .call(Method::POST, &format!("{seat}/resume"), None)
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.text());
    let deleted = host.call(Method::DELETE, &seat, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    let _again = host.create_seat(json!({ "profile": "work" })).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_seat_takes_its_snapshot_when_it_goes() {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let root = std::env::temp_dir().join(format!(
        "hs-api-snapshots-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let manager = SeatManager::new_with_snapshots_dir(
        Arc::new(ThreadDriver::with_snapshots()),
        TokenSigner::from_key(KEY),
        &root,
    )
    .expect("a manager");
    assert_eq!(
        std::fs::metadata(&root).expect("made").permissions().mode() & 0o777,
        0o700,
        "only the host's user reads snapshots"
    );
    let host = Host::serve(Arc::new(manager), None).await;
    let id = host.create_seat(json!({})).await;
    let paused = host
        .call(Method::POST, &format!("/v1/seats/{id}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());
    assert_eq!(paused.json()["status"], "paused");
    let snapshot = root.join(id.as_str());
    assert!(snapshot.join("vm.mem").is_file(), "the snapshot is kept");

    let deleted = host
        .call(Method::DELETE, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!snapshot.exists(), "the snapshot goes with the Seat");
    assert!(root.is_dir(), "the root stays for other Seats");
    host.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_host_starts_no_seats() {
    let host = Host::start(None).await;
    host.manager.shutdown_all().await;
    let refused = host.call(Method::POST, "/v1/seats", Some(json!({}))).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.error_code(), "shutting_down");
    assert_eq!(host.manager.seat_count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_goes_when_its_token_expires_though_the_guest_stopped_reading() {
    let host = Host::start_on(Arc::new(SilentDriver::default()), None).await;
    let id = host.create_seat(json!({})).await;
    let ttl = 2;
    let token = host.viewer_token_lasting(&id, "human", ttl).await;
    let connected = Instant::now();
    let mut stream = host.stream(&id, &token).await;
    // Far more input than the host queues for a guest, and the guest's
    // socket holds: the host waits on the guest to take it.
    let key = StreamFrame::Input(InputEvent::KeyDown {
        keysym: 0x61,
        code: "KeyA".to_owned(),
    });
    let key = Message::Binary(Bytes::from(key.encode().expect("encodes")));
    for _ in 0..5_000 {
        tokio::time::timeout(TIMEOUT, stream.send(key.clone()))
            .await
            .expect("sends in time")
            .expect("sends");
    }

    let within = Duration::from_secs(ttl + 1);
    let frame = closed(&mut stream, within).await.expect("a close frame");
    assert_eq!(frame.code, CloseCode::Policy);
    assert!(connected.elapsed() <= within);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handover_the_guest_never_confirms_fails() {
    let driver = Arc::new(SilentDriver::default());
    let host = Host::start_on(Arc::clone(&driver) as Arc<dyn SeatDriver>, None).await;
    let id = host.create_seat(json!({})).await;
    let mode = format!("/v1/seats/{id}/mode");
    let human = json!({ "mode": "human", "actorId": "user_1" });

    let unconfirmed = host.call(Method::POST, &mode, Some(human.clone())).await;
    assert_eq!(unconfirmed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unconfirmed.error_code(), "seat_unavailable");
    assert_eq!(host.mode(&id).await, "agent");

    let answer = {
        let host = &host;
        let mode = &mode;
        async move { host.call(Method::POST, mode, Some(human)).await }
    };
    let (gone, ()) = tokio::join!(answer, async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        driver.hang_up();
    });
    assert_eq!(gone.status, StatusCode::BAD_GATEWAY);
    assert_eq!(gone.error_code(), "guest_unavailable");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seat_whose_guest_dies_is_stopped() {
    let driver = Arc::new(SilentDriver::default());
    let host = Host::start_on(Arc::clone(&driver) as Arc<dyn SeatDriver>, None).await;
    let id = host.create_seat(json!({})).await;
    let (mut events, _) = host
        .websocket(&format!("/v1/seats/{id}/events"), None, &[])
        .await
        .expect("upgrades");
    let seat = format!("/v1/seats/{id}");
    let status = |answer: &Answer| answer.json()["status"].clone();
    assert_eq!(
        status(&host.call(Method::GET, &seat, None).await),
        "running"
    );

    driver.hang_up();
    assert_eq!(
        next_event(&mut events).await,
        json!({ "type": "status_changed", "status": "stopped" })
    );
    // Said once: the listener closes after it.
    let after = tokio::time::timeout(TIMEOUT, events.next())
        .await
        .expect("closed in time");
    assert!(
        matches!(after, Some(Ok(Message::Close(_)) | Err(_)) | None),
        "{after:?}"
    );
    assert_eq!(
        status(&host.call(Method::GET, &seat, None).await),
        "stopped"
    );
    let listed = host.call(Method::GET, "/v1/seats", None).await;
    assert_eq!(listed.json()[0]["status"], "stopped", "{}", listed.text());

    let destroyed = host.call(Method::DELETE, &seat, None).await;
    assert!(destroyed.status.is_success(), "{}", destroyed.text());
    host.stop().await;
}
