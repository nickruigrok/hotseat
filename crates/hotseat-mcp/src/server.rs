//! An MCP server over newline-delimited JSON-RPC 2.0, as the stdio
//! transport has it: one message per line, answers in any order.

use std::io;
use std::sync::Arc;

use hotseat_proto::SeatId;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::client::HostClient;
use crate::tools::{self, TOOLS};

/// The longest message read, in bytes; a longer line is refused and
/// skipped.
pub const MAX_LINE_LEN: usize = 16 * 1024 * 1024;
/// [`MAX_LINE_LEN`] and its newline.
const LINE_READ_LIMIT: u64 = 16 * 1024 * 1024 + 1;

/// The MCP revisions served, newest first. Each has the text and image
/// results and `isError` the tools answer with.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32_700;
const INVALID_REQUEST: i64 = -32_600;
const METHOD_NOT_FOUND: i64 = -32_601;
const INVALID_PARAMS: i64 = -32_602;
const INTERNAL_ERROR: i64 = -32_603;

/// How many answers wait for the writer before readers wait too.
const ANSWER_QUEUE: usize = 64;

/// The most tool calls that run at once. Past it, the server reads no
/// more messages until a call has answered, so a client sending calls
/// faster than the host answers is held back instead of piling up tasks.
pub const MAX_IN_FLIGHT_CALLS: usize = 64;

/// What the server tells clients about its tools.
const INSTRUCTIONS: &str = "Each tool drives one Seat, a desktop a person can take over: the \
    one seatId names, else the server's, else the only one running; seat_list lists them. Read \
    seat_a11y_tree and click its refs where you can, and seat_screenshot where you can't. Input \
    tools fail with seat_in_human_mode while a person drives; ask for one with \
    seat_request_human.";

/// The MCP server for one host, acting on `seat` unless a call names
/// another, and on the only Seat running when neither names one.
#[derive(Debug)]
pub struct Server {
    client: HostClient,
    seat: Option<SeatId>,
}

impl Server {
    /// A server sending its tools' actions through `client`, to `seat`
    /// when a call names no Seat.
    #[must_use]
    pub const fn new(client: HostClient, seat: Option<SeatId>) -> Self {
        Self { client, seat }
    }
}

/// Serves MCP on `reader` and `writer` until `reader` ends and every call
/// is answered. Tool calls run concurrently, at most
/// [`MAX_IN_FLIGHT_CALLS`] at once, so a wait doesn't hold up a ping.
/// Nothing a call carries is logged, and no call outlives the server: when
/// reading or writing fails, the calls still running are stopped.
///
/// # Errors
///
/// Reading or writing failed.
pub async fn serve<R, W>(server: Server, mut reader: R, mut writer: W) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let server = Arc::new(server);
    let (answers, mut queued) = mpsc::channel::<Value>(ANSWER_QUEUE);
    let mut calls = Calls::new();
    let running = &mut calls;
    let read = async move {
        let mut line = Vec::new();
        loop {
            match read_line(&mut reader, &mut line).await? {
                Line::End => {
                    running.finish().await;
                    return Ok::<_, io::Error>(());
                }
                Line::TooLong => {
                    let refused = error(
                        &Value::Null,
                        PARSE_ERROR,
                        &format!("a message is at most {MAX_LINE_LEN} bytes"),
                    );
                    let _ = answers.send(refused).await;
                }
                Line::Read => {
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    match serde_json::from_slice::<Value>(&line) {
                        Ok(message) => dispatch(&server, message, &answers, running).await,
                        Err(parse) => {
                            let refused = error(&Value::Null, PARSE_ERROR, &parse.to_string());
                            let _ = answers.send(refused).await;
                        }
                    }
                }
            }
        }
    };
    let write = async move {
        while let Some(answer) = queued.recv().await {
            let mut bytes = answer.to_string().into_bytes();
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            writer.flush().await?;
        }
        Ok::<_, io::Error>(())
    };
    let outcome = tokio::try_join!(read, write).map(|_| ());
    calls.running.shutdown().await;
    outcome
}

/// The tool calls running, each holding one of [`MAX_IN_FLIGHT_CALLS`]
/// permits until it has answered.
struct Calls {
    running: JoinSet<()>,
    permits: Arc<Semaphore>,
}

impl Calls {
    fn new() -> Self {
        Self {
            running: JoinSet::new(),
            permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT_CALLS)),
        }
    }

    /// Runs `call` and answers request `id` with its result, once a
    /// permit is free. Waiting for one stops the reader.
    async fn start(
        &mut self,
        server: &Arc<Server>,
        id: Value,
        call: tools::Call,
        answers: &mpsc::Sender<Value>,
    ) {
        let Ok(permit) = Arc::clone(&self.permits).acquire_owned().await else {
            // The semaphore is never closed; answer rather than drop the
            // request should that ever change.
            let refused = error(&id, INTERNAL_ERROR, "the server is stopping");
            let _ = answers.send(refused).await;
            return;
        };
        // Forget the calls that ended, so the set holds only those running.
        while self.running.try_join_next().is_some() {}
        let server = Arc::clone(server);
        let answers = answers.clone();
        self.running.spawn(async move {
            let result = tools::run(&server.client, call).await;
            let _ = answers.send(success(id, result)).await;
            // Held until the answer is queued, so unwritten answers are
            // bounded too.
            drop(permit);
        });
    }

    /// Waits for every call to answer.
    async fn finish(&mut self) {
        while self.running.join_next().await.is_some() {}
    }
}

