//! The Seat API over HTTP and WebSocket, as `@hotseat/sdk` and
//! `@hotseat/viewer` speak it.
//!
//! Every error answers `{ "error": { "code", "message" } }`.
//!
//! Who may call what:
//!
//! - With an API key configured, every `/v1` route but `GET /v1/health`
//!   and the stream needs `Authorization: Bearer <key>`, compared in
//!   constant time. Keys never travel in URLs.
//! - The stream, `WS /v1/seats/:id/stream`, needs a viewer token for that
//!   Seat as the `hotseat.token.<token>` subprotocol, checked before the
//!   upgrade. The events take the API key or a viewer token.
//! - `WS /v1/seats/:id/cdp` proxies the Chrome `DevTools` Protocol of the
//!   Seat's browser for the API key, as a standard CDP endpoint that
//!   Playwright or Puppeteer connect to with `Authorization: Bearer <key>`.
//!   Like the events, it isn't arbitrated: it is the agent's own tool, and
//!   it stays open while a person drives. The one-shot
//!   `POST /v1/seats/:id/actions` `{ "type": "cdp" }` is an agent action,
//!   refused by the arbiter unless the agent drives.
//! - `PUT` and `GET /v1/seats/:id/files/*path` take the API key, or a
//!   `human` viewer token for that Seat as `Authorization: Bearer <token>`,
//!   so the person driving can drop files in and save files out. An
//!   `observe` token is refused with `403`: watching moves no files.
//! - A browser page from another origin gets nothing without one of those:
//!   its requests are refused by their `Origin`. The file routes alone
//!   answer CORS, without credentials (`Access-Control-Allow-Origin: *`),
//!   so a page that embeds the viewer can move files with its token: from
//!   another origin they take only a real credential, never the open door
//!   of a host without an API key. Without an API key the host answers
//!   only requests addressed to an IP address or `localhost`, so a page
//!   can't reach it through a DNS name it rebinds to the host.
//! - `PUT` with `If-None-Match: *` writes only a file that isn't there yet,
//!   and answers `412` for one that is.
//! - A file path is relative to the Seat user's home (`Documents/a.pdf`);
//!   no segment may start with `.`, so hidden files are never reached.
//! - `PUT` with `x-hotseat-drop: 1` stages the file for a drop on the
//!   screen (`StreamFrame::FileDrop`), in a hidden folder of the guest's
//!   own rather than the home, so it lands only where it is dropped.

use std::fmt::Write as _;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::BytesRejection;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Version, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, options, post};
use axum::serve::ListenerExt;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{Sink, SinkExt, StreamExt};
use hotseat_proto::{
    ActionData, ActionOutcome, CdpTarget, ControlAction, FrameTag, HostMessage,
    MAX_CDP_MESSAGE_BYTES, MAX_FILE_BYTES, MAX_PAYLOAD_LEN, SeatId, SeatMode, SeatSpec,
    StreamFrame, UpdateSeatSpec,
};
use hyper::upgrade::{OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};

use crate::guest_conn::{CdpEvent, CdpSession, FRAME_BUFFER, GuestConn, Watching};
use crate::manager::SeatManager;
use crate::tokens::{DEFAULT_TTL_SECONDS, ViewerClaims, ViewerScope};
use crate::{HostError, viewer_page};

/// The WebSocket subprotocol of a Seat's stream and events.
pub const STREAM_PROTOCOL: &str = "hotseat.v1";
/// The subprotocol prefix a viewer token travels behind.
pub const TOKEN_PROTOCOL_PREFIX: &str = "hotseat.token.";
/// The largest request body: 2 MiB.
const MAX_BODY_LEN: usize = 2 * 1024 * 1024;
/// The largest message a driving viewer may send: one stream frame.
const MAX_VIEWER_MESSAGE_LEN: usize = MAX_PAYLOAD_LEN + 5;
/// The largest message an `observe` viewer or an events listener may send:
/// the host reads nothing from them but control frames.
const MAX_LISTENER_MESSAGE_LEN: usize = 4 * 1024;
/// How long a viewer has to take one message before it is dropped, so a
/// stalled one can't hold its session open.
const VIEWER_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a viewer has to take the closing handshake.
const VIEWER_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// How often a viewer may ask for the whole screen again, so one whose
/// decoder keeps failing, or that asks on purpose, can't keep the guest
/// encoding keyframes.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
/// How long a viewer stays with nobody at it: no frame from the viewer, and
/// no agent at work on the screen.
pub const VIEWER_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// What an idle viewer is told as it is disconnected.
const VIEWER_IDLE_REASON: &str = "disconnected after 10 minutes of inactivity";
/// Bytes in a WebSocket key, once base64-decoded (RFC 6455, 4.1).
const WEBSOCKET_KEY_LEN: usize = 16;
/// What a screenshot may be served as; anything else the guest names is
/// served as bytes.
const SCREENSHOT_TYPES: [&str; 3] = ["image/webp", "image/png", "image/jpeg"];
/// How long a browser may keep the file routes' CORS preflight, in seconds.
const FILES_PREFLIGHT_MAX_AGE: u32 = 600;

/// How the API runs.
#[derive(Clone)]
pub struct ApiConfig {
    /// The key every `/v1` call but health and the stream must bear. An
    /// empty key matches nothing: every keyed route answers `401`.
    pub api_key: Option<String>,
    /// The address the host listens on, for stream URLs when a request
    /// doesn't name its host.
    pub listen: SocketAddr,
    /// How long a stream viewer stays idle before it is disconnected:
    /// [`VIEWER_IDLE_TIMEOUT`], but shorter in tests.
    pub viewer_idle_timeout: Duration,
}

impl std::fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("listen", &self.listen)
            .field("viewer_idle_timeout", &self.viewer_idle_timeout)
            .finish()
    }
}

#[derive(Clone)]
struct AppState {
    manager: Arc<SeatManager>,
    api_key: Option<Arc<str>>,
    listen: SocketAddr,
    viewer_idle_timeout: Duration,
}

/// The API's routes over `manager`.
pub fn router(manager: Arc<SeatManager>, config: ApiConfig) -> Router {
    let state = AppState {
        manager,
        api_key: config.api_key.map(Arc::from),
        listen: config.listen,
        viewer_idle_timeout: config.viewer_idle_timeout,
    };
    let keyed = Router::new()
        .route("/v1/seats", get(list_seats).post(create_seat))
        .route(
            "/v1/seats/{id}",
            get(get_seat).patch(update_seat).delete(destroy_seat),
        )
        .route("/v1/seats/{id}/mode", post(set_mode))
        .route("/v1/seats/{id}/actions", post(act))
        .route("/v1/seats/{id}/viewer-tokens", post(create_viewer_token))
        .route("/v1/seats/{id}/pause", post(pause_seat))
        .route("/v1/seats/{id}/resume", post(resume_seat))
        .route("/v1/seats/{id}/replay", get(replay))
        .route("/v1/seats/{id}/cdp", get(cdp))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ));
    let files = Router::new()
        .route(
            "/v1/seats/{id}/files/{*path}",
            get(get_file)
                .put(put_file)
                .layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_file_access,
        ))
        .route_layer(middleware::map_response(allow_any_origin))
        // The preflight carries no credentials, so it passes no check.
        .route("/v1/seats/{id}/files/{*path}", options(files_preflight));
    Router::new()
        .merge(keyed)
        .merge(files)
        .route("/v1/health", get(health))
        .route("/v1/seats/{id}/stream", get(stream))
        .route("/v1/seats/{id}/events", get(events))
        .route(
            "/viewer/audio-worklet.js",
            get(|| async { viewer_page::audio_worklet() }),
        )
        .route("/viewer/{id}", get(viewer))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such route") })
        .method_not_allowed_fallback(|| async {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "the route doesn't take this method",
            )
        })
        .layer(DefaultBodyLimit::max(MAX_BODY_LEN))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_browsers,
        ))
        .with_state(state)
}

