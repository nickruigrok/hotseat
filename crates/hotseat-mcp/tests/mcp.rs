//! The MCP server end to end: JSON-RPC lines in, through a stand-in host,
//! answers out.

#![cfg(test)]

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hotseat_mcp::{HostClient, MAX_IN_FLIGHT_CALLS, MAX_LINE_LEN, Server, serve};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// The bytes the stand-in host's screenshots carry.
const WEBP: &[u8] = b"RIFF\x00\x00\x00\x00WEBPVP8 ";

/// What the stand-in host was asked.
#[derive(Debug, Default)]
struct Asked {
    /// Each action, with the Seat it ran on.
    actions: Vec<(String, Value)>,
    /// Each request's path and query, as sent.
    uris: Vec<String>,
    authorization: Vec<String>,
    files: HashMap<String, Vec<u8>>,
    /// The Seats it lists.
    seats: Vec<Value>,
}

type Shared = Arc<Mutex<Asked>>;

fn record(asked: &Shared, uri: &Uri, headers: &HeaderMap) {
    let mut asked = asked.lock().expect("lock");
    asked.uris.push(uri.to_string());
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        asked
            .authorization
            .push(value.to_str().expect("ascii").to_owned());
    }
}

fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response()
}

async fn act(
    State(asked): State<Shared>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    axum::Json(action): axum::Json<Value>,
) -> Response {
    record(&asked, &uri, &headers);
    asked
        .lock()
        .expect("lock")
        .actions
        .push((id, action.clone()));
    match action["type"].as_str() {
        Some("screenshot") => ([(header::CONTENT_TYPE, "image/webp")], WEBP).into_response(),
        Some("windows") => axum::Json(json!({ "windows": [] })).into_response(),
        Some("key") => api_error(
            StatusCode::CONFLICT,
            "seat_in_human_mode",
            "A person drives this seat.",
        ),
        _ => axum::Json(json!({ "ok": true })).into_response(),
    }
}

async fn put_file(
    State(asked): State<Shared>,
    Path((_id, path)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    record(&asked, &uri, &headers);
    let bytes = body.len();
    asked
        .lock()
        .expect("lock")
        .files
        .insert(path.clone(), body.to_vec());
    axum::Json(json!({ "path": path, "bytes": bytes })).into_response()
}

async fn get_file(
    State(asked): State<Shared>,
    Path((_id, path)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    record(&asked, &uri, &headers);
    let stored = asked.lock().expect("lock").files.get(&path).cloned();
    match stored {
        Some(data) => data.into_response(),
        None => api_error(StatusCode::NOT_FOUND, "file_not_found", "no such file"),
    }
}

async fn list_seats(State(asked): State<Shared>, uri: Uri, headers: HeaderMap) -> Response {
    record(&asked, &uri, &headers);
    let seats = asked.lock().expect("lock").seats.clone();
    axum::Json(seats).into_response()
}

/// A Seat as the host lists it.
fn listed(id: &str, status: &str) -> Value {
    json!({ "id": id, "status": status, "mode": "agent", "spec": {} })
}

/// A stand-in Hotseat host, on a free port.
async fn fake_host() -> (SocketAddr, Shared) {
    let asked = Shared::default();
    let router = axum::Router::new()
        .route("/v1/seats", get(list_seats))
        .route("/v1/seats/{id}/actions", post(act))
        .route("/v1/seats/{id}/files/{*path}", get(get_file).put(put_file))
        .with_state(Arc::clone(&asked));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, router).await });
    (addr, asked)
}

/// An MCP client's end of a server for the host at `addr`, acting on
/// `seat_1` unless told otherwise.
struct Session {
    input: DuplexStream,
    output: Lines<BufReader<DuplexStream>>,
    /// The server, until it stops.
    task: JoinHandle<io::Result<()>>,
}

impl Session {
    fn start(addr: SocketAddr, seat: Option<&str>) -> Self {
        let client =
            HostClient::new(&format!("http://{addr}"), Some("hs_test".to_owned())).expect("client");
        let server = Server::new(client, seat.map(|seat| seat.parse().expect("id")));
        let (input, server_input) = tokio::io::duplex(64 * 1024);
        let (server_output, output) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(serve(server, BufReader::new(server_input), server_output));
        Self {
            input,
            output: BufReader::new(output).lines(),
            task,
        }
    }