/// What [`read_line`] read.
enum Line {
    /// A line, in the buffer.
    Read,
    /// A line over [`MAX_LINE_LEN`], skipped.
    TooLong,
    /// The end of the input.
    End,
}

/// Reads one line into `line`, at most [`MAX_LINE_LEN`] bytes and its
/// newline; skips the rest of a longer one.
async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> io::Result<Line> {
    line.clear();
    let read = (&mut *reader)
        .take(LINE_READ_LIMIT)
        .read_until(b'\n', line)
        .await?;
    if read == 0 {
        return Ok(Line::End);
    }
    if line.ends_with(b"\n") || line.len() <= MAX_LINE_LEN {
        return Ok(Line::Read);
    }
    loop {
        let buffered = reader.fill_buf().await?;
        if buffered.is_empty() {
            return Ok(Line::TooLong);
        }
        let newline = buffered.iter().position(|&byte| byte == b'\n');
        let used = newline.map_or(buffered.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(Line::TooLong);
        }
    }
}

/// Answers one message, at once or, for a tool call, once it has run.
/// Notifications get no answer; anything else that isn't a valid request
/// gets `Invalid Request`, with its id when it has a valid one.
async fn dispatch(
    server: &Arc<Server>,
    message: Value,
    answers: &mpsc::Sender<Value>,
    calls: &mut Calls,
) {
    let Value::Object(mut message) = message else {
        let refused = error(&Value::Null, INVALID_REQUEST, "a message is a JSON object");
        let _ = answers.send(refused).await;
        return;
    };
    // JSON-RPC 2.0, section 4: an id is a string, a number or null.
    let id = match message.remove("id") {
        None => None,
        Some(id @ (Value::String(_) | Value::Number(_) | Value::Null)) => Some(id),
        Some(_) => {
            let refused = error(
                &Value::Null,
                INVALID_REQUEST,
                "an id is a string, a number or null",
            );
            let _ = answers.send(refused).await;
            return;
        }
    };
    let method = match (message.remove("jsonrpc"), message.remove("method")) {
        (Some(version), Some(Value::String(method))) if version == "2.0" => method,
        _ => {
            let refused = error(
                id.as_ref().unwrap_or(&Value::Null),
                INVALID_REQUEST,
                "a request is JSON-RPC 2.0 with a method",
            );
            let _ = answers.send(refused).await;
            return;
        }
    };
    // A notification, such as `notifications/initialized`, is only heard.
    let Some(id) = id else {
        return;
    };
    let params = message.remove("params");
    let answer = match method.as_str() {
        "initialize" => success(id, initialize(params.as_ref())),
        "ping" => success(id, json!({})),
        "tools/list" => success(id, tools_list()),
        "tools/call" => match call(server, params) {
            Ok((tool, prepared)) => {
                tracing::debug!(tool, "tool call");
                calls.start(server, id, prepared, answers).await;
                return;
            }
            Err(message) => error(&id, INVALID_PARAMS, &message),
        },
        _ => error(&id, METHOD_NOT_FOUND, &format!("no method {method}")),
    };
    let _ = answers.send(answer).await;
}

/// The answer to `initialize`: the client's revision when served, else
/// the newest.
fn initialize(params: Option<&Value>) -> Value {
    let asked = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = asked
        .and_then(|asked| {
            PROTOCOL_VERSIONS
                .into_iter()
                .find(|served| *served == asked)
        })
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "hotseat", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS
    })
}

fn tools_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": (tool.input_schema)()
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// The tool a `tools/call` names, and its checked call.
fn call(server: &Server, params: Option<Value>) -> Result<(&'static str, tools::Call), String> {
    let Some(Value::Object(mut params)) = params else {
        return Err("tools/call takes { name, arguments }".to_owned());
    };
    let Some(Value::String(name)) = params.remove("name") else {
        return Err("name the tool".to_owned());
    };
    let tool = tools::find(&name).ok_or_else(|| format!("no tool {name}"))?;
    let arguments = match params.remove("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments)) => arguments,
        Some(_) => return Err("a tool's arguments are a JSON object".to_owned()),
    };
    let prepared = tools::prepare(tool, arguments, server.seat.as_ref())?;
    Ok((tool.name, prepared))
}

fn success(id: Value, result: Value) -> Value {
    Value::Object(Map::from_iter([
        ("jsonrpc".to_owned(), Value::from("2.0")),
        ("id".to_owned(), id),
        ("result".to_owned(), result),
    ]))
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_limit_is_the_longest_message_and_its_newline() {
        assert_eq!(
            usize::try_from(LINE_READ_LIMIT).expect("fits"),
            MAX_LINE_LEN + 1
        );
    }

    #[test]
    fn initialize_agrees_on_a_served_revision_or_offers_the_newest() {
        let agreed = initialize(Some(&json!({ "protocolVersion": "2025-03-26" })));
        assert_eq!(agreed["protocolVersion"], "2025-03-26");
        let offered = initialize(Some(&json!({ "protocolVersion": "1999-01-01" })));
        assert_eq!(offered["protocolVersion"], PROTOCOL_VERSIONS[0]);
        assert_eq!(initialize(None)["serverInfo"]["name"], "hotseat");
    }
}