/// Serves `router` on `listener` until `shutdown` completes, with Nagle's
/// algorithm off on every connection, so a stream's frames and a viewer's
/// clicks go out as soon as they are written.
///
/// # Errors
///
/// When the listener fails.
pub async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = listener.tap_io(|stream| {
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!(%error, "couldn't turn Nagle's algorithm off");
        }
    });
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

// ---- Errors -----------------------------------------------------------------

/// An error answer: `{ "error": { "code", "message" } }`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn unauthorized(message: &str) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({ "error": { "code": self.code, "message": self.message } }));
        let mut response = (self.status, body).into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

impl From<HostError> for ApiError {
    fn from(error: HostError) -> Self {
        let message = error.to_string();
        let (status, code) = match error {
            HostError::SeatNotFound(_) => (StatusCode::NOT_FOUND, "seat_not_found"),
            HostError::InvalidSpec(_) | HostError::InvalidRequest(_) => {
                (StatusCode::BAD_REQUEST, "invalid_request")
            }
            HostError::SeatPaused(_) => (StatusCode::CONFLICT, "seat_paused"),
            HostError::ProfileInUse(_) => (StatusCode::CONFLICT, "profile_in_use"),
            HostError::SnapshotsUnsupported(_) => {
                (StatusCode::NOT_IMPLEMENTED, "snapshots_unsupported")
            }
            HostError::GuestDisconnected | HostError::GuestProtocol(_) => {
                (StatusCode::BAD_GATEWAY, "guest_unavailable")
            }
            HostError::GuestTimeout | HostError::Driver(_) => {
                (StatusCode::SERVICE_UNAVAILABLE, "seat_unavailable")
            }
            HostError::ShuttingDown => (StatusCode::SERVICE_UNAVAILABLE, "shutting_down"),
            HostError::RecordingDisabled(_) => (StatusCode::NOT_FOUND, "recording_disabled"),
            HostError::ReplayEmpty(_) => (StatusCode::NOT_FOUND, "replay_empty"),
            HostError::File { ref code, .. } => match code.as_str() {
                "invalid_path" => (StatusCode::BAD_REQUEST, "invalid_path"),
                "file_not_found" => (StatusCode::NOT_FOUND, "file_not_found"),
                "payload_too_large" => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
                "permission_denied" => (StatusCode::FORBIDDEN, "permission_denied"),
                "file_exists" => (StatusCode::PRECONDITION_FAILED, "precondition_failed"),
                _ => (StatusCode::BAD_GATEWAY, "file_failed"),
            },
            HostError::Cdp { ref code, .. } => match code.as_str() {
                "target_not_found" => (StatusCode::NOT_FOUND, "target_not_found"),
                "too_many_sessions" => (StatusCode::TOO_MANY_REQUESTS, "too_many_cdp_sessions"),
                _ => (StatusCode::BAD_GATEWAY, "cdp_unavailable"),
            },
            HostError::UnknownDriver(_)
            | HostError::UnsupportedPlatform(_)
            | HostError::Random(_)
            | HostError::Replay(_)
            | HostError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, message)
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---- Extractors -------------------------------------------------------------

/// `axum::Json`, answering a body it can't read with the error envelope.
struct Json<T>(T);

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> ApiResult<Self> {
        match axum::Json::<T>::from_request(request, state).await {
            Ok(axum::Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(json_rejection(&rejection)),
        }
    }
}

fn json_rejection(rejection: &JsonRejection) -> ApiError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            rejection.body_text(),
        );
    }
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        rejection.body_text(),
    )
}

fn invalid_seat_id() -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_seat_id",
        "a seat id is 1 to 64 characters of a-z, 0-9, '-' or '_'",
    )
}

/// The route's parameters, percent-decoded.
async fn path_params<S: Send + Sync>(
    parts: &mut Parts,
    state: &S,
) -> Option<Vec<(String, String)>> {
    Path::<Vec<(String, String)>>::from_request_parts(parts, state)
        .await
        .ok()
        .map(|Path(params)| params)
}

fn seat_id(params: &[(String, String)]) -> ApiResult<SeatId> {
    params
        .iter()
        .find(|(name, _)| name == "id")
        .and_then(|(_, id)| id.parse().ok())
        .ok_or_else(invalid_seat_id)
}

/// The `:id` of a Seat route.
struct SeatPath(SeatId);

impl<S: Send + Sync> FromRequestParts<S> for SeatPath {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> ApiResult<Self> {
        let params = path_params(parts, state)
            .await
            .ok_or_else(invalid_seat_id)?;
        seat_id(&params).map(Self)
    }
}

/// The `:id` and `*path` of a file route. The path is percent-decoded, so
/// `%2e%2e` is `..` and is refused like it.
struct SeatFile {
    id: SeatId,
    path: String,
}

impl<S: Send + Sync> FromRequestParts<S> for SeatFile {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> ApiResult<Self> {
        let invalid_path = || {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "the file path isn't valid UTF-8",
            )
        };
        let params = path_params(parts, state).await.ok_or_else(invalid_path)?;
        let id = seat_id(&params)?;
        let path = params
            .into_iter()
            .find(|(name, _)| name == "path")
            .map(|(_, path)| path)
            .ok_or_else(invalid_path)?;
        Ok(Self { id, path })
    }
}

// ---- Who may call -----------------------------------------------------------

/// Whether `headers` bear the API `key`. Always true without one, and
/// never for an empty one, which would otherwise match an empty bearer.
fn has_api_key(key: Option<&str>, headers: &HeaderMap) -> bool {
    let Some(key) = key else {
        return true;
    };
    if key.is_empty() {
        return false;
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|given| bool::from(given.as_bytes().ct_eq(key.as_bytes())))
}

async fn require_api_key(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if has_api_key(state.api_key.as_deref(), request.headers()) {
        next.run(request).await
    } else {
        ApiError::unauthorized("this route needs `Authorization: Bearer <api key>`").into_response()
    }
}

/// Lets a file route through for the API key, or for a `human` viewer
/// token for the route's Seat as `Authorization: Bearer <token>`: any other
/// token answers `401`, and an `observe` one `403`.
///
/// From another origin, a host without an API key lets nothing through on
/// that alone: only a viewer token counts there.
async fn require_file_access(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let open_to_all = state.api_key.is_none() && cross_origin(request.headers());
    if !open_to_all && has_api_key(state.api_key.as_deref(), request.headers()) {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    match driving_viewer(&state, &mut parts).await {
        Ok(()) => next.run(Request::from_parts(parts, body)).await,
        Err(error) => error.into_response(),
    }
}

/// Whether the request bears a `human` viewer token for its route's Seat.
async fn driving_viewer(state: &AppState, parts: &mut Parts) -> ApiResult<()> {
    let refused = || {
        ApiError::unauthorized(
            "this route needs `Authorization: Bearer <api key or human viewer token>`",
        )
    };
    let token = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_owned)
        .ok_or_else(refused)?;
    // No token is for a Seat id that doesn't parse.
    let SeatPath(id) = SeatPath::from_request_parts(parts, state)
        .await
        .map_err(|_| refused())?;
    let claims = state
        .manager
        .verify_viewer_token(&id, &token)
        .map_err(|error| ApiError::unauthorized(&error.to_string()))?;
    match claims.mode {
        ViewerScope::Human => Ok(()),
        ViewerScope::Observe => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "an observe viewer token moves no files",
        )),
    }
}

