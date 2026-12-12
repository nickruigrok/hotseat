//! The Seat API end to end: a real `hotseat-guest` (compositor, arbiter and
//! control server) in this process behind a test driver, the real
//! `SeatManager`, and the real HTTP and WebSocket server on a TCP port.
#![cfg(test)]

use std::io::{ErrorKind, Read, Write};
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
use hotseat_guest::cdp::DEFAULT_CDP_PORT;
use hotseat_guest::control::{self, Endpoint, GuestConfig, GuestError};
use hotseat_guest::damage::Rect;
use hotseat_guest::encoder::{AUDIO_FRAME_SAMPLES, AudioEncoder, VideoEncoder, VideoFrame};
use hotseat_host::api::{self, ApiConfig};
use hotseat_host::profiles::{ProfileLease, Profiles};
use hotseat_host::{
    DriverKind, EgressGuard, GuestTransport, RunningSeat, SeatDriver, SeatManager, TokenSigner,
    ViewerScope,
};
use hotseat_proto::{
    ActionData, ActionOutcome, GuestMessage, HostMessage, InputEvent, MAX_FILE_BYTES, SeatId,
    SeatMode, SeatSpec, StreamFrame, Viewport, encode_guest_message, encode_host_message,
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

use fake_cdp::{FakeCdp, page};
use mp4::{Mp4, avcc_units};

#[path = "../../hotseat-guest/tests/support/cdp.rs"]
mod fake_cdp;
#[path = "support/mp4.rs"]
mod mp4;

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
    /// Where its guests' browser `DevTools` listen.
    cdp_port: u16,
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

    fn with_cdp(port: u16) -> Self {
        Self {
            cdp_port: port,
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
            cdp_port: DEFAULT_CDP_PORT,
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
                contain_apps: false,
                xwayland: None,
                files_dir: Some(dir.join("files")),
                home: dir.join("home"),
                cdp_port: self.cdp_port,
                apps_dirs: Vec::new(),
                icon_dirs: Vec::new(),
                dbus_daemon: None,
                a11y: None,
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
            // A guest whose host hung up waits for the next one. Keep the
            // connection open while draining until EOF so `write_guest` cannot
            // hit EPIPE on `Ready` and drop `read_host` before it reads
            // `Shutdown`.
            let shutdown = encode_host_message(&HostMessage::Shutdown).expect("encodes");
            let give_up = Instant::now() + TIMEOUT;
            while !thread.is_finished() && Instant::now() < give_up {
                if let Ok(mut host) = UnixStream::connect(&socket) {
                    let _ = host.set_read_timeout(Some(Duration::from_millis(50)));
                    if host.write_all(&shutdown).is_ok() {
                        let mut sink = [0_u8; 4096];
                        while !thread.is_finished() && Instant::now() < give_up {
                            match host.read(&mut sink) {
                                Ok(0) => break,
                                Ok(_) => {}
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        ErrorKind::WouldBlock
                                            | ErrorKind::TimedOut
                                            | ErrorKind::Interrupted
                                    ) => {}
                                Err(_) => break,
                            }
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            let finished = thread.is_finished();
            if finished {
                let _ = thread.join();
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert!(finished, "test guest thread did not stop after Shutdown");
        })
        .await
        .expect("joins");
        drop(lease);
        Ok(())
    }
}

// ---- A driver whose guest stops reading ---------------------------------------

/// Starts each Seat as a guest that says `Ready` and what it was given to
/// say, then reads nothing until the test hangs it up, as a stalled or
/// crashing guest would.
#[derive(Default)]
struct SilentDriver {
    guest: Arc<Mutex<Option<UnixStream>>>,
    script: Vec<GuestMessage>,
}

impl SilentDriver {
    /// A guest that says `script` after `Ready`.
    fn speaking(script: Vec<GuestMessage>) -> Self {
        Self {
            script,
            ..Self::default()
        }
    }

    /// The guest goes, without the host asking.
    fn hang_up(&self) {
        drop(self.guest.lock().expect("lock").take());
    }

    /// The guest says `message`, once it is connected.
    async fn say(&self, message: &GuestMessage) {
        let bytes = encode_guest_message(message).expect("encodes");
        let started = Instant::now();
        loop {
            if let Some(stream) = self.guest.lock().expect("lock").as_mut() {
                stream.write_all(&bytes).expect("says");
                return;
            }
            assert!(started.elapsed() < TIMEOUT, "the guest connects in time");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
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
        let mut ready = encode_guest_message(&GuestMessage::Ready {
            viewport: spec.viewport,
            mode: SeatMode::Agent,
        })
        .expect("encodes");
        for message in &self.script {
            ready.extend(encode_guest_message(message).expect("encodes"));
        }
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
        Self::start_idling(driver, api_key, api::VIEWER_IDLE_TIMEOUT).await
    }

    /// A host whose stream viewers are disconnected when idle for `idle`.
    async fn start_idling(
        driver: Arc<dyn SeatDriver>,
        api_key: Option<&str>,
        idle: Duration,
    ) -> Self {
        let manager = SeatManager::new(driver, TokenSigner::from_key(KEY)).expect("a manager");
        Self::serve(Arc::new(manager), api_key, idle).await
    }

    async fn serve(manager: Arc<SeatManager>, api_key: Option<&str>, idle: Duration) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        let router = api::router(
            Arc::clone(&manager),
            ApiConfig {
                api_key: api_key.map(str::to_owned),
                listen: addr,
                viewer_idle_timeout: idle,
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

    /// Sends `body` as raw bytes with the host's API key, if it has one.
    async fn call_bytes(&self, method: Method, path: &str, body: Vec<u8>) -> Answer {
        let auth = self.api_key.as_ref().map(|key| format!("Bearer {key}"));
        let mut headers = vec![("content-type", "application/octet-stream")];
        headers.extend(auth.as_deref().map(|auth| ("authorization", auth)));
        self.send(method, path, &headers, Bytes::from(body)).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Answer {
        match body {
            Some(body) => {
                let mut headers = headers.to_vec();
                headers.push(("content-type", "application/json"));
                let body = Bytes::from(serde_json::to_vec(&body).expect("json"));
                self.send(method, path, &headers, body).await
            }
            None => self.send(method, path, headers, Bytes::new()).await,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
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
    assert!(policy.contains("; script-src 'sha256-"), "{policy}");
    assert!(policy.contains("' 'self'; style-src"), "{policy}");
    let worklet = host
        .request(Method::GET, "/viewer/audio-worklet.js", &[], None)
        .await;
    assert_eq!(worklet.status, StatusCode::OK);
    assert_eq!(
        worklet
            .headers
            .get("content-type")
            .map(HeaderValue::as_bytes),
        Some(&b"text/javascript; charset=utf-8"[..])
    );
    assert!(worklet.text().contains("registerProcessor("));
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

    // With no window open, there is no tree to read, no element to click
    // and no window with focus.
    let tree = host
        .call(Method::POST, &actions, Some(json!({ "type": "a11y_tree" })))
        .await;
    assert_eq!(tree.status, StatusCode::BAD_REQUEST);
    assert_eq!(tree.error_code(), "window_not_found");
    let by_ref = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "click", "ref": "e1" })),
        )
        .await;
    assert_eq!(by_ref.status, StatusCode::NOT_FOUND);
    assert_eq!(by_ref.error_code(), "element_not_found");
    let guarded = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "type", "text": "x", "expectedWindowId": "7" })),
        )
        .await;
    assert_eq!(guarded.status, StatusCode::CONFLICT);
    assert_eq!(guarded.error_code(), "window_focus_mismatch");

    let waited = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "wait", "ms": 50 })),
        )
        .await;
    assert_eq!(waited.json(), json!({ "ok": true }));
    let too_long = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "wait", "ms": 10_001 })),
        )
        .await;
    assert_eq!(too_long.status, StatusCode::BAD_REQUEST);

    let moved = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "move", "x": 10, "y": 10 })),
        )
        .await;
    assert_eq!(moved.json(), json!({ "ok": true }));

    // A secret sent as a number is refused without being echoed.
    let numeric_secret = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "type_secret", "secret": 482_913 })),
        )
        .await;
    assert_eq!(numeric_secret.status, StatusCode::BAD_REQUEST);
    assert_eq!(numeric_secret.error_code(), "invalid_request");
    assert!(
        !numeric_secret.text().contains("482913"),
        "{}",
        numeric_secret.text()
    );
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

    // A secret is typed, and its listeners never see it.
    let secret = json!({ "type": "type_secret", "secret": "hunter2" });
    let typed = host.call(Method::POST, &actions, Some(secret)).await;
    assert_eq!(typed.status, StatusCode::OK, "{}", typed.text());
    assert_eq!(
        next_event(&mut events).await,
        json!({
            "type": "action_performed",
            "actorId": "agent",
            "action": { "type": "type_secret", "secret": "[REDACTED]" }
        })
    );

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