    async fn send(&mut self, line: &str) {
        self.input
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("sends");
    }

    async fn answer(&mut self) -> Value {
        let line = self
            .output
            .next_line()
            .await
            .expect("reads")
            .expect("an answer");
        serde_json::from_str(&line).expect("JSON")
    }

    /// Sends request `id` and reads its answer.
    async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send(&request.to_string()).await;
        let answer = self.answer().await;
        assert_eq!(answer["id"], id, "{answer}");
        answer
    }

    /// Calls `tool` and reads its result.
    async fn call(&mut self, id: u64, tool: &str, arguments: Value) -> Value {
        self.request(
            id,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
        .await
    }
}

#[tokio::test]
async fn a_client_initializes_lists_the_tools_and_pings() {
    let (addr, _) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let initialized = session
        .request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }),
        )
        .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        initialized["result"]["capabilities"]["tools"]["listChanged"],
        false
    );
    assert_eq!(initialized["result"]["serverInfo"]["name"], "hotseat");

    // A notification is heard, never answered: the next answer is the ping's.
    session
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    let pong = session.request(2, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));

    let listed = session.request(3, "tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "seat_list",
            "seat_screenshot",
            "seat_click",
            "seat_move",
            "seat_drag",
            "seat_scroll",
            "seat_type",
            "seat_type_secret",
            "seat_key",
            "seat_wait",
            "seat_a11y_tree",
            "seat_cdp",
            "seat_windows",
            "seat_focus_window",
            "seat_launch",
            "seat_clipboard_get",
            "seat_clipboard_set",
            "seat_file_put",
            "seat_file_get",
            "seat_request_human",
        ]
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].is_string(), "{tool}");
    }
}