/// The request's `Host`, if it is a plain `host[:port]`: an authority with
/// no user info and, if it names a port, a valid one. Only the characters
/// of a host and port pass, as it goes into the viewer page's policy and
/// stream URLs as is.
fn request_host(headers: &HeaderMap) -> Option<&str> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let plain = host.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')
    });
    let authority = host.parse::<Authority>().ok()?;
    let has_port = authority.as_str().len() != authority.host().len();
    let valid =
        plain && !authority.host().is_empty() && (!has_port || authority.port_u16().is_some());
    valid.then_some(host)
}

/// Whether `origin` is the page at `host`, over HTTP or HTTPS.
fn same_origin(origin: &HeaderValue, host: Option<&str>) -> bool {
    let origin = origin.to_str().unwrap_or_default();
    let authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    matches!((authority, host), (Some(authority), Some(host)) if authority.eq_ignore_ascii_case(host))
}

/// Whether `host` is an IP address or `localhost`, with or without a port:
/// names no other site can point at the host.
fn is_local_or_ip(host: &str) -> bool {
    if host.parse::<SocketAddr>().is_ok() {
        return true;
    }
    let name = host.rsplit_once(':').map_or(host, |(name, port)| {
        if port.bytes().all(|byte| byte.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok()
}

/// Whether a request comes from a page at another origin. Every `Origin`
/// counts: a request that bears two is cross-origin if either is.
fn cross_origin(headers: &HeaderMap) -> bool {
    let host = request_host(headers);
    headers
        .get_all(header::ORIGIN)
        .iter()
        .any(|origin| !same_origin(origin, host))
}

/// What follows a Seat's id in `path`, such as `stream` or `files/a.txt`.
fn seat_route(path: &str) -> Option<&str> {
    path.strip_prefix("/v1/seats/")
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(id, route)| (!id.is_empty()).then_some(route))
}

/// Whether `path` is a route that checks a viewer token: a Seat's stream
/// or events.
fn takes_viewer_token(path: &str) -> bool {
    matches!(seat_route(path), Some("stream" | "events"))
}

/// Whether `path` is one of a Seat's files.
fn is_file_route(path: &str) -> bool {
    seat_route(path).is_some_and(|route| route.starts_with("files/"))
}

/// The file routes' CORS: any origin may call them, never with cookies,
/// since each call bears its own credential.
async fn allow_any_origin(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Disposition"),
    );
    response
}

/// The header that stages a `PUT` for a drop on the screen.
const DROP_HEADER: &str = "x-hotseat-drop";

/// `OPTIONS /v1/seats/:id/files/*path`: the CORS preflight of a file call
/// from another origin.
async fn files_preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, PUT, OPTIONS"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static(
                    "Authorization, Content-Type, If-None-Match, X-Hotseat-Drop",
                ),
            ),
            (
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from(FILES_PREFLIGHT_MAX_AGE),
            ),
        ],
    )
        .into_response()
}

/// Refuses what a browser page from elsewhere sends on its own, and, with
/// no API key, requests addressed to a name that could be rebound.
async fn guard_browsers(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = request_host(headers);
    if state.api_key.is_none() && !host.is_some_and(is_local_or_ip) {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "without an API key the host answers only requests to an IP address or localhost; \
             start it with --api-key to serve other host names",
        )
        .into_response();
    }
    // A page can't set `Authorization` across origins without a preflight,
    // which the host grants only for the file routes, nor name a token it
    // doesn't hold. Those routes check the bearer is a real credential, so
    // a page elsewhere moves files only with the viewer token it was
    // given, and calls nothing else. A token counts only where one is
    // checked: anywhere else a made-up one would pass for a credential.
    let path = request.uri().path();
    let token = takes_viewer_token(path) && offered_token(headers).is_some();
    let credentialed = headers.contains_key(header::AUTHORIZATION) || token;
    let preflight = request.method() == Method::OPTIONS && is_file_route(path);
    if cross_origin(headers) && !credentialed && !preflight {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "requests from another origin need an API key or a viewer token",
        )
        .into_response();
    }
    next.run(request).await
}

// ---- Seats ------------------------------------------------------------------

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "driver": state.manager.driver_name(),
        "seats": state.manager.seat_count(),
    }))
}