/// Sends a key every `every` until the host closes `socket`; the close
/// frame it sent, if any.
async fn typing_until_closed(socket: &mut Socket, every: Duration) -> Option<CloseFrame> {
    let key = StreamFrame::Input(InputEvent::KeyDown {
        keysym: 0x61,
        code: "KeyA".to_owned(),
    });
    let key = Message::Binary(Bytes::from(key.encode().expect("encodes")));
    loop {
        if socket.send(key.clone()).await.is_err() {
            return None;
        }
        match tokio::time::timeout(every, socket.next()).await {
            Ok(Some(Ok(Message::Close(frame)))) => return frame,
            Ok(Some(Ok(_))) | Err(_) => {}
            Ok(Some(Err(_)) | None) => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_viewer_is_disconnected_but_a_busy_one_only_when_its_token_expires() {
    let idle = Duration::from_millis(300);
    let host = Host::start_idling(Arc::new(SilentDriver::default()), None, idle).await;
    let id = host.create_seat(json!({})).await;

    // Nobody at it: it goes once it has been idle that long.
    let token = host.viewer_token(&id, "human").await;
    let connected = Instant::now();
    let mut stream = host.stream(&id, &token).await;
    let frame = closed(&mut stream, TIMEOUT).await.expect("a close frame");
    assert_eq!(frame.code, CloseCode::Normal);
    assert_eq!(
        frame.reason.as_str(),
        "disconnected after 10 minutes of inactivity"
    );
    assert!(connected.elapsed() >= idle);

    // Someone typing stays, many idle spans long, until the token's
    // expiry ends it all the same.
    let ttl = 2;
    let token = host.viewer_token_lasting(&id, "human", ttl).await;
    let connected = Instant::now();
    let mut stream = host.stream(&id, &token).await;
    let frame = typing_until_closed(&mut stream, idle / 6)
        .await
        .expect("a close frame");
    assert_eq!(frame.code, CloseCode::Policy);
    assert_eq!(frame.reason.as_str(), "the viewer token expired");
    assert!(connected.elapsed() >= idle * 3);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn watching_an_agent_at_work_is_not_idling() {
    let idle = Duration::from_millis(300);
    let driver = Arc::new(SilentDriver::default());
    let host = Host::start_idling(Arc::clone(&driver) as Arc<dyn SeatDriver>, None, idle).await;
    let id = host.create_seat(json!({})).await;
    let token = host.viewer_token(&id, "observe").await;
    let mut stream = host.stream(&id, &token).await;

    // The agent drives and executes actions across many idle spans.
    let started = Instant::now();
    for step in 0..12 {
        driver
            .say(&GuestMessage::Event {
                event: hotseat_proto::SeatEvent::ActionPerformed {
                    actor_id: "agent".to_owned(),
                    action: hotseat_proto::ControlAction::Screenshot,
                },
            })
            .await;
        driver
            .say(&GuestMessage::Stream(StreamFrame::Video {
                ts_us: step,
                keyframe: true,
                h264: vec![0, 0, 0, 1, 0x65],
            }))
            .await;
        let seen = tokio::time::timeout(idle / 2, async {
            while !matches!(next_frame(&mut stream).await, StreamFrame::Video { .. }) {}
        });
        seen.await
            .expect("the viewer stays and sees the agent work");
        tokio::time::sleep(idle / 3).await;
    }
    assert!(started.elapsed() >= idle * 3);

    // Once the agent stops acting, even periodic video frames (such as a
    // recorded Seat's 1-minute taskbar clock tick) do not defeat the idle
    // timeout.
    let ticker = tokio::spawn({
        let driver = Arc::clone(&driver);
        async move {
            for ts_us in 100..110 {
                tokio::time::sleep(idle / 3).await;
                driver
                    .say(&GuestMessage::Stream(StreamFrame::Video {
                        ts_us,
                        keyframe: true,
                        h264: vec![0, 0, 0, 1, 0x65],
                    }))
                    .await;
            }
        }
    });
    let frame = closed(&mut stream, TIMEOUT).await.expect("a close frame");
    ticker.abort();
    assert_eq!(frame.code, CloseCode::Normal);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn egress_a_driver_cant_enforce_is_refused() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    for egress in [
        json!({ "policy": "allowlist", "hosts": ["example.com"] }),
        json!({ "policy": "allow" }),
    ] {
        let created = host
            .call(Method::POST, "/v1/seats", Some(json!({ "egress": egress })))
            .await;
        assert_eq!(
            created.status,
            StatusCode::BAD_REQUEST,
            "{egress}: {}",
            created.text()
        );
        assert_eq!(created.error_code(), "invalid_request");
        assert_eq!(host.manager.seat_count(), 1);

        let updated = host
            .call(
                Method::PATCH,
                &format!("/v1/seats/{id}"),
                Some(json!({ "egress": egress })),
            )
            .await;
        assert_eq!(
            updated.status,
            StatusCode::BAD_REQUEST,
            "{egress}: {}",
            updated.text()
        );
    }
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
    let host = Host::serve(Arc::new(manager), None, api::VIEWER_IDLE_TIMEOUT).await;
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

// ---- Replay, files and CDP -------------------------------------------------------

/// What a guest's encoder makes of four moving frames and the sound
/// between them: real H.264 starting at a keyframe, and real Opus.
fn recorded_frames() -> Vec<StreamFrame> {
    let epoch = Instant::now();
    let mut video = VideoEncoder::new(epoch).expect("an H.264 encoder");
    let mut audio = AudioEncoder::new(epoch).expect("an Opus encoder");
    let tone: Vec<i16> = (0..AUDIO_FRAME_SAMPLES)
        .map(|n| i16::try_from(n % 64 * 400).expect("fits") - 12_800)
        .collect();
    let mut frames = Vec::new();
    for step in 0..4_u8 {
        let mut pixmap = tiny_skia::Pixmap::new(320, 240).expect("a pixmap");
        pixmap.fill(tiny_skia::Color::from_rgba8(
            60 * step,
            90,
            200 - 40 * step,
            255,
        ));
        let at = epoch + Duration::from_millis(40 * u64::from(step));
        frames.extend(
            video
                .encode(VideoFrame {
                    pixmap: Arc::new(pixmap),
                    damage: vec![Rect::new(0, 0, 320, 240).expect("a rect")],
                    at,
                    restart: step == 0,
                    scale: 1,
                })
                .expect("encodes"),
        );
        for half in 0..2 {
            let at = at + Duration::from_millis(20 * half);
            frames.extend(audio.encode(&tone, at).expect("encodes"));
        }
    }
    assert!(
        matches!(
            frames.first(),
            Some(StreamFrame::Video { keyframe: true, .. })
        ),
        "the recording starts at a keyframe"
    );
    frames
}

/// A Seat's replay, once it has video.
async fn replay_once_recorded(host: &Host, id: &SeatId) -> Answer {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let answer = host
            .call(Method::GET, &format!("/v1/seats/{id}/replay"), None)
            .await;
        if answer.status != StatusCode::NOT_FOUND {
            return answer;
        }
        assert_eq!(answer.error_code(), "replay_empty");
        assert!(Instant::now() < deadline, "the Seat never recorded video");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A fresh directory for a host's snapshots and replays.
fn snapshots_root() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!(
        "hs-api-replays-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Checks `replay` is a fast-start MP4 download of `id`, and returns it.
fn mp4_download<'a>(replay: &'a Answer, id: &SeatId) -> Mp4<'a> {
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.text());
    let header = |name: &str| {
        replay
            .headers
            .get(name)
            .map(|value| value.to_str().expect("ascii").to_owned())
    };
    assert_eq!(header("content-type").as_deref(), Some("video/mp4"));
    assert_eq!(header("x-content-type-options").as_deref(), Some("nosniff"));
    assert_eq!(
        header("content-disposition"),
        Some(format!("attachment; filename=\"{id}.mp4\""))
    );
    assert_eq!(
        header("content-length"),
        Some(replay.body.len().to_string())
    );
    let mp4 = Mp4::parse(&replay.body);
    assert_eq!(mp4.top_level(), ["ftyp", "moov", "mdat"]);
    mp4
}

/// Checks `mp4` holds what [`recorded_frames`] made: 320x240 H.264 from a
/// keyframe, its parameter sets in `avcC` alone, and `audio_frames` of
/// Opus.
fn assert_recorded(mp4: &Mp4<'_>, file: &[u8], audio_frames: usize) {
    let video = mp4.track("vide");
    assert_eq!(video.timescale, 90_000);
    let avc = video.avc.as_ref().expect("an avc1 entry");
    assert_eq!((avc.width, avc.height), (320, 240));
    assert_eq!((avc.sps[0] & 0x1f, avc.pps[0] & 0x1f), (7, 8));
    assert_eq!(
        (avc.profile, avc.compatibility, avc.level),
        (avc.sps[1], avc.sps[2], avc.sps[3])
    );
    assert_eq!(
        video.syncs.as_ref().and_then(|syncs| syncs.first()),
        Some(&1)
    );
    assert_eq!(video.edits, None);
    for sample in video.samples(file) {
        let units = avcc_units(sample);
        assert!(
            units.iter().all(|unit| !matches!(unit[0] & 0x1f, 7..=9)),
            "parameter sets live in avcC alone"
        );
    }
    let sound = mp4.track("soun");
    assert_eq!(sound.timescale, 48_000);
    assert_eq!(sound.opus, Some((2, 312, 48_000, 0, 0)));
    assert!(sound.durations.iter().all(|&duration| duration == 960));
    assert_eq!(sound.samples(file).len(), audio_frames);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recording_downloads_as_an_mp4_until_the_seat_goes() {
    let frames = recorded_frames();
    let video_frames = frames
        .iter()
        .filter(|frame| matches!(frame, StreamFrame::Video { .. }))
        .count();
    let audio_frames = frames
        .iter()
        .filter(|frame| matches!(frame, StreamFrame::Audio { .. }))
        .count();
    let mut script = vec![GuestMessage::Stream(StreamFrame::Config {
        viewport: Viewport::default(),
        video_codec: "avc1.42c01f".to_owned(),
        audio_codec: "opus".to_owned(),
        mode: SeatMode::Agent,
    })];
    script.extend(frames.into_iter().map(GuestMessage::Stream));
    let driver = Arc::new(SilentDriver::speaking(script));
    let root = snapshots_root();
    let manager = SeatManager::new_with_snapshots_dir(
        Arc::clone(&driver) as Arc<dyn SeatDriver>,
        TokenSigner::from_key(KEY),
        &root,
    )
    .expect("a manager");
    let host = Host::serve(Arc::new(manager), None, api::VIEWER_IDLE_TIMEOUT).await;
    let id = host.create_seat(json!({ "record": true })).await;
    let spool = root.join(format!("{id}.replay"));
    assert_eq!(
        std::fs::metadata(&spool)
            .expect("spooled")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "only the host's user reads a recording"
    );

    // Every frame is in before the answer has as many samples.
    let replay = loop {
        let replay = replay_once_recorded(&host, &id).await;
        let mp4 = mp4_download(&replay, &id);
        if mp4.track("vide").durations.len() == video_frames
            && mp4.track("soun").durations.len() == audio_frames
        {
            break replay;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_recorded(&mp4_download(&replay, &id), &replay.body, audio_frames);

    // A Seat whose guest went still has its recording.
    driver.hang_up();
    let deadline = Instant::now() + TIMEOUT;
    while host
        .call(Method::GET, &format!("/v1/seats/{id}"), None)
        .await
        .json()["status"]
        != "stopped"
    {
        assert!(Instant::now() < deadline, "the Seat never stopped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Its last picture shows until the guest went, so the file stays the
    // same however much later it is fetched, with every sample it had.
    let stopped = replay_once_recorded(&host, &id).await;
    let samples = |answer: &Answer| -> Vec<Vec<u8>> {
        let mp4 = mp4_download(answer, &id);
        let video = mp4.track("vide");
        video
            .samples(&answer.body)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect()
    };
    assert_eq!(samples(&stopped), samples(&replay));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let later = replay_once_recorded(&host, &id).await;
    assert_eq!(later.body, stopped.body);

    let deleted = host
        .call(Method::DELETE, &format!("/v1/seats/{id}"), None)
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.text());
    assert!(!spool.exists(), "the recording goes with the Seat");
    let gone = host
        .call(Method::GET, &format!("/v1/seats/{id}/replay"), None)
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(gone.error_code(), "seat_not_found");
    host.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// A recorded Seat's guest typing: a picture, then one key's change a
/// second, too small and too rare to count as motion.
fn recorded_typing(keys: u8) -> Vec<StreamFrame> {
    let epoch = Instant::now();
    let mut video = VideoEncoder::new(epoch).expect("an H.264 encoder");
    video.set_recording(true);
    let mut pixmap = tiny_skia::Pixmap::new(320, 240).expect("a pixmap");
    pixmap.fill(tiny_skia::Color::WHITE);
    let mut ink = tiny_skia::Paint::default();
    ink.set_color(tiny_skia::Color::BLACK);
    let mut frames = Vec::new();
    for key in 0..=keys {
        let damage = if key == 0 {
            Rect::new(0, 0, 320, 240)
        } else {
            let x = f32::from(key) * 8.0;
            let glyph = tiny_skia::Rect::from_xywh(x, 8.0, 6.0, 10.0).expect("a rect");
            pixmap.fill_rect(glyph, &ink, tiny_skia::Transform::identity(), None);
            Rect::new(i32::from(key) * 8, 8, 6, 10)
        };
        frames.extend(
            video
                .encode(VideoFrame {
                    pixmap: Arc::new(pixmap.clone()),
                    damage: vec![damage.expect("a rect")],
                    at: epoch + Duration::from_secs(u64::from(key)),
                    restart: key == 0,
                    scale: 1,
                })
                .expect("encodes"),
        );
    }
    frames
}

#[tokio::test(flavor = "multi_thread")]
async fn small_rare_changes_on_a_recorded_seat_land_in_its_replay() {
    let keys = 3;
    let frames = recorded_typing(keys);
    assert_eq!(
        frames.len(),
        usize::from(keys) + 1,
        "one H.264 frame a change: {frames:?}"
    );
    assert!(
        frames
            .iter()
            .all(|frame| matches!(frame, StreamFrame::Video { .. }))
    );
    let mut script = vec![GuestMessage::Stream(StreamFrame::Config {
        viewport: Viewport::default(),
        video_codec: "avc1.42c01f".to_owned(),
        audio_codec: "opus".to_owned(),
        mode: SeatMode::Agent,
    })];
    script.extend(frames.into_iter().map(GuestMessage::Stream));
    let driver = Arc::new(SilentDriver::speaking(script));
    let root = snapshots_root();
    let manager = SeatManager::new_with_snapshots_dir(
        Arc::clone(&driver) as Arc<dyn SeatDriver>,
        TokenSigner::from_key(KEY),
        &root,
    )
    .expect("a manager");
    let host = Host::serve(Arc::new(manager), None, api::VIEWER_IDLE_TIMEOUT).await;
    // Nobody watches it.
    let id = host.create_seat(json!({ "record": true })).await;
    let deadline = Instant::now() + TIMEOUT;
    let (durations, movie_ms, video_ms) = loop {
        let replay = replay_once_recorded(&host, &id).await;
        let mp4 = mp4_download(&replay, &id);
        let video = mp4.track("vide");
        if video.durations.len() == usize::from(keys) + 1 {
            break (video.durations, mp4.duration_ms(), video.presented_ms);
        }
        assert!(Instant::now() < deadline, "the changes never landed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Each change shows until the next, a second later, and the last one
    // a frame's time at least.
    assert_eq!(durations[..usize::from(keys)], [90_000; 3]);
    assert!(
        movie_ms > 3_000 && movie_ms == video_ms,
        "{movie_ms} {video_ms}"
    );
    host.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_guest_is_recorded_across_a_pause() {
    let host = Host::start_on(Arc::new(ThreadDriver::with_snapshots()), None).await;
    let unrecorded = host.create_seat(json!({})).await;
    let refused = host
        .call(Method::GET, &format!("/v1/seats/{unrecorded}/replay"), None)
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.error_code(), "recording_disabled");

    // The guest's first picture for a new host is a keyframe: recording
    // needs nothing more of it.
    let id = host.create_seat(json!({ "record": true })).await;
    let running = replay_once_recorded(&host, &id).await;
    let video = mp4_download(&running, &id).track("vide");
    let avc = video.avc.as_ref().expect("an avc1 entry");
    assert_eq!((avc.width, avc.height), (1440, 900));
    assert_eq!(
        video.syncs.as_ref().and_then(|syncs| syncs.first()),
        Some(&1)
    );

    let paused = host
        .call(Method::POST, &format!("/v1/seats/{id}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());
    let while_paused = replay_once_recorded(&host, &id).await;
    let _ = mp4_download(&while_paused, &id);
    // Time paused isn't in the replay: it doesn't grow.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let later = replay_once_recorded(&host, &id).await;
    assert_eq!(later.body, while_paused.body);

    // The resumed guest starts again at a keyframe, after what came before.
    let resumed = host
        .call(Method::POST, &format!("/v1/seats/{id}/resume"), None)
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.text());
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let replay = replay_once_recorded(&host, &id).await;
        let video = mp4_download(&replay, &id).track("vide");
        if video.syncs.as_ref().is_some_and(|syncs| syncs.len() >= 2) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the resumed Seat wasn't recorded"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_go_to_the_seat_and_come_back_whoever_drives() {
    let host = Host::start_on(Arc::new(ThreadDriver::with_snapshots()), None).await;
    let id = host.create_seat(json!({})).await;
    let file = |path: &str| format!("/v1/seats/{id}/files/{path}");
    let contents: Vec<u8> = (0..=255).cycle().take(100_000).collect();

    let put = host
        .call_bytes(Method::PUT, &file("reports/2026/q1.bin"), contents.clone())
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        put.json(),
        json!({ "path": "reports/2026/q1.bin", "bytes": 100_000 })
    );
    let got = host
        .call(Method::GET, &file("reports/2026/q1.bin"), None)
        .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text());
    assert_eq!(
        got.headers.get("content-type").map(HeaderValue::as_bytes),
        Some(&b"application/octet-stream"[..])
    );
    assert_eq!(
        got.headers
            .get("x-content-type-options")
            .map(HeaderValue::as_bytes),
        Some(&b"nosniff"[..])
    );
    assert_eq!(got.body, contents);

    // Writing again replaces it whole.
    let put = host
        .call_bytes(Method::PUT, &file("reports/2026/q1.bin"), b"short".to_vec())
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    let got = host
        .call(Method::GET, &file("reports/2026/q1.bin"), None)
        .await;
    assert_eq!(got.body, &b"short"[..]);

    let missing = host.call(Method::GET, &file("reports/nope"), None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.error_code(), "file_not_found");
    for path in [
        "a/%2e%2e/%2e%2e/etc/passwd",
        "%2E%2E/x",
        "..%2fx",
        "a%00b",
        "a%5c..%5cb",
        "a//b",
        "%2fetc/passwd",
        ".bashrc",
        "%2Essh/id_ed25519",
        "Documents/.env",
    ] {
        let refused = host.call(Method::GET, &file(path), None).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(refused.error_code(), "invalid_path", "{path}");
        let refused = host
            .call_bytes(Method::PUT, &file(path), b"x".to_vec())
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
    }
    let directory = host.call(Method::GET, &file("reports"), None).await;
    assert_eq!(directory.status, StatusCode::BAD_REQUEST);
    let too_large = host
        .call_bytes(Method::PUT, &file("big.bin"), vec![0; MAX_FILE_BYTES + 1])
        .await;
    assert_eq!(too_large.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_large.error_code(), "payload_too_large");
    let largest = host
        .call_bytes(Method::PUT, &file("big.bin"), vec![7; MAX_FILE_BYTES])
        .await;
    assert_eq!(largest.status, StatusCode::OK, "{}", largest.text());
    let got = host.call(Method::GET, &file("big.bin"), None).await;
    assert_eq!(got.body.len(), MAX_FILE_BYTES);

    // Files aren't the agent's actions: a person driving doesn't stop them.
    let human = host
        .call(
            Method::POST,
            &format!("/v1/seats/{id}/mode"),
            Some(json!({ "mode": "human", "actorId": "user_1" })),
        )
        .await;
    assert_eq!(human.status, StatusCode::OK, "{}", human.text());
    let put = host
        .call_bytes(Method::PUT, &file("while-human.txt"), b"hi".to_vec())
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    let got = host.call(Method::GET, &file("while-human.txt"), None).await;
    assert_eq!(got.body, &b"hi"[..]);

    let paused = host
        .call(Method::POST, &format!("/v1/seats/{id}/pause"), None)
        .await;
    assert_eq!(paused.status, StatusCode::OK, "{}", paused.text());
    let refused = host.call(Method::GET, &file("while-human.txt"), None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.error_code(), "seat_paused");
    let unknown = host
        .call(Method::GET, "/v1/seats/seat_unknown/files/a", None)
        .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_staged_for_a_drop_never_lands_in_the_home() {
    let host = Host::start_on(Arc::new(ThreadDriver::with_snapshots()), None).await;
    let id = host.create_seat(json!({})).await;
    let file = format!("/v1/seats/{id}/files/abab/q1.pdf");
    let staged = host
        .send(
            Method::PUT,
            &file,
            &[("x-hotseat-drop", "1"), ("if-none-match", "*")],
            Bytes::from_static(b"%PDF"),
        )
        .await;
    assert_eq!(staged.status, StatusCode::OK, "{}", staged.text());
    assert_eq!(staged.json(), json!({ "path": "abab/q1.pdf", "bytes": 4 }));
    // Staged, it is nowhere in the home until it is dropped.
    let home = host.call(Method::GET, &file, None).await;
    assert_eq!(home.status, StatusCode::NOT_FOUND, "{}", home.text());
    let again = host
        .send(
            Method::PUT,
            &file,
            &[("x-hotseat-drop", "1"), ("if-none-match", "*")],
            Bytes::from_static(b"%PDF"),
        )
        .await;
    assert_eq!(again.status, StatusCode::PRECONDITION_FAILED);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_put_that_must_not_replace_keeps_the_file_there() {
    let host = Host::start_on(Arc::new(ThreadDriver::with_snapshots()), None).await;
    let id = host.create_seat(json!({})).await;
    let file = |path: &str| format!("/v1/seats/{id}/files/{path}");
    let put = host
        .call_bytes(Method::PUT, &file("reports/2026/q1.bin"), b"short".to_vec())
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());

    let keep = host
        .send(
            Method::PUT,
            &file("reports/2026/q1.bin"),
            &[("if-none-match", "*")],
            Bytes::from_static(b"dropped"),
        )
        .await;
    assert_eq!(
        keep.status,
        StatusCode::PRECONDITION_FAILED,
        "{}",
        keep.text()
    );
    assert_eq!(keep.error_code(), "precondition_failed");
    let got = host
        .call(Method::GET, &file("reports/2026/q1.bin"), None)
        .await;
    assert_eq!(got.body, &b"short"[..]);
    let new = host
        .send(
            Method::PUT,
            &file("reports/2026/q1%20(2).bin"),
            &[("if-none-match", "*")],
            Bytes::from_static(b"dropped"),
        )
        .await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.text());

    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_driving_viewer_token_for_the_seat_moves_files() {
    let host = Host::start(Some("k")).await;
    let id = host.create_seat(json!({})).await;
    let other = host.create_seat(json!({})).await;
    let file = format!("/v1/seats/{id}/files/drops/q1 report.pdf");
    let bearing = |token: &str| format!("Bearer {token}");
    let put = |auth: String| {
        let file = file.clone();
        let host = &host;
        async move {
            host.send(
                Method::PUT,
                &file.replace(' ', "%20"),
                &[("authorization", &auth)],
                Bytes::from_static(b"%PDF"),
            )
            .await
        }
    };
    let get = |auth: String, query: &'static str| {
        let file = file.clone();
        let host = &host;
        async move {
            host.request(
                Method::GET,
                &format!("{}{query}", file.replace(' ', "%20")),
                &[("authorization", &auth)],
                None,
            )
            .await
        }
    };

    let human = host.viewer_token(&id, "human").await;
    let written = put(bearing(&human)).await;
    assert_eq!(written.status, StatusCode::OK, "{}", written.text());
    let read = get(bearing(&human), "").await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.text());
    assert_eq!(read.body, &b"%PDF"[..]);
    assert_eq!(read.headers.get("content-disposition"), None);
    let saved = get(bearing(&human), "?download=1").await;
    assert_eq!(saved.body, &b"%PDF"[..]);
    assert_eq!(
        saved
            .headers
            .get("content-disposition")
            .map(HeaderValue::as_bytes),
        Some(&b"attachment; filename=\"q1 report.pdf\""[..])
    );
    assert_eq!(
        saved
            .headers
            .get("x-content-type-options")
            .map(HeaderValue::as_bytes),
        Some(&b"nosniff"[..])
    );

    // Watching moves no files.
    let observe = host.viewer_token(&id, "observe").await;
    assert_eq!(put(bearing(&observe)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        get(bearing(&observe), "").await.status,
        StatusCode::FORBIDDEN
    );

    // Another Seat's driver, a forged, an expired or no token gets nothing.
    let for_other = host.viewer_token(&other, "human").await;
    let expired = TokenSigner::from_key(KEY)
        .sign(&id, ViewerScope::Human, 1, 1_000)
        .expect("signs")
        .token;
    for auth in [
        bearing(&for_other),
        bearing("bogus.token"),
        bearing(&expired),
        String::new(),
    ] {
        assert_eq!(put(auth.clone()).await.status, StatusCode::UNAUTHORIZED);
        assert_eq!(get(auth, "").await.status, StatusCode::UNAUTHORIZED);
    }
    // A driver's token opens no other route.
    let seat = host
        .request(
            Method::GET,
            &format!("/v1/seats/{id}"),
            &[("authorization", &bearing(&human))],
            None,
        )
        .await;
    assert_eq!(seat.status, StatusCode::UNAUTHORIZED);

    // The API key still moves files.
    let read = host
        .call(
            Method::GET,
            &format!("/v1/seats/{id}/files/drops/q1%20report.pdf"),
            None,
        )
        .await;
    assert_eq!(read.body, &b"%PDF"[..]);
    host.stop().await;
}

/// The value of the header `name` in `answer`, if it has one.
fn header(answer: &Answer, name: &str) -> Option<String> {
    answer
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_file_routes_answer_a_page_from_elsewhere_before_it_calls() {
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let file = format!("/v1/seats/{id}/files/embed.txt");
    let embed = ("origin", "https://embed.example");
    let preflight = host
        .request(
            Method::OPTIONS,
            &file,
            &[
                embed,
                ("access-control-request-method", "PUT"),
                (
                    "access-control-request-headers",
                    "authorization, if-none-match",
                ),
            ],
            None,
        )
        .await;
    assert_eq!(preflight.status, StatusCode::NO_CONTENT);
    assert_eq!(
        [
            "access-control-allow-origin",
            "access-control-allow-methods",
            "access-control-allow-headers",
            "access-control-max-age",
            "access-control-allow-credentials",
        ]
        .map(|name| header(&preflight, name)),
        [
            Some("*".to_owned()),
            Some("GET, PUT, OPTIONS".to_owned()),
            Some("Authorization, Content-Type, If-None-Match, X-Hotseat-Drop".to_owned()),
            Some("600".to_owned()),
            None,
        ]
    );

    // No other route answers CORS.
    let seats = host
        .request(
            Method::OPTIONS,
            "/v1/seats",
            &[embed, ("access-control-request-method", "POST")],
            None,
        )
        .await;
    assert_eq!(seats.status, StatusCode::FORBIDDEN);
    assert_eq!(header(&seats, "access-control-allow-origin"), None);
    let listed = host.request(Method::GET, "/v1/seats", &[embed], None).await;
    assert_eq!(listed.status, StatusCode::FORBIDDEN);
    assert_eq!(header(&listed, "access-control-allow-origin"), None);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_from_elsewhere_moves_files_with_a_driving_token_and_nothing_else() {
    // Without an API key, the origin and the token are all that guard it.
    let host = Host::start(None).await;
    let id = host.create_seat(json!({})).await;
    let file = format!("/v1/seats/{id}/files/embed.txt");
    let embed = ("origin", "https://embed.example");

    let human = format!("Bearer {}", host.viewer_token(&id, "human").await);
    let put = host
        .send(
            Method::PUT,
            &file,
            &[embed, ("authorization", &human), ("if-none-match", "*")],
            Bytes::from_static(b"hello"),
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        header(&put, "access-control-allow-origin").as_deref(),
        Some("*")
    );
    // A taken name is told apart from a failure the page can't read.
    let taken = host
        .send(
            Method::PUT,
            &file,
            &[embed, ("authorization", &human), ("if-none-match", "*")],
            Bytes::from_static(b"again"),
        )
        .await;
    assert_eq!(taken.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        header(&taken, "access-control-allow-origin").as_deref(),
        Some("*")
    );
    let got = host
        .request(
            Method::GET,
            &format!("{file}?download=1"),
            &[embed, ("authorization", &human)],
            None,
        )
        .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text());
    assert_eq!(got.body, &b"hello"[..]);
    assert_eq!(
        [
            "access-control-allow-origin",
            "access-control-expose-headers",
            "access-control-allow-credentials",
        ]
        .map(|name| header(&got, name)),
        [
            Some("*".to_owned()),
            Some("Content-Disposition".to_owned()),
            None
        ]
    );

    // A host without a key is no open door from elsewhere: a made-up
    // bearer, or none, moves nothing.
    for (auth, status) in [
        (
            &[embed, ("authorization", "Bearer made-up")][..],
            StatusCode::UNAUTHORIZED,
        ),
        (&[embed], StatusCode::FORBIDDEN),
    ] {
        let refused = host.request(Method::PUT, &file, auth, None).await;
        assert_eq!(refused.status, status, "{}", refused.text());
    }
    let got = host
        .request(
            Method::GET,
            &file,
            &[embed, ("authorization", &human)],
            None,
        )
        .await;
    assert_eq!(got.body, &b"hello"[..]);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cdp_action_reaches_the_browser_while_the_agent_drives() {
    let fake = FakeCdp::start(|port| json!([page(port, "A"), page(port, "B")])).await;
    let host = Host::start_on(Arc::new(ThreadDriver::with_cdp(fake.port)), Some("key")).await;
    let id = host.create_seat(json!({})).await;
    let actions = format!("/v1/seats/{id}/actions");

    let echoed = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "cdp", "method": "Fake.echo", "params": { "n": 1 }, "target": "B" })),
        )
        .await;
    assert_eq!(echoed.status, StatusCode::OK, "{}", echoed.text());
    assert_eq!(
        echoed.json(),
        json!({ "result": { "target": "B", "method": "Fake.echo", "params": { "n": 1 } } })
    );
    let first_page = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "cdp", "method": "Fake.echo" })),
        )
        .await;
    assert_eq!(
        first_page.json(),
        json!({ "result": { "target": "A", "method": "Fake.echo" } })
    );
    let failed = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "cdp", "method": "Fake.fail" })),
        )
        .await;
    assert_eq!(failed.status, StatusCode::BAD_REQUEST);
    assert_eq!(failed.error_code(), "cdp_error");
    let missing = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "cdp", "method": "Fake.echo", "target": "Z" })),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.error_code(), "target_not_found");
    assert_eq!(
        fake.sockets(),
        3,
        "one connection per command that found its target"
    );

    // A person driving refuses the agent's commands.
    let human = host
        .call(
            Method::POST,
            &format!("/v1/seats/{id}/mode"),
            Some(json!({ "mode": "human", "actorId": "user_1" })),
        )
        .await;
    assert_eq!(human.status, StatusCode::OK, "{}", human.text());
    let refused = host
        .call(
            Method::POST,
            &actions,
            Some(json!({ "type": "cdp", "method": "Fake.echo" })),
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.error_code(), "seat_in_human_mode");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_from_elsewhere_never_opens_a_cdp_session_with_a_made_up_token() {
    let fake = FakeCdp::start(|port| json!([page(port, "A")])).await;
    // Without an API key, the origin is all that keeps pages out.
    let host = Host::start_on(Arc::new(ThreadDriver::with_cdp(fake.port)), None).await;
    let id = host.create_seat(json!({})).await;
    let evil = [("origin", "https://evil.example")];
    assert_eq!(
        host.websocket(
            &format!("/v1/seats/{id}/cdp"),
            Some("hotseat.token.made-up"),
            &evil
        )
        .await
        .err(),
        Some(StatusCode::FORBIDDEN)
    );
    assert_eq!(fake.sockets(), 0);
    // Where a token is checked, a made-up one is refused as such.
    assert_eq!(
        host.websocket(
            &format!("/v1/seats/{id}/events"),
            Some("hotseat.v1, hotseat.token.made-up"),
            &evil
        )
        .await
        .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_too_large_for_the_host_closes_its_session_and_frees_its_slot() {
    let fake = FakeCdp::start(|port| json!([page(port, "A")])).await;
    let host = Host::start_on(Arc::new(ThreadDriver::with_cdp(fake.port)), Some("key")).await;
    let id = host.create_seat(json!({})).await;
    let cdp = format!("/v1/seats/{id}/cdp");
    let key = [("authorization", "Bearer key")];
    let (mut flooded, _) = host.websocket(&cdp, None, &key).await.expect("upgrades");
    let flood = json!({ "id": 1, "method": "Fake.flood" });
    flooded
        .send(Message::text(flood.to_string()))
        .await
        .expect("sends");
    let frame = closed(&mut flooded, TIMEOUT).await.expect("a close frame");
    assert_eq!(frame.code, CloseCode::Away);
    assert!(frame.reason.contains("larger"), "{}", frame.reason);
    // Every slot opens again: the closed session holds none.
    let mut sessions = Vec::new();
    for _ in 0..hotseat_proto::MAX_CDP_SESSIONS {
        let (session, _) = host.websocket(&cdp, None, &key).await.expect("upgrades");
        sessions.push(session);
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_that_falls_behind_closes_its_session_within_the_byte_budget() {
    let fake = FakeCdp::start(|port| json!([page(port, "A")])).await;
    let host = Host::start_on(Arc::new(ThreadDriver::with_cdp(fake.port)), Some("key")).await;
    let id = host.create_seat(json!({})).await;
    let cdp = format!("/v1/seats/{id}/cdp");
    let key = [("authorization", "Bearer key")];
    let (stalled, _) = host.websocket(&cdp, None, &key).await.expect("upgrades");
    let (mut to_browser, mut from_browser) = stalled.split();
    // The browser stops reading, then 2 MiB commands follow: far fewer than
    // the session's count of messages, but far more bytes than the guest
    // holds for all of a Seat's sessions.
    let stall = json!({ "id": 1, "method": "Fake.stall" }).to_string();
    let pad = "x".repeat(2 * 1024 * 1024);
    let big = json!({ "id": 2, "method": "Fake.echo", "params": { "pad": pad } }).to_string();
    let sending = tokio::spawn(async move {
        to_browser.send(Message::text(stall)).await.expect("sends");
        for _ in 0..64 {
            if to_browser.send(Message::text(big.clone())).await.is_err() {
                break;
            }
        }
        to_browser
    });
    let frame = tokio::time::timeout(TIMEOUT, async {
        loop {
            match from_browser.next().await {
                Some(Ok(Message::Close(frame))) => return frame,
                Some(Ok(_)) => {}
                other => panic!("the session ended without a close frame: {other:?}"),
            }
        }
    })
    .await
    .expect("closed in time")
    .expect("a close frame");
    assert_eq!(frame.code, CloseCode::Away);
    assert!(frame.reason.contains("fell behind"), "{}", frame.reason);
    drop(sending.await.expect("the sender"));

    // What the closed session held is given back: another one carries
    // messages as large.
    let (mut session, _) = host
        .websocket(&format!("{cdp}?target=A"), None, &key)
        .await
        .expect("upgrades");
    let pad = "y".repeat(3 * 1024 * 1024);
    let command = json!({ "id": 3, "method": "Fake.echo", "params": { "pad": pad } });
    session
        .send(Message::text(command.to_string()))
        .await
        .expect("sends");
    assert_eq!(
        next_event(&mut session).await,
        json!({ "method": "Fake.event", "params": { "target": "A" } })
    );
    let reply = next_event(&mut session).await;
    assert_eq!(reply["id"], 3);
    assert_eq!(
        reply["result"]["params"]["pad"].as_str(),
        Some(pad.as_str())
    );
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cdp_session_carries_a_clients_messages_to_its_target_and_back() {
    let fake = FakeCdp::start(|port| json!([page(port, "A"), page(port, "B")])).await;
    let host = Host::start_on(Arc::new(ThreadDriver::with_cdp(fake.port)), Some("key")).await;
    let id = host.create_seat(json!({})).await;
    let cdp = format!("/v1/seats/{id}/cdp");
    assert_eq!(
        host.websocket(&cdp, None, &[]).await.err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    let key = [("authorization", "Bearer key")];
    assert_eq!(
        host.websocket(&format!("{cdp}?target=Z"), None, &key)
            .await
            .err(),
        Some(StatusCode::NOT_FOUND)
    );
    // Without a target the client gets the browser itself, where it finds
    // and attaches to pages with the browser-wide `Target` commands, even
    // with pages open.
    let (mut browser, _) = host.websocket(&cdp, None, &key).await.expect("upgrades");
    let command = json!({ "id": 1, "method": "Target.getTargets" });
    browser
        .send(Message::text(command.to_string()))
        .await
        .expect("sends");
    assert_eq!(
        next_event(&mut browser).await,
        json!({ "method": "Fake.event", "params": { "target": "fake" } })
    );
    assert_eq!(
        next_event(&mut browser).await,
        json!({ "id": 1, "result": { "target": "fake", "method": "Target.getTargets" } })
    );
    let (mut session, _) = host
        .websocket(&format!("{cdp}?target=B"), None, &key)
        .await
        .expect("upgrades");
    for id in [5, 6] {
        let command = json!({ "id": id, "method": "Fake.echo" });
        session
            .send(Message::text(command.to_string()))
            .await
            .expect("sends");
        assert_eq!(
            next_event(&mut session).await,
            json!({ "method": "Fake.event", "params": { "target": "B" } })
        );
        assert_eq!(
            next_event(&mut session).await,
            json!({ "id": id, "result": { "target": "B", "method": "Fake.echo" } })
        );
    }
    let close = json!({ "id": 7, "method": "Fake.close" });
    session
        .send(Message::text(close.to_string()))
        .await
        .expect("sends");
    let frame = closed(&mut session, TIMEOUT).await.expect("a close frame");
    assert_eq!(frame.code, CloseCode::Away);
    host.stop().await;
}