#[tokio::test]
async fn malformed_and_unknown_messages_get_json_rpc_errors() {
    let (addr, asked) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    session.send("{not json").await;
    let unparsed = session.answer().await;
    assert_eq!(unparsed["error"]["code"], -32_700);
    assert_eq!(unparsed["id"], Value::Null);

    let unknown = session.request(1, "resources/list", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32_601);

    let no_tool = session.call(2, "seat_teleport", json!({})).await;
    assert_eq!(no_tool["error"]["code"], -32_602);

    let too_long = session.call(3, "seat_wait", json!({ "ms": 10_001 })).await;
    assert_eq!(too_long["error"]["code"], -32_602);

    let stray = session
        .call(4, "seat_click", json!({ "x": 1, "y": 2, "force": true }))
        .await;
    assert_eq!(stray["error"]["code"], -32_602);

    session.send(r#"{"jsonrpc":"2.0","id":5}"#).await;
    assert_eq!(session.answer().await["error"]["code"], -32_600);

    assert_eq!(asked.lock().expect("lock").actions, Vec::new());
}

#[tokio::test]
async fn invalid_requests_are_answered_and_only_notifications_go_unanswered() {
    let (addr, _) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    // An id that is not a string, a number or null is no id.
    for id in [json!({}), json!([]), json!(true)] {
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        session.send(&request.to_string()).await;
        let refused = session.answer().await;
        assert_eq!(refused["error"]["code"], -32_600, "{request}");
        assert_eq!(refused["id"], Value::Null, "{request}");
    }

    // Not a request, with no id to answer to: refused all the same.
    for message in [
        "{}",
        r#"{"jsonrpc":"1.0","method":"ping"}"#,
        r#"{"jsonrpc":"2.0"}"#,
        r#"{"jsonrpc":"2.0","method":7}"#,
        "[]",
    ] {
        session.send(message).await;
        let refused = session.answer().await;
        assert_eq!(refused["error"]["code"], -32_600, "{message}");
        assert_eq!(refused["id"], Value::Null, "{message}");
    }

    // An invalid request with a valid id is refused under that id.
    session
        .send(r#"{"jsonrpc":"1.0","id":"a","method":"ping"}"#)
        .await;
    let refused = session.answer().await;
    assert_eq!(refused["error"]["code"], -32_600);
    assert_eq!(refused["id"], "a");

    // A null id is still a request, and answered.
    session
        .send(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
        .await;
    let pong = session.answer().await;
    assert_eq!(pong["result"], json!({}));
    assert_eq!(pong["id"], Value::Null);

    // Valid notifications are heard, never answered: the next answer is
    // the ping's.
    session
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    session
        .send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#)
        .await;
    let pong = session.request(9, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
}

#[tokio::test]
async fn a_screenshot_comes_back_as_an_image() {
    let (addr, asked) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let shot = session.call(1, "seat_screenshot", json!({})).await;
    assert_eq!(
        shot["result"]["content"],
        json!([{ "type": "image", "data": STANDARD.encode(WEBP), "mimeType": "image/webp" }])
    );
    assert_eq!(shot["result"].get("isError"), None);
    let asked = asked.lock().expect("lock");
    assert_eq!(
        asked.actions,
        [("seat_1".to_owned(), json!({ "type": "screenshot" }))]
    );
    assert_eq!(asked.authorization, ["Bearer hs_test"]);
}

#[tokio::test]
async fn actions_run_on_the_default_seat_or_the_one_named() {
    let (addr, asked) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let clicked = session
        .call(
            1,
            "seat_click",
            json!({ "ref": "e3", "clicks": 2, "expectedWindowId": "w1" }),
        )
        .await;
    assert_eq!(
        clicked["result"]["content"],
        json!([{ "type": "text", "text": r#"{"ok":true}"# }])
    );
    session
        .call(
            2,
            "seat_launch",
            json!({ "seatId": "seat_2", "program": "gedit", "args": ["notes.txt"] }),
        )
        .await;
    let windows = session.call(3, "seat_windows", json!({})).await;
    assert_eq!(windows["result"]["content"][0]["text"], r#"{"windows":[]}"#);

    assert_eq!(
        asked.lock().expect("lock").actions,
        [
            (
                "seat_1".to_owned(),
                json!({
                    "type": "click",
                    "button": "left",
                    "ref": "e3", "clicks": 2, "expectedWindowId": "w1" })
            ),
            (
                "seat_2".to_owned(),
                json!({ "type": "launch", "program": "gedit", "args": ["notes.txt"] })
            ),
            ("seat_1".to_owned(), json!({ "type": "windows" })),
        ]
    );
}

#[tokio::test]
async fn seat_list_lists_the_hosts_seats() {
    let (addr, asked) = fake_host().await;
    let seats = vec![listed("seat_1", "running"), listed("seat_2", "paused")];
    asked.lock().expect("lock").seats.clone_from(&seats);
    let mut session = Session::start(addr, Some("seat_1"));

    let list = session.call(1, "seat_list", json!({})).await;
    let text = list["result"]["content"][0]["text"].as_str().expect("text");
    assert_eq!(
        serde_json::from_str::<Value>(text).expect("JSON"),
        json!(seats)
    );
    let named = session
        .call(2, "seat_list", json!({ "seatId": "seat_1" }))
        .await;
    assert_eq!(named["error"]["code"], -32_602);
    assert_eq!(asked.lock().expect("lock").uris, ["/v1/seats"]);
}

#[tokio::test]
async fn without_a_seat_named_a_call_acts_on_the_only_one_running() {
    let (addr, asked) = fake_host().await;
    asked.lock().expect("lock").seats = vec![
        listed("seat_0", "starting"),
        listed("seat_7", "running"),
        listed("seat_8", "paused"),
        listed("seat_9", "stopped"),
    ];
    let mut session = Session::start(addr, None);

    let windows = session.call(1, "seat_windows", json!({})).await;
    assert_eq!(windows["result"]["content"][0]["text"], r#"{"windows":[]}"#);
    let named = session
        .call(2, "seat_windows", json!({ "seatId": "seat_9" }))
        .await;
    assert!(named["result"].is_object(), "{named}");
    let asked = asked.lock().expect("lock");
    assert_eq!(
        asked.actions,
        [
            ("seat_7".to_owned(), json!({ "type": "windows" })),
            ("seat_9".to_owned(), json!({ "type": "windows" })),
        ]
    );
    // A Seat named needs no list.
    assert_eq!(
        asked.uris,
        [
            "/v1/seats",
            "/v1/seats/seat_7/actions",
            "/v1/seats/seat_9/actions"
        ]
    );
}

#[tokio::test]
async fn without_a_seat_named_none_or_many_running_is_an_error_to_act_on() {
    let (addr, asked) = fake_host().await;
    asked.lock().expect("lock").seats = vec![listed("seat_1", "paused")];
    let mut session = Session::start(addr, None);

    let none = session.call(1, "seat_windows", json!({})).await;
    assert_eq!(none["result"]["isError"], true);
    assert_eq!(
        none["result"]["content"][0]["text"],
        "no Seat is running: start one with `hotseat up`, or name one with seatId"
    );

    asked.lock().expect("lock").seats = vec![
        listed("seat_1", "running"),
        listed("seat_2", "paused"),
        listed("seat_3", "running"),
    ];
    let many = session
        .call(2, "seat_file_get", json!({ "path": "a.txt" }))
        .await;
    assert_eq!(many["result"]["isError"], true);
    assert_eq!(
        many["result"]["content"][0]["text"],
        "2 Seats are running (seat_1, seat_3): name one with seatId"
    );
    let asked = asked.lock().expect("lock");
    assert_eq!(asked.actions, Vec::new());
    assert_eq!(asked.uris, ["/v1/seats", "/v1/seats"]);
}

#[tokio::test]
async fn the_servers_seat_comes_before_the_only_one_running() {
    let (addr, asked) = fake_host().await;
    asked.lock().expect("lock").seats = vec![listed("seat_7", "running")];
    let mut session = Session::start(addr, Some("seat_1"));

    session.call(1, "seat_windows", json!({})).await;
    let asked = asked.lock().expect("lock");
    assert_eq!(asked.uris, ["/v1/seats/seat_1/actions"]);
}

#[tokio::test]
async fn the_hosts_errors_are_tool_errors_the_agent_can_read() {
    let (addr, _) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let refused = session
        .call(1, "seat_key", json!({ "chord": "Enter" }))
        .await;
    assert_eq!(refused["result"]["isError"], true);
    assert_eq!(
        refused["result"]["content"][0]["text"],
        "A person drives this seat. (seat_in_human_mode, HTTP 409)"
    );

    let unreachable = {
        let closed = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let addr = closed.local_addr().expect("address");
        drop(closed);
        let mut session = Session::start(addr, Some("seat_1"));
        session.call(2, "seat_windows", json!({})).await
    };
    assert_eq!(unreachable["result"]["isError"], true);
    let text = unreachable["result"]["content"][0]["text"]
        .as_str()
        .expect("text");
    assert!(text.starts_with("couldn't reach the host"), "{text}");
}

#[tokio::test]
async fn a_secret_reaches_the_seat() {
    let (addr, asked) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let typed = session
        .call(1, "seat_type_secret", json!({ "secret": "hunter2" }))
        .await;
    assert!(typed["result"].is_object(), "{typed}");
    assert_eq!(
        asked.lock().expect("lock").actions,
        [(
            "seat_1".to_owned(),
            json!({ "type": "type_secret", "secret": "hunter2" })
        )]
    );
}

#[tokio::test]
async fn files_go_in_and_come_out_as_base64_under_escaped_paths() {
    let (addr, asked) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));
    let data = b"a,b\n1,2\n";

    let put = session
        .call(
            1,
            "seat_file_put",
            json!({ "path": "reports/q1 #2.csv", "data": STANDARD.encode(data) }),
        )
        .await;
    let written: Value =
        serde_json::from_str(put["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("JSON");
    assert_eq!(written, json!({ "path": "reports/q1 #2.csv", "bytes": 8 }));

    let got = session
        .call(2, "seat_file_get", json!({ "path": "reports/q1 #2.csv" }))
        .await;
    let read: Value =
        serde_json::from_str(got["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("JSON");
    assert_eq!(read, json!({ "bytes": 8, "data": STANDARD.encode(data) }));

    let missing = session
        .call(3, "seat_file_get", json!({ "path": "nope.txt" }))
        .await;
    assert_eq!(missing["result"]["isError"], true);

    let escaping = session
        .call(4, "seat_file_get", json!({ "path": "../etc/passwd" }))
        .await;
    assert_eq!(escaping["error"]["code"], -32_602);

    assert_eq!(
        asked.lock().expect("lock").uris,
        [
            "/v1/seats/seat_1/files/reports/q1%20%232.csv",
            "/v1/seats/seat_1/files/reports/q1%20%232.csv",
            "/v1/seats/seat_1/files/nope.txt",
        ]
    );
}

#[tokio::test]
async fn a_call_in_flight_doesnt_hold_up_other_requests() {
    // A host that takes connections and never answers holds the call.
    let silent = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let mut session = Session::start(silent.local_addr().expect("address"), Some("seat_1"));
    let held = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "seat_wait", "arguments": { "ms": 10_000 } }
    });
    session.send(&held.to_string()).await;

    let pong = session.request(2, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
}

#[tokio::test]
async fn a_line_over_the_limit_is_refused_and_the_next_one_served() {
    let (addr, _) = fake_host().await;
    let mut session = Session::start(addr, Some("seat_1"));

    let long = vec![b'x'; MAX_LINE_LEN + 1];
    let writer = async {
        session.input.write_all(&long).await.expect("sends");
        session.input.write_all(b"\n").await.expect("sends");
    };
    let reader = async { session.output.next_line().await };
    let ((), refused) = tokio::join!(writer, reader);
    let refused: Value =
        serde_json::from_str(&refused.expect("reads").expect("an answer")).expect("JSON");
    assert_eq!(refused["error"]["code"], -32_700);

    let pong = session.request(1, "ping", json!({})).await;
    assert_eq!(pong["result"], json!({}));
}

/// Reads `stream` until its other end closes it.
async fn closes(mut stream: TcpStream) {
    let mut buffer = [0; 4096];
    loop {
        let read = timeout(Duration::from_secs(5), stream.read(&mut buffer))
            .await
            .expect("closed in time");
        if matches!(read, Ok(0) | Err(_)) {
            return;
        }
    }
}

#[tokio::test]
async fn calls_in_flight_are_bounded_and_stop_with_the_server() {
    // A host that takes each connection and holds it, never answering.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("address");
    let (taken, mut held) = mpsc::unbounded_channel::<TcpStream>();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if taken.send(stream).is_err() {
                return;
            }
        }
    });
    let mut session = Session::start(addr, Some("seat_1"));
    for id in 0..MAX_IN_FLIGHT_CALLS + 8 {
        let call = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "seat_wait", "arguments": { "ms": 10_000 } }
        });
        session.send(&call.to_string()).await;
    }
    session
        .send(r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#)
        .await;

    // Only so many calls reach the host, and the server reads nothing past
    // them, not even the ping, until one answers.
    let mut streams = Vec::new();
    for _ in 0..MAX_IN_FLIGHT_CALLS {
        let stream = timeout(Duration::from_secs(5), held.recv())
            .await
            .expect("in time")
            .expect("a connection");
        streams.push(stream);
    }
    let settle = Duration::from_millis(300);
    assert!(
        timeout(settle, held.recv()).await.is_err(),
        "one call too many"
    );
    assert!(
        timeout(settle, session.output.next_line()).await.is_err(),
        "an answer while every call is held"
    );

    // The client stops reading, then a call ends: its answer can't be
    // written, so the server stops, and with it every call still running.
    let Session {
        input,
        output,
        task,
    } = session;
    drop(output);
    drop(streams.pop());
    let served = timeout(Duration::from_secs(5), task)
        .await
        .expect("the server stops")
        .expect("joins");
    assert_eq!(
        served.expect_err("the writer failed").kind(),
        io::ErrorKind::BrokenPipe
    );
    while let Ok(stream) = held.try_recv() {
        streams.push(stream);
    }
    for stream in streams {
        closes(stream).await;
    }
    drop(input);
}