async fn create_seat(
    State(state): State<AppState>,
    Json(spec): Json<SeatSpec>,
) -> ApiResult<Response> {
    let info = state.manager.create_seat(spec).await?;
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

async fn list_seats(State(state): State<AppState>) -> Response {
    Json(state.manager.list_seats()).into_response()
}

async fn get_seat(State(state): State<AppState>, SeatPath(id): SeatPath) -> ApiResult<Response> {
    Ok(Json(state.manager.get_seat(&id)?).into_response())
}

async fn update_seat(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    Json(update): Json<UpdateSeatSpec>,
) -> ApiResult<Response> {
    Ok(Json(state.manager.update_seat(&id, update).await?).into_response())
}

async fn destroy_seat(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
) -> ApiResult<StatusCode> {
    state.manager.destroy_seat(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /v1/seats/:id/mode`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModeRequest {
    mode: SeatMode,
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

/// Who switched the mode when the request doesn't say.
const API_ACTOR: &str = "api";

async fn set_mode(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    Json(request): Json<ModeRequest>,
) -> ApiResult<Response> {
    let actor_id = request
        .actor_id
        .filter(|actor| !actor.is_empty())
        .unwrap_or_else(|| API_ACTOR.to_owned());
    let info = state
        .manager
        .set_mode(&id, request.mode, actor_id, request.note)
        .await?;
    Ok(Json(info).into_response())
}

async fn act(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    Json(action): Json<ControlAction>,
) -> ApiResult<Response> {
    match state.manager.act(&id, action).await? {
        ActionOutcome::Ok { data } => Ok(action_data(data)),
        ActionOutcome::Err { code, message } => Err(action_error(&code, message)),
    }
}

/// An action's result, as the SDK reads it: a screenshot as raw bytes,
/// everything else as JSON.
fn action_data(data: ActionData) -> Response {
    match data {
        ActionData::Screenshot { mime, data, .. } => {
            // The guest names the type; only an image type is served as one.
            let mime = SCREENSHOT_TYPES
                .into_iter()
                .find(|known| known.eq_ignore_ascii_case(&mime))
                .unwrap_or("application/octet-stream");
            (
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
                    (
                        header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    ),
                ],
                data,
            )
                .into_response()
        }
        ActionData::A11yTree { tree } => Json(tree).into_response(),
        ActionData::Windows { windows } => Json(json!({ "windows": windows })).into_response(),
        ActionData::Clipboard { text } => Json(json!({ "text": text })).into_response(),
        ActionData::Json { value } => Json(json!({ "result": value })).into_response(),
        ActionData::Empty => Json(json!({ "ok": true })).into_response(),
    }
}

/// An action the guest refused or failed: refusals by mode conflict, what
/// the guest can't do isn't implemented, bad input is the caller's, and
/// anything else is the guest's.
fn action_error(code: &str, message: String) -> ApiError {
    let (status, code) = match code {
        "seat_in_human_mode" => (StatusCode::CONFLICT, "seat_in_human_mode"),
        "seat_in_observe_mode" => (StatusCode::CONFLICT, "seat_in_observe_mode"),
        "unsupported" => (StatusCode::NOT_IMPLEMENTED, "unsupported"),
        "invalid_input" => (StatusCode::BAD_REQUEST, "invalid_input"),
        "window_not_found" => (StatusCode::BAD_REQUEST, "window_not_found"),
        // Another window has focus, or an element's window closed: the
        // desktop moved on from what the agent saw.
        "window_focus_mismatch" => (StatusCode::CONFLICT, "window_focus_mismatch"),
        "stale_ref" => (StatusCode::CONFLICT, "stale_ref"),
        // The element is outside its window's visible area, and couldn't
        // be scrolled into it.
        "element_offscreen" => (StatusCode::CONFLICT, "element_offscreen"),
        "element_not_found" => (StatusCode::NOT_FOUND, "element_not_found"),
        "launch_failed" => (StatusCode::BAD_GATEWAY, "launch_failed"),
        "a11y_unavailable" => (StatusCode::BAD_GATEWAY, "a11y_unavailable"),
        "target_not_found" => (StatusCode::NOT_FOUND, "target_not_found"),
        // The browser refused the command as given.
        "cdp_error" => (StatusCode::BAD_REQUEST, "cdp_error"),
        "cdp_unavailable" => (StatusCode::BAD_GATEWAY, "cdp_unavailable"),
        _ => (StatusCode::BAD_GATEWAY, "action_failed"),
    };
    ApiError::new(status, code, message)
}

/// The body of `POST /v1/seats/:id/viewer-tokens`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct ViewerTokenRequest {
    ttl_seconds: Option<u64>,
    mode: Option<ViewerScope>,
}

/// The answer of `POST /v1/seats/:id/viewer-tokens`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewerTokenResponse {
    token: String,
    stream_url: String,
    expires_at: u64,
}

async fn create_viewer_token(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    headers: HeaderMap,
    Json(request): Json<ViewerTokenRequest>,
) -> ApiResult<Response> {
    let signed = state.manager.create_viewer_token(
        &id,
        request.mode.unwrap_or_default(),
        request.ttl_seconds.unwrap_or(DEFAULT_TTL_SECONDS),
    )?;
    // A chain of proxies lists one protocol each; the first is the client's.
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|proto| proto.to_str().ok())
        .and_then(|proto| proto.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"));
    let scheme = if secure { "wss" } else { "ws" };
    let host = request_host(&headers).map_or_else(|| state.listen.to_string(), str::to_owned);
    let mut stream_url = format!("{scheme}://{host}/v1/seats/");
    let _ = write!(stream_url, "{id}/stream");
    let response = ViewerTokenResponse {
        token: signed.token,
        stream_url,
        expires_at: signed.expires_at,
    };
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

async fn pause_seat(State(state): State<AppState>, SeatPath(id): SeatPath) -> ApiResult<Response> {
    Ok(Json(state.manager.pause_seat(&id).await?).into_response())
}

async fn resume_seat(State(state): State<AppState>, SeatPath(id): SeatPath) -> ApiResult<Response> {
    Ok(Json(state.manager.resume_seat(&id).await?).into_response())
}

/// `GET /v1/seats/:id/replay`: the recorded Seat's replay so far, as a
/// fast-start MP4 to download.
async fn replay(State(state): State<AppState>, SeatPath(id): SeatPath) -> ApiResult<Response> {
    let replay = state.manager.replay(&id).await?;
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{id}.mp4\""))
        .map_err(|_| ApiError::from(HostError::Replay("unnamable seat".to_owned())))?;
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("video/mp4")),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
        (header::CONTENT_DISPOSITION, disposition),
        (header::CONTENT_LENGTH, HeaderValue::from(replay.len())),
    ];
    Ok((headers, Body::from_stream(replay.into_stream())).into_response())
}

/// `PUT /v1/seats/:id/files/*path`: writes the body to the file, in any
/// mode; with `If-None-Match: *`, only if no file is there yet (RFC 9110,
/// 13.1.2), answering `412` otherwise; with `x-hotseat-drop: 1`, staged
/// for a drop rather than put in the home.
async fn put_file(
    State(state): State<AppState>,
    SeatFile { id, path }: SeatFile,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<Response> {
    let body = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                format!("a file is at most {MAX_FILE_BYTES} bytes"),
            )
        } else {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                rejection.body_text(),
            )
        }
    })?;
    let no_replace = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes().trim_ascii() == b"*");
    let drop = headers
        .get(DROP_HEADER)
        .is_some_and(|value| value.as_bytes().trim_ascii() == b"1");
    let bytes = state
        .manager
        .put_file(&id, &path, Vec::from(body), no_replace, drop)
        .await?;
    Ok(Json(json!({ "path": path, "bytes": bytes })).into_response())
}

/// `GET /v1/seats/:id/files/*path[?download=1]`: the file's bytes, in any
/// mode; with `download=1`, as an attachment named after the file.
async fn get_file(
    State(state): State<AppState>,
    SeatFile { id, path }: SeatFile,
    uri: axum::http::Uri,
) -> ApiResult<Response> {
    let data = state.manager.get_file(&id, &path).await?;
    let mut response = (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        data,
    )
        .into_response();
    let download = uri
        .query()
        .is_some_and(|query| query.split('&').any(|pair| pair == "download=1"));
    if download && let Some(disposition) = attachment(&path) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, disposition);
    }
    Ok(response)
}

/// `attachment; filename="<name>"` for the last segment of `path`, every
/// byte that can't stand in a quoted header value as `_`.
fn attachment(path: &str) -> Option<HeaderValue> {
    let name: String = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            let quotable = c == ' ' || (c.is_ascii_graphic() && !matches!(c, '"' | '\\'));
            if quotable { c } else { '_' }
        })
        .collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).ok()
}

async fn viewer(SeatPath(_id): SeatPath, headers: HeaderMap) -> Response {
    viewer_page::page(request_host(&headers))
}

// ---- WebSockets -------------------------------------------------------------

/// Every subprotocol the client offered.
fn offered_protocols(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
}

/// The viewer token the client offered as a subprotocol.
fn offered_token(headers: &HeaderMap) -> Option<&str> {
    offered_protocols(headers).find_map(|protocol| protocol.strip_prefix(TOKEN_PROTOCOL_PREFIX))
}

/// A WebSocket handshake, checked but not yet answered.
struct Handshake {
    on_upgrade: OnUpgrade,
    accept: HeaderValue,
    /// Whether the client offered subprotocols, so one must be chosen.
    offered: bool,
}

/// Checks that `request` opens a WebSocket, as RFC 6455 has it: an
/// HTTP/1.1 `GET` with a 16-byte key. With a `protocol`, a client that
/// offers subprotocols must offer it; without one, none is chosen.
fn handshake(request: &mut Request, protocol: Option<&str>) -> ApiResult<Handshake> {
    let bad = |message: &str| ApiError::new(StatusCode::BAD_REQUEST, "invalid_request", message);
    let headers = request.headers();
    let upgrade = headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
    let connection = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    let version = headers
        .get(header::SEC_WEBSOCKET_VERSION)
        .is_some_and(|value| value == "13");
    if request.method() != Method::GET
        || request.version() != Version::HTTP_11
        || !upgrade
        || !connection
        || !version
    {
        return Err(bad("this route takes a WebSocket"));
    }
    let key = headers
        .get(header::SEC_WEBSOCKET_KEY)
        .ok_or_else(|| bad("the WebSocket handshake has no key"))?;
    if STANDARD
        .decode(key.as_bytes())
        .map_or(true, |key| key.len() != WEBSOCKET_KEY_LEN)
    {
        return Err(bad("the WebSocket key is malformed"));
    }
    let accept = HeaderValue::from_str(&derive_accept_key(key.as_bytes()))
        .map_err(|_| bad("the WebSocket key is malformed"))?;
    let offered = protocol.is_some() && offered_protocols(headers).next().is_some();
    if offered && !offered_protocols(headers).any(|offered| Some(offered) == protocol) {
        return Err(bad("offer the hotseat.v1 subprotocol"));
    }
    let on_upgrade = request
        .extensions_mut()
        .remove::<OnUpgrade>()
        .ok_or_else(|| bad("the connection can't be upgraded"))?;
    Ok(Handshake {
        on_upgrade,
        accept,
        offered,
    })
}

type Socket = WebSocketStream<TokioIo<Upgraded>>;

/// Answers the handshake and runs `session` on the socket once upgraded,
/// taking messages of up to `max_message` bytes.
fn upgrade<F, Fut>(handshake: Handshake, max_message: usize, session: F) -> Response
where
    F: FnOnce(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Handshake {
        on_upgrade,
        accept,
        offered,
    } = handshake;
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let config = WebSocketConfig::default()
                    .max_message_size(Some(max_message))
                    .max_frame_size(Some(max_message));
                let socket = WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    Role::Server,
                    Some(config),
                )
                .await;
                session(socket).await;
            }
            Err(error) => tracing::debug!(%error, "a WebSocket upgrade failed"),
        }
    });
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::SEC_WEBSOCKET_ACCEPT, accept);
    if offered {
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(STREAM_PROTOCOL),
        );
    }
    response
}

/// `WS /v1/seats/:id/stream`: the live stream, for a viewer token.
async fn stream(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    mut request: Request,
) -> ApiResult<Response> {
    let token = offered_token(request.headers())
        .ok_or_else(|| ApiError::unauthorized("offer a viewer token as hotseat.token.<token>"))?;
    let claims = state
        .manager
        .verify_viewer_token(&id, token)
        .map_err(|error| ApiError::unauthorized(&error.to_string()))?;
    if !offered_protocols(request.headers()).any(|protocol| protocol == STREAM_PROTOCOL) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "offer the hotseat.v1 subprotocol",
        ));
    }
    let conn = state.manager.guest(&id)?;
    let handshake = handshake(&mut request, Some(STREAM_PROTOCOL))?;
    // Only a driver's frames reach the guest; an observer's are dropped.
    let max_message = match claims.mode {
        ViewerScope::Human => MAX_VIEWER_MESSAGE_LEN,
        ViewerScope::Observe => MAX_LISTENER_MESSAGE_LEN,
    };
    let idle_timeout = state.viewer_idle_timeout;
    Ok(upgrade(handshake, max_message, move |socket| async move {
        let mut viewer = Viewer::new(socket, Some(claims.exp));
        let idle = stream_session(&mut viewer, &conn, &claims, idle_timeout).await;
        let frame = idle.then(|| CloseFrame {
            code: CloseCode::Normal,
            reason: VIEWER_IDLE_REASON.into(),
        });
        viewer.close(frame).await;
    }))
}

/// One viewer's or listener's socket, until its token expires.
struct Viewer<S = TokioIo<Upgraded>> {
    socket: WebSocketStream<S>,
    /// Fires when the token it came with expires; `None` for the API key,
    /// which doesn't.
    expiry: Option<Pin<Box<Sleep>>>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Viewer<S> {
    /// A viewer whose token expires at `expires_at`, in seconds since the
    /// Unix epoch.
    fn new(socket: WebSocketStream<S>, expires_at: Option<u64>) -> Self {
        let expiry = expires_at.map(|exp| {
            // A token is valid until the second `exp` begins.
            let left = (UNIX_EPOCH + Duration::from_secs(exp))
                .duration_since(SystemTime::now())
                .unwrap_or_default();
            Box::pin(tokio::time::sleep(left))
        });
        Self { socket, expiry }
    }

    /// Sends `message`. False, so the session ends, when the viewer is
    /// gone, doesn't take it within [`VIEWER_SEND_TIMEOUT`], its token
    /// expires or `closed` resolves first.
    async fn send(&mut self, message: Message, closed: impl Future<Output = ()>) -> bool {
        tokio::select! {
            sent = tokio::time::timeout(VIEWER_SEND_TIMEOUT, self.socket.send(message)) => {
                matches!(sent, Ok(Ok(())))
            }
            () = expired(&mut self.expiry) => false,
            () = closed => false,
        }
    }

    /// Closes the socket with `frame`, or saying so when the token expired,
    /// and waits at most [`VIEWER_CLOSE_TIMEOUT`] for the viewer to take it.
    async fn close(mut self, frame: Option<CloseFrame>) {
        let expired = self
            .expiry
            .as_ref()
            .is_some_and(|expiry| expiry.is_elapsed());
        let frame = if expired {
            Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "the viewer token expired".into(),
            })
        } else {
            frame
        };
        let _ = tokio::time::timeout(VIEWER_CLOSE_TIMEOUT, self.socket.close(frame)).await;
    }
}

/// Resolves once `expiry` fires, and again each time it is awaited after;
/// never without one.
async fn expired(expiry: &mut Option<Pin<Box<Sleep>>>) {
    match expiry {
        Some(expiry) => expiry.await,
        None => std::future::pending().await,
    }
}

/// Sends `message` to the guest. False, so the session ends, when the
/// guest goes or the viewer's token expires first: a guest that stopped
/// reading fills its queue, and must not hold a viewer past its token.
async fn to_guest(viewer: &mut Viewer, conn: &GuestConn, message: &HostMessage) -> bool {
    tokio::select! {
        biased;
        () = expired(&mut viewer.expiry) => false,
        () = conn.closed() => false,
        sent = conn.send(message) => sent.is_ok(),
    }
}

/// Whether a viewer may have the whole screen again, last had at `last`,
/// at most once a [`KEYFRAME_REQUEST_INTERVAL`]; notes now when it may.
fn may_refresh(last: &mut Option<Instant>) -> bool {
    let now = Instant::now();
    let may = last.is_none_or(|at| now >= at + KEYFRAME_REQUEST_INTERVAL);
    if may {
        *last = Some(now);
    }
    may
}

/// Streams the Seat to `viewer` until either side goes, its token expires,
/// or it is idle for `idle_timeout`; true when it was idle. A frame from a
/// driving viewer is activity, and so is agent activity while the agent
/// drives: watching an agent at work is not idling, while a still desktop
/// (even a recorded Seat ticking its taskbar clock) is. Frames go out and
/// the viewer's come in at the same time: a frame slow to send never holds
/// up the person's input. The viewer counts as watching until it says its
/// page is hidden, and gets no picture until it is shown again.
async fn stream_session(
    viewer: &mut Viewer,
    conn: &GuestConn,
    claims: &ViewerClaims,
    idle_timeout: Duration,
) -> bool {
    let subscription = conn.subscribe_stream();
    let mut frames = subscription.frames;
    let mut agent_activity = conn.subscribe_agent_activity();
    for frame in subscription.initial {
        if !viewer.send(Message::Binary(frame), conn.closed()).await {
            return false;
        }
    }
    let watching = conn.watching();
    if !to_guest(viewer, conn, &HostMessage::Refresh).await {
        return false;
    }
    let actor = format!("viewer_{}", claims.jti);
    let activity = Activity::new();
    let shown = AtomicBool::new(true);
    let Viewer { socket, expiry } = viewer;
    let (mut outgoing, incoming) = socket.split();
    let send = async {
        // When it last got the whole screen again for falling behind, and
        // whether it is owed it once more: at most once a
        // KEYFRAME_REQUEST_INTERVAL, so a viewer too slow for the stream
        // can't keep the guest encoding keyframes.
        let mut refreshed: Option<Instant> = None;
        let mut owed = false;
        // What the stream said instead of a frame while a burst was sent.
        let mut held: Option<RecvError> = None;
        loop {
            // Owed only once refreshed, so the session's start never counts.
            let due = refreshed.map_or(activity.started, |at| at + KEYFRAME_REQUEST_INTERVAL);
            let received = if let Some(error) = held.take() {
                Err(error)
            } else {
                tokio::select! {
                    received = frames.recv() => received,
                    () = tokio::time::sleep_until(due), if owed => Err(RecvError::Lagged(0)),
                }
            };
            match received {
                Ok(frame) if !reaches(&frame, claims.mode, &shown) => {}
                Ok(frame) => {
                    let Ok(next) = send_burst(
                        &mut outgoing,
                        &mut frames,
                        frame,
                        (claims.mode, &shown),
                        VIEWER_SEND_TIMEOUT,
                    )
                    .await
                    else {
                        return;
                    };
                    held = next;
                }
                // Behind: the frames it missed are gone, so it gets the
                // whole screen again.
                Err(RecvError::Lagged(_)) => {
                    owed = !may_refresh(&mut refreshed);
                    if !owed && conn.send(&HostMessage::Refresh).await.is_err() {
                        return;
                    }
                }
                Err(RecvError::Closed) => return,
            }
        }
    };
    let receive = receive_viewer_frames(
        incoming,
        conn,
        ViewerSide {
            scope: claims.mode,
            actor: &actor,
            activity: &activity,
            watching,
            shown: &shown,
        },
    );
    let agent = async {
        while agent_activity.changed().await.is_ok() {
            if conn.mode() == SeatMode::Agent {
                activity.note();
            }
        }
    };
    tokio::select! {
        () = send => false,
        () = receive => false,
        () = agent => false,
        () = activity.idle(idle_timeout) => true,
        () = conn.closed() => false,
        () = expired(expiry) => false,
    }
}

/// What a stream session knows of its viewer while reading what it sends.
struct ViewerSide<'a> {
    scope: ViewerScope,
    actor: &'a str,
    activity: &'a Activity,
    /// Counts the viewer as watching while its page is shown.
    watching: Watching,
    /// Whether its page is shown, for frames going out.
    shown: &'a AtomicBool,
}

/// Reads incoming viewer WebSocket messages and forwards allowed frames to
/// the guest, coalescing rate-limited keyframe requests so one still fires
/// when the cooldown elapses. A viewer shown again asks for one too, as it
/// got no picture while hidden.
async fn receive_viewer_frames(
    mut incoming: futures_util::stream::SplitStream<&mut Socket>,
    conn: &GuestConn,
    mut viewer: ViewerSide<'_>,
) {
    let mut refreshed: Option<Instant> = None;
    let mut owed = false;
    loop {
        let due = refreshed.map_or(viewer.activity.started, |at| at + KEYFRAME_REQUEST_INTERVAL);
        let next = tokio::select! {
            message = incoming.next() => message,
            () = tokio::time::sleep_until(due), if owed => {
                owed = !may_refresh(&mut refreshed);
                if !owed && conn.send(&HostMessage::Refresh).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let Some(Ok(message)) = next else {
            return;
        };
        let data = match message {
            Message::Binary(data) => data,
            Message::Close(_) => return,
            _ => continue,
        };
        let message = match viewer_frame(&data, viewer.scope, viewer.actor) {
            Some(StreamFrame::Watch { active }) => {
                viewer.shown.store(active, Ordering::Relaxed);
                let changed = viewer.watching.set_active(active);
                if !active {
                    owed = false;
                    continue;
                }
                if !changed {
                    continue;
                }
                owed = !may_refresh(&mut refreshed);
                if owed {
                    continue;
                }
                HostMessage::Refresh
            }
            Some(StreamFrame::RequestKeyframe) => {
                owed = !may_refresh(&mut refreshed);
                if owed {
                    continue;
                }
                HostMessage::Refresh
            }
            Some(StreamFrame::TimeZone {
                name,
                offset_minutes,
            }) => HostMessage::SetTimeZone {
                name,
                offset_minutes: Some(offset_minutes),
            },
            Some(frame) => {
                viewer.activity.note();
                HostMessage::Stream(frame)
            }
            None => continue,
        };
        if conn.send(&message).await.is_err() {
            return;
        }
    }
}

/// When a session last saw activity, which restarts its idle clock.
struct Activity {
    started: Instant,
    /// Milliseconds from `started` to the latest activity.
    last_ms: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    fn note(&self) {
        let since = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.store(since, Ordering::Relaxed);
    }

    /// Resolves once there was no activity for `timeout`. It wakes only
    /// when that would be so by the latest activity it knew of, not on
    /// every activity.
    async fn idle(&self, timeout: Duration) {
        loop {
            let last = self.last_ms.load(Ordering::Relaxed);
            tokio::time::sleep_until(self.started + Duration::from_millis(last) + timeout).await;
            if self.last_ms.load(Ordering::Relaxed) == last {
                return;
            }
        }
    }
}

/// Soft byte cap per WebSocket write burst so small frames coalesce into one
/// write while large frames flush promptly and stay within a single
/// [`VIEWER_SEND_TIMEOUT`] even on slow links.
const BURST_BYTES: usize = 64 * 1024;

/// Sends `frame`, and the frames already waiting after it up to
/// [`FRAME_BUFFER`] frames or [`BURST_BYTES`] bytes, in one write, applying
/// `timeout` per sink step; returns what the stream said instead of a frame,
/// if it did, for the caller to take next.
async fn send_burst<S: Sink<Message> + Unpin>(
    outgoing: &mut S,
    frames: &mut broadcast::Receiver<Bytes>,
    frame: Bytes,
    (scope, shown): (ViewerScope, &AtomicBool),
    timeout: Duration,
) -> Result<Option<RecvError>, ()> {
    let mut bytes = frame.len();
    tokio::time::timeout(timeout, outgoing.feed(Message::Binary(frame)))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    let mut held = None;
    for _ in 1..FRAME_BUFFER {
        if bytes >= BURST_BYTES {
            break;
        }
        match frames.try_recv() {
            Ok(frame) if !reaches(&frame, scope, shown) => {}
            Ok(frame) => {
                bytes = bytes.saturating_add(frame.len());
                tokio::time::timeout(timeout, outgoing.feed(Message::Binary(frame)))
                    .await
                    .map_err(|_| ())?
                    .map_err(|_| ())?;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Lagged(missed)) => {
                held = Some(RecvError::Lagged(missed));
                break;
            }
            Err(TryRecvError::Closed) => {
                held = Some(RecvError::Closed);
                break;
            }
        }
    }
    tokio::time::timeout(timeout, outgoing.flush())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    Ok(held)
}

/// Whether a frame from the guest goes to a viewer of `scope` ([`reaches_viewer`])
/// whose page is `shown`: a hidden page gets no picture, but still the sound
/// someone else watching keeps coming.
fn reaches(frame: &[u8], scope: ViewerScope, shown: &AtomicBool) -> bool {
    let picture = matches!(
        frame.first().copied().map(FrameTag::try_from),
        Some(Ok(FrameTag::Tile | FrameTag::Video))
    );
    (!picture || shown.load(Ordering::Relaxed)) && reaches_viewer(frame, scope)
}

/// Whether a frame from the guest goes to a viewer of `scope`: a download
/// goes only to the person driving, never to someone watching, and only for
/// a valid relative file path.
fn reaches_viewer(frame: &[u8], scope: ViewerScope) -> bool {
    if frame.first() != Some(&(FrameTag::FileDownload as u8)) {
        return true;
    }
    if scope != ViewerScope::Human {
        return false;
    }
    matches!(
        StreamFrame::decode(frame),
        Ok((StreamFrame::FileDownload { path }, used))
            if used == frame.len() && hotseat_proto::file_path_segments(&path).is_ok()
    )
}

/// The frame a viewer sent, if its token lets it reach the guest. Any
/// viewer may ask for a keyframe, as any viewer's decoder can fail, and say
/// whether it shows the stream, as any viewer watches it. An
/// `observe` viewer only watches: its input, resizes, clipboard, drops,
/// time zone and mode requests are dropped, so it can never take over or
/// change the Seat. A `human`
/// viewer's mode requests carry its token's actor, not one it names.
fn viewer_frame(data: &Bytes, scope: ViewerScope, actor: &str) -> Option<StreamFrame> {
    let (frame, used) = StreamFrame::decode(data).ok()?;
    if used != data.len() {
        return None;
    }
    if matches!(
        frame,
        StreamFrame::RequestKeyframe | StreamFrame::Watch { .. }
    ) {
        return Some(frame);
    }
    if scope != ViewerScope::Human {
        return None;
    }
    match frame {
        StreamFrame::Input(_)
        | StreamFrame::Resize(_)
        | StreamFrame::Clipboard { .. }
        | StreamFrame::FileDrop { .. }
        | StreamFrame::TimeZone { .. } => Some(frame),
        StreamFrame::Mode { mode, reason, .. } => Some(StreamFrame::Mode {
            mode,
            actor_id: actor.to_owned(),
            reason,
        }),
        StreamFrame::Config { .. }
        | StreamFrame::Tile { .. }
        | StreamFrame::Video { .. }
        | StreamFrame::Cursor { .. }
        | StreamFrame::Audio { .. }
        | StreamFrame::FileDownload { .. }
        | StreamFrame::RequestKeyframe
        | StreamFrame::Watch { .. } => None,
    }
}

/// `WS /v1/seats/:id/events`: the Seat's events as JSON text messages, for
/// the API key or a viewer token.
async fn events(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    mut request: Request,
) -> ApiResult<Response> {
    // A token's listener goes when its token expires; the API key's stays.
    let expires_at = match offered_token(request.headers()) {
        Some(token) => Some(
            state
                .manager
                .verify_viewer_token(&id, token)
                .map_err(|error| ApiError::unauthorized(&error.to_string()))?
                .exp,
        ),
        None if has_api_key(state.api_key.as_deref(), request.headers()) => None,
        None => {
            return Err(ApiError::unauthorized(
                "bear the API key or offer a viewer token as hotseat.token.<token>",
            ));
        }
    };
    let conn = state.manager.guest(&id)?;
    let handshake = handshake(&mut request, Some(STREAM_PROTOCOL))?;
    Ok(upgrade(
        handshake,
        MAX_LISTENER_MESSAGE_LEN,
        move |socket| async move {
            let mut viewer = Viewer::new(socket, expires_at);
            events_session(&mut viewer, &conn).await;
            viewer.close(None).await;
        },
    ))
}

/// Sends events until the listener, the guest or the token goes. An event
/// isn't cut off by the guest going: the last ones, such as the Seat
/// stopping, still go out.
async fn events_session(viewer: &mut Viewer, conn: &GuestConn) {
    let mut events = conn.subscribe_events();
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    let Ok(text) = serde_json::to_string(&event) else { continue };
                    if !viewer.send(Message::text(text), std::future::pending()).await {
                        return;
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "an events listener fell behind");
                }
                Err(RecvError::Closed) => return,
            },
            message = viewer.socket.next() => match message {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            () = conn.closed() => {
                // What was sent before the guest went, such as the Seat
                // stopping, still goes out.
                loop {
                    match events.try_recv() {
                        Ok(event) => {
                            let Ok(text) = serde_json::to_string(&event) else { continue };
                            if !viewer.send(Message::text(text), std::future::pending()).await {
                                return;
                            }
                        }
                        Err(TryRecvError::Lagged(_)) => {}
                        Err(_) => return,
                    }
                }
            }
            () = expired(&mut viewer.expiry) => return,
        }
    }
}

/// `WS /v1/seats/:id/cdp[?target=<id>]`: a CDP session to the Seat's
/// browser (the browser target without `target`, as CDP clients expect),
/// for the API key. The session opens before the handshake is
/// answered, so a Seat that is paused, has no browser or no such target
/// gets an HTTP error instead of a socket that closes at once.
async fn cdp(
    State(state): State<AppState>,
    SeatPath(id): SeatPath,
    mut request: Request,
) -> ApiResult<Response> {
    let target = cdp_target(request.uri().query())?;
    let handshake = handshake(&mut request, None)?;
    let session = state.manager.open_cdp(&id, target).await?;
    Ok(upgrade(
        handshake,
        MAX_CDP_MESSAGE_BYTES,
        move |socket| async move {
            cdp_session(Viewer::new(socket, None), session).await;
        },
    ))
}

/// The `target` of a CDP route's query, if it names one. Target ids need
/// no escaping, so an escaped one is refused rather than decoded.
fn cdp_target(query: Option<&str>) -> ApiResult<Option<CdpTarget>> {
    let mut targets = query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.strip_prefix("target="));
    let target = targets.next();
    if targets.next().is_some() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "name one target",
        ));
    }
    target
        .map(|target| {
            target
                .parse()
                .map_err(|error: hotseat_proto::InvalidCdpTarget| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        error.to_string(),
                    )
                })
        })
        .transpose()
}

/// The longest close reason a WebSocket close frame carries, in bytes.
const MAX_CLOSE_REASON: usize = 123;

/// Passes text messages both ways until the client, the target or the
/// guest goes, then closes the socket, saying why when the guest did.
async fn cdp_session(mut client: Viewer, mut session: CdpSession) {
    let reason = loop {
        tokio::select! {
            event = session.recv() => match event {
                Some(CdpEvent::Message(text)) => {
                    if !client.send(Message::text(text), std::future::pending()).await {
                        return;
                    }
                }
                Some(CdpEvent::Closed(reason)) => {
                    break reason.unwrap_or_else(|| "the CDP target closed".to_owned());
                }
                None => break "the seat stopped".to_owned(),
            },
            message = client.socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if session.send(text.as_str().to_owned()).await.is_err() {
                        break "the seat stopped".to_owned();
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                // CDP is text; pings are answered by the socket itself.
                Some(Ok(_)) => {}
            },
        }
    };
    let mut cut = reason.len().min(MAX_CLOSE_REASON);
    while !reason.is_char_boundary(cut) {
        cut -= 1;
    }
    let frame = CloseFrame {
        code: CloseCode::Away,
        reason: reason[..cut].into(),
    };
    let _ = tokio::time::timeout(VIEWER_CLOSE_TIMEOUT, client.socket.close(Some(frame))).await;
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;

    use super::*;
    use crate::tokens::unix_now;

    #[test]
    fn only_ip_addresses_and_localhost_are_local() {
        for host in [
            "127.0.0.1",
            "127.0.0.1:7420",
            "localhost",
            "LOCALHOST:7420",
            "[::1]:7420",
            "[::1]",
            "10.0.0.5:80",
        ] {
            assert!(is_local_or_ip(host), "{host}");
        }
        for host in [
            "example.com",
            "example.com:7420",
            "127.0.0.1.nip.io",
            "localhost.evil:80",
        ] {
            assert!(!is_local_or_ip(host), "{host}");
        }
    }

    /// A viewer whose peer never reads, and the peer.
    async fn stalled(expires_at: Option<u64>) -> (Viewer<DuplexStream>, DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(1024);
        let socket = WebSocketStream::from_raw_socket(ours, Role::Server, None).await;
        (Viewer::new(socket, expires_at), theirs)
    }

    fn big() -> Message {
        Message::Binary(Bytes::from(vec![0; 64 * 1024]))
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_viewer_is_dropped_in_bounded_time() {
        let (mut viewer, _peer) = stalled(None).await;
        let started = Instant::now();
        assert!(!viewer.send(big(), std::future::pending()).await);
        assert!(started.elapsed() >= VIEWER_SEND_TIMEOUT);
        viewer.close(None).await;
        assert!(started.elapsed() <= VIEWER_SEND_TIMEOUT + VIEWER_CLOSE_TIMEOUT * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_send_ends_when_the_token_expires_or_the_guest_goes() {
        let (mut viewer, _peer) = stalled(Some(unix_now() + 1)).await;
        let started = Instant::now();
        assert!(!viewer.send(big(), std::future::pending()).await);
        assert!(started.elapsed() < VIEWER_SEND_TIMEOUT);

        let (mut viewer, _peer) = stalled(None).await;
        let started = Instant::now();
        assert!(!viewer.send(big(), std::future::ready(())).await);
        assert!(started.elapsed() < VIEWER_SEND_TIMEOUT);
    }

    fn bearing(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(value).expect("header"),
        );
        headers
    }

    #[test]
    fn an_empty_api_key_opens_nothing() {
        for given in ["Bearer ", "Bearer", "Bearer x"] {
            assert!(!has_api_key(Some(""), &bearing(given)), "{given}");
        }
        assert!(!has_api_key(Some(""), &HeaderMap::new()));
        assert!(has_api_key(Some("k"), &bearing("Bearer k")));
        assert!(!has_api_key(Some("k"), &bearing("Bearer K")));
        assert!(has_api_key(None, &HeaderMap::new()));
    }

    #[test]
    fn only_plain_authorities_are_hosts() {
        let host = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, HeaderValue::from_str(value).expect("header"));
            request_host(&headers).map(str::to_owned)
        };
        for good in ["127.0.0.1:7420", "localhost", "[::1]:7420", "seats.example"] {
            assert_eq!(host(good).as_deref(), Some(good));
        }
        for bad in [
            "",
            "user@127.0.0.1:7420",
            "localhost:",
            "localhost:port",
            "localhost:70000",
            ":7420",
            "a b",
            "seats.example;script-src",
        ] {
            assert_eq!(host(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_origin_must_be_the_hosts() {
        let host = Some("127.0.0.1:7420");
        assert!(same_origin(
            &HeaderValue::from_static("http://127.0.0.1:7420"),
            host
        ));
        assert!(!same_origin(
            &HeaderValue::from_static("https://evil.example"),
            host
        ));
        assert!(!same_origin(&HeaderValue::from_static("null"), host));
    }

    #[test]
    fn only_image_types_are_served_as_screenshots() {
        let served = |mime: &str| {
            action_data(ActionData::Screenshot {
                mime: mime.to_owned(),
                width: 1,
                height: 1,
                data: b"x".to_vec(),
            })
        };
        let png = served("image/png");
        assert_eq!(png.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(png.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            served("text/html").headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
    }

    #[test]
    fn an_observer_reaches_the_guest_with_nothing() {
        let frames = [
            StreamFrame::Input(hotseat_proto::InputEvent::PointerMove { x: 1, y: 2 }),
            StreamFrame::Resize(hotseat_proto::Viewport::default()),
            StreamFrame::Mode {
                mode: SeatMode::Human,
                actor_id: String::new(),
                reason: None,
            },
            StreamFrame::FileDrop {
                x: 1,
                y: 2,
                paths: vec!["a.txt".to_owned()],
            },
            StreamFrame::TimeZone {
                name: "UTC".to_owned(),
                offset_minutes: 0,
            },
        ];
        for frame in frames {
            let data = Bytes::from(frame.encode().expect("encodes"));
            assert_eq!(viewer_frame(&data, ViewerScope::Observe, "viewer_x"), None);
            assert!(viewer_frame(&data, ViewerScope::Human, "viewer_x").is_some());
        }
        // But any viewer may ask for the whole screen again, and say
        // whether it shows the stream.
        for frame in [
            StreamFrame::RequestKeyframe,
            StreamFrame::Watch { active: false },
            StreamFrame::Watch { active: true },
        ] {
            let request = Bytes::from(frame.encode().expect("encodes"));
            for scope in [ViewerScope::Observe, ViewerScope::Human] {
                assert_eq!(
                    viewer_frame(&request, scope, "viewer_x"),
                    Some(frame.clone())
                );
            }
        }
    }

    #[test]
    fn a_hidden_viewer_gets_no_picture_but_still_the_sound() {
        let tile = StreamFrame::Tile {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            webp: vec![1],
        };
        let video = StreamFrame::Video {
            ts_us: 1,
            keyframe: true,
            h264: vec![1],
        };
        let audio = StreamFrame::Audio {
            ts_us: 1,
            opus: vec![1],
        };
        let cursor = StreamFrame::Cursor {
            hot_x: 0,
            hot_y: 0,
            image: hotseat_proto::CursorImage::Css("text".to_owned()),
        };
        let reached = |shown: bool| {
            let shown = AtomicBool::new(shown);
            [&tile, &video, &audio, &cursor].map(|frame| {
                let bytes = frame.encode().expect("encodes");
                reaches(&bytes, ViewerScope::Observe, &shown)
            })
        };
        assert_eq!(reached(true), [true; 4]);
        assert_eq!(reached(false), [false, false, true, true]);
    }

    #[test]
    fn downloads_reach_only_the_driver_and_never_come_from_a_viewer() {
        let download = StreamFrame::FileDownload {
            path: "q1.pdf".to_owned(),
        }
        .encode()
        .expect("encodes");
        assert!(reaches_viewer(&download, ViewerScope::Human));
        assert!(!reaches_viewer(&download, ViewerScope::Observe));
        let traversal = StreamFrame::FileDownload {
            path: "../../other/files/secret.txt".to_owned(),
        }
        .encode()
        .expect("encodes");
        assert!(!reaches_viewer(&traversal, ViewerScope::Human));
        let cursor = StreamFrame::Cursor {
            hot_x: 0,
            hot_y: 0,
            image: hotseat_proto::CursorImage::Css("text".to_owned()),
        }
        .encode()
        .expect("encodes");
        assert!(reaches_viewer(&cursor, ViewerScope::Observe));
        let data = Bytes::from(download);
        assert_eq!(viewer_frame(&data, ViewerScope::Human, "viewer_x"), None);
    }

    #[test]
    fn an_attachment_is_named_after_its_files_last_segment() {
        assert_eq!(
            attachment("reports/q1 final.pdf")
                .as_ref()
                .map(HeaderValue::as_bytes),
            Some(&b"attachment; filename=\"q1 final.pdf\""[..])
        );
        assert_eq!(
            attachment("a\"b;\u{e9}.txt")
                .as_ref()
                .map(HeaderValue::as_bytes),
            Some(&b"attachment; filename=\"a_b;_.txt\""[..])
        );
    }

    #[test]
    fn a_cdp_route_names_at_most_one_plain_target() {
        assert_eq!(cdp_target(None).ok(), Some(None));
        assert_eq!(cdp_target(Some("x=1")).ok(), Some(None));
        assert_eq!(
            cdp_target(Some("target=ABC-1.2_3"))
                .ok()
                .flatten()
                .as_ref()
                .map(CdpTarget::as_str),
            Some("ABC-1.2_3")
        );
        for bad in [
            "target=",
            "target=a%2Fb",
            "target=../x",
            "target=a&target=b",
        ] {
            assert!(cdp_target(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_drivers_mode_request_carries_its_tokens_actor() {
        let frame = StreamFrame::Mode {
            mode: SeatMode::Human,
            actor_id: "someone-else".to_owned(),
            reason: Some("MFA".to_owned()),
        };
        let data = Bytes::from(frame.encode().expect("encodes"));
        assert_eq!(
            viewer_frame(&data, ViewerScope::Human, "viewer_1"),
            Some(StreamFrame::Mode {
                mode: SeatMode::Human,
                actor_id: "viewer_1".to_owned(),
                reason: Some("MFA".to_owned()),
            })
        );
    }
}
