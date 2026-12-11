//! The MCP tools: each runs one `ControlAction` on a Seat, or moves a
//! file in or out of it; `seat_list` lists the Seats. A call that names no
//! Seat acts on the server's, or else on the only one running. Input tools
//! are refused while a person drives.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use hotseat_proto::{ControlAction, MAX_FILE_BYTES, SeatId, SeatStatus, file_path_segments};
use hyper::Method;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::client::{Answer, Body, HostClient};

/// What a tool sends to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The action of this `type`.
    Action(&'static str),
    /// Writes a file.
    FilePut,
    /// Reads a file.
    FileGet,
    /// Lists the Seats.
    List,
}

/// One MCP tool.
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    /// The tool's stable name, `seat_` and the action.
    pub name: &'static str,
    /// What the tool does, as MCP clients show it.
    pub description: &'static str,
    /// The JSON Schema of its arguments.
    pub input_schema: fn() -> Value,
    kind: Kind,
}

/// The arguments' schema: `properties` and an optional `seatId`, nothing
/// else.
fn arguments(mut properties: Map<String, Value>, required: &[&str]) -> Value {
    properties.insert(
        "seatId".to_owned(),
        json!({
            "type": "string",
            "description": "The Seat to act on, as seat_list lists it; by default the one the server was started with, or else the only one running."
        }),
    );
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// `properties` as a JSON object's map.
fn props(properties: Value) -> Map<String, Value> {
    match properties {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A pixel coordinate on the Seat's screen.
fn coordinate(description: &str) -> Value {
    json!({ "type": "integer", "minimum": 0, "maximum": 65535, "description": description })
}

/// A point on the Seat's screen.
fn point(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "x": coordinate("From the left edge, in CSS pixels."),
            "y": coordinate("From the top edge, in CSS pixels.")
        },
        "required": ["x", "y"],
        "additionalProperties": false
    })
}

/// `properties` with the optional window guard.
fn guarded(properties: Value) -> Map<String, Value> {
    let mut properties = props(properties);
    properties.insert(
        "expectedWindowId".to_owned(),
        json!({
            "type": "string",
            "description": "The window that must have focus, as seat_windows lists it. When another window has focus the tool fails with window_focus_mismatch and sends no input."
        }),
    );
    properties
}

/// Every tool, in the order clients list them.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "seat_list",
        description: "List the host's Seats, each with its id, status and mode.",
        input_schema: || json!({ "type": "object", "properties": {}, "required": [], "additionalProperties": false }),
        kind: Kind::List,
    },
    Tool {
        name: "seat_screenshot",
        description: "Capture the Seat's screen as an image.",
        input_schema: || arguments(Map::new(), &[]),
        kind: Kind::Action("screenshot"),
    },
    Tool {
        name: "seat_click",
        description: "Click an element by its ref from the last seat_a11y_tree, or a point on the \
                      Seat's screen. Give ref, or x and y.",
        input_schema: || {
            arguments(
                guarded(json!({
                    "ref": { "type": "string", "description": "An element's ref, such as e14, from the last seat_a11y_tree." },
                    "x": coordinate("From the left edge, in CSS pixels."),
                    "y": coordinate("From the top edge, in CSS pixels."),
                    "button": { "type": "string", "enum": ["left", "middle", "right"], "description": "left by default." },
                    "clicks": { "type": "integer", "enum": [1, 2], "description": "2 double-clicks; 1 by default." }
                })),
                &[],
            )
        },
        kind: Kind::Action("click"),
    },
    Tool {
        name: "seat_move",
        description: "Move the pointer to a point on the Seat's screen.",
        input_schema: || {
            arguments(
                props(json!({
                    "x": coordinate("From the left edge, in CSS pixels."),
                    "y": coordinate("From the top edge, in CSS pixels.")
                })),
                &["x", "y"],
            )
        },
        kind: Kind::Action("move"),
    },
    Tool {
        name: "seat_drag",
        description: "Press at one point and release at another.",
        input_schema: || {
            arguments(
                guarded(json!({
                    "from": point("Where the drag starts."),
                    "to": point("Where it ends.")
                })),
                &["from", "to"],
            )
        },
        kind: Kind::Action("drag"),
    },
    Tool {
        name: "seat_scroll",
        description: "Scroll at a point on the Seat's screen.",
        input_schema: || {
            arguments(
                guarded(json!({
                    "x": coordinate("From the left edge, in CSS pixels."),
                    "y": coordinate("From the top edge, in CSS pixels."),
                    "dx": { "type": "integer", "description": "Horizontal distance in pixels; positive scrolls right." },
                    "dy": { "type": "integer", "description": "Vertical distance in pixels; positive scrolls down." }
                })),
                &["x", "y", "dx", "dy"],
            )
        },
        kind: Kind::Action("scroll"),
    },
    Tool {
        name: "seat_type",
        description: "Type text into the focused window.",
        input_schema: || {
            arguments(
                guarded(
                    json!({ "text": { "type": "string", "description": "The text, as typed." } }),
                ),
                &["text"],
            )
        },
        kind: Kind::Action("type"),
    },
    Tool {
        name: "seat_type_secret",
        description: "Type a secret, such as a password, into the focused window. It is never \
                      logged, and the Seat's events show it as [REDACTED].",
        input_schema: || {
            arguments(
                guarded(json!({ "secret": { "type": "string", "description": "The secret." } })),
                &["secret"],
            )
        },
        kind: Kind::Action("type_secret"),
    },
    Tool {
        name: "seat_key",
        description: "Press a key chord, such as Ctrl+C, Alt+Tab or Enter.",
        input_schema: || {
            arguments(
                guarded(
                    json!({ "chord": { "type": "string", "description": "Keys joined by +, such as Ctrl+Shift+T." } }),
                ),
                &["chord"],
            )
        },
        kind: Kind::Action("key"),
    },
    Tool {
        name: "seat_wait",
        description: "Wait on the Seat, such as for a page to load, then answer.",
        input_schema: || {
            arguments(
                props(json!({
                    "ms": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "How long, in milliseconds." }
                })),
                &["ms"],
            )
        },
        kind: Kind::Action("wait"),
    },
    Tool {
        name: "seat_a11y_tree",
        description: "Read a window's accessibility tree, the focused one by default. Each read \
                      numbers its elements afresh (e1, e2, ...) for seat_click.",
        input_schema: || {
            arguments(
                props(json!({
                    "windowId": { "type": "string", "description": "The window, as seat_windows lists it." },
                    "maxDepth": { "type": "integer", "minimum": 1, "maximum": 32, "description": "How many levels to read; 12 by default." },
                    "roles": { "type": "array", "items": { "type": "string" }, "description": "Only elements of these roles, such as button or link." }
                })),
                &[],
            )
        },
        kind: Kind::Action("a11y_tree"),
    },
    Tool {
        name: "seat_cdp",
        description: "Run one Chrome DevTools Protocol command in the Seat's browser, such as \
                      Runtime.evaluate, and answer its result.",
        input_schema: || {
            arguments(
                props(json!({
                    "method": { "type": "string", "description": "The method, such as Page.navigate." },
                    "params": { "type": "object", "description": "Its parameters." },
                    "target": { "type": "string", "description": "The target to run it in; the first page by default." }
                })),
                &["method"],
            )
        },
        kind: Kind::Action("cdp"),
    },
    Tool {
        name: "seat_windows",
        description: "List the Seat's open windows.",
        input_schema: || arguments(Map::new(), &[]),
        kind: Kind::Action("windows"),
    },
    Tool {
        name: "seat_focus_window",
        description: "Bring a window to the front and focus it.",
        input_schema: || {
            arguments(
                props(
                    json!({ "windowId": { "type": "string", "description": "The window, as seat_windows lists it." } }),
                ),
                &["windowId"],
            )
        },
        kind: Kind::Action("focus_window"),
    },
    Tool {
        name: "seat_launch",
        description: "Open a page in the Seat's browser, or run a program with its arguments, \
                      without a shell. Give url, or program and args.",
        input_schema: || {
            arguments(
                props(json!({
                    "url": { "type": "string", "description": "The page to open; the browser alone without one." },
                    "program": { "type": "string", "description": "The program to run, such as gedit." },
                    "args": { "type": "array", "items": { "type": "string" }, "description": "The program's arguments." }
                })),
                &[],
            )
        },
        kind: Kind::Action("launch"),
    },
    Tool {
        name: "seat_clipboard_get",
        description: "Read the Seat's clipboard text.",
        input_schema: || arguments(Map::new(), &[]),
        kind: Kind::Action("clipboard_get"),
    },
    Tool {
        name: "seat_clipboard_set",
        description: "Replace the Seat's clipboard text.",
        input_schema: || {
            arguments(
                props(json!({ "text": { "type": "string", "description": "The new text." } })),
                &["text"],
            )
        },
        kind: Kind::Action("clipboard_set"),
    },
    Tool {
        name: "seat_file_put",
        description: "Write a file into the Seat user's home, such as Documents/report.pdf. Hidden files and folders (a name starting with a dot) can't be reached.",
        input_schema: || {
            arguments(
                props(json!({
                    "path": { "type": "string", "description": "A relative path, such as reports/q1.csv." },
                    "data": { "type": "string", "contentEncoding": "base64", "description": "The file's bytes, base64, at most 8 MiB." }
                })),
                &["path", "data"],
            )
        },
        kind: Kind::FilePut,
    },
    Tool {
        name: "seat_file_get",
        description: "Read a file from the Seat user's home, such as Desktop/logo.png, as base64. Hidden files and folders can't be reached.",
        input_schema: || {
            arguments(
                props(
                    json!({ "path": { "type": "string", "description": "A relative path, such as reports/q1.csv." } }),
                ),
                &["path"],
            )
        },
        kind: Kind::FileGet,
    },
    Tool {
        name: "seat_request_human",
        description: "Hand the Seat to a person, with the reason they should take over.",
        input_schema: || {
            arguments(
                props(
                    json!({ "reason": { "type": "string", "description": "Why, shown to the person." } }),
                ),
                &["reason"],
            )
        },
        kind: Kind::Action("request_human"),
    },
];

/// The tool named `name`.
#[must_use]
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// A tool call, checked and ready to send.
#[derive(Debug)]
pub(crate) struct Call {
    /// The Seat it acts on, or `None` for the only one running.
    seat: Option<SeatId>,
    request: Request,
}

/// What a call asks of the host.
#[derive(Debug)]
enum Request {
    Action(ControlAction),
    FilePut { path: String, data: Bytes },
    FileGet { path: String },
    List,
}

/// Checks `arguments` for `tool`, on its `seatId`, else `default_seat`,
/// else the only Seat running when it runs.
///
/// The message of a refused secret never repeats what was given.
pub(crate) fn prepare(
    tool: &Tool,
    mut arguments: Map<String, Value>,
    default_seat: Option<&SeatId>,
) -> Result<Call, String> {
    // seat_list acts on no Seat, and takes no seatId.
    let seat = match (tool.kind, arguments.remove("seatId")) {
        (Kind::List, None) => None,
        (Kind::List, Some(_)) => return Err("unknown argument seatId".to_owned()),
        (_, Some(Value::String(id))) => Some(
            id.parse::<SeatId>()
                .map_err(|error| format!("seatId: {error}"))?,
        ),
        (_, Some(_)) => return Err("seatId must be a string".to_owned()),
        (_, None) => default_seat.cloned(),
    };
    let request = match tool.kind {
        Kind::Action(kind) => {
            arguments.insert("type".to_owned(), Value::from(kind));
            let action = serde_json::from_value::<ControlAction>(Value::Object(arguments))
                .map_err(|error| {
                    if matches!(tool.kind, Kind::Action("type_secret")) {
                        format!(
                            "{}: give secret as a string, and expectedWindowId if a window must \
                             have focus",
                            tool.name
                        )
                    } else {
                        format!("{}: {error}", tool.name)
                    }
                })?;
            Request::Action(action)
        }
        Kind::FilePut => {
            let path = file_path(&mut arguments)?;
            let data = match arguments.remove("data") {
                Some(Value::String(data)) => STANDARD
                    .decode(data)
                    .map_err(|error| format!("data isn't base64: {error}"))?,
                _ => return Err("give data as a base64 string".to_owned()),
            };
            if data.len() > MAX_FILE_BYTES {
                return Err(format!("a file is at most {MAX_FILE_BYTES} bytes"));
            }
            no_more(&arguments)?;
            Request::FilePut {
                path,
                data: Bytes::from(data),
            }
        }
        Kind::FileGet => {
            let path = file_path(&mut arguments)?;
            no_more(&arguments)?;
            Request::FileGet { path }
        }
        Kind::List => {
            no_more(&arguments)?;
            Request::List
        }
    };
    Ok(Call { seat, request })
}

/// The `path` argument: a relative file path, each segment escaped for a
/// URL.
fn file_path(arguments: &mut Map<String, Value>) -> Result<String, String> {
    let Some(Value::String(path)) = arguments.remove("path") else {
        return Err("give path as a string".to_owned());
    };
    let segments = file_path_segments(&path).map_err(|error| error.to_string())?;
    Ok(segments
        .iter()
        .map(|segment| percent_encode(segment))
        .collect::<Vec<_>>()
        .join("/"))
}

/// Refuses arguments the tool doesn't take.
fn no_more(arguments: &Map<String, Value>) -> Result<(), String> {
    match arguments.keys().next() {
        Some(unknown) => Err(format!("unknown argument {unknown}")),
        None => Ok(()),
    }
}

/// `segment` with every byte but the unreserved ones of RFC 3986
/// percent-encoded.
fn percent_encode(segment: &str) -> String {
    use std::fmt::Write as _;

    segment.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    })
}

/// Runs `call` on the host: an MCP tool result, `isError` for the host's
/// error answers, for a host that doesn't answer, and for a call that
/// names no Seat when not exactly one runs.
pub(crate) async fn run(client: &HostClient, call: Call) -> Value {
    let Call { seat, request } = call;
    let seats = match (&request, seat) {
        (Request::List, _) => "/v1/seats".to_owned(),
        (_, Some(seat)) => format!("/v1/seats/{seat}"),
        (_, None) => match sole_running(client).await {
            Ok(seat) => format!("/v1/seats/{seat}"),
            Err(message) => return error_result(&message),
        },
    };
    let (method, path, body, is_file) = match request {
        Request::List => (Method::GET, seats, Body::Empty, false),
        Request::Action(action) => match serde_json::to_value(&action) {
            Ok(body) => (
                Method::POST,
                format!("{seats}/actions"),
                Body::Json(body),
                false,
            ),
            Err(error) => return error_result(&error.to_string()),
        },
        Request::FilePut { path, data } => (
            Method::PUT,
            format!("{seats}/files/{path}"),
            Body::Bytes(data),
            false,
        ),
        Request::FileGet { path } => (
            Method::GET,
            format!("{seats}/files/{path}"),
            Body::Empty,
            true,
        ),
    };
    let answer = client.send(method, &path, body).await;
    match answer {
        Ok(answer) if answer.status.is_success() && is_file => file_result(&answer),
        Ok(answer) if answer.status.is_success() => success_result(&answer),
        Ok(answer) => error_result(&api_error(&answer)),
        Err(error) => error_result(&error.to_string()),
    }
}

/// What a call that names no Seat reads of each Seat the host lists.
#[derive(Deserialize)]
struct ListedSeat {
    id: SeatId,
    status: SeatStatus,
}

/// The only running Seat, for a call that names none: starting, paused
/// and stopped Seats don't count.
async fn sole_running(client: &HostClient) -> Result<SeatId, String> {
    let answer = client
        .send(Method::GET, "/v1/seats", Body::Empty)
        .await
        .map_err(|error| error.to_string())?;
    if !answer.status.is_success() {
        return Err(api_error(&answer));
    }
    let seats: Vec<ListedSeat> = serde_json::from_slice(&answer.body)
        .map_err(|error| format!("the host's list of Seats isn't one: {error}"))?;
    let running: Vec<SeatId> = seats
        .into_iter()
        .filter(|seat| seat.status == SeatStatus::Running)
        .map(|seat| seat.id)
        .collect();
    match running.as_slice() {
        [seat] => Ok(seat.clone()),
        [] => Err(
            "no Seat is running: start one with `hotseat up`, or name one with seatId".to_owned(),
        ),
        many => {
            let ids: Vec<String> = many.iter().map(ToString::to_string).collect();
            Err(format!(
                "{} Seats are running ({}): name one with seatId",
                many.len(),
                ids.join(", ")
            ))
        }
    }
}

/// A screenshot as an image; any other answer as its JSON text.
fn success_result(answer: &Answer) -> Value {
    let mime = answer
        .content_type
        .as_deref()
        .and_then(|content_type| content_type.split(';').next())
        .map(str::trim);
    match mime {
        Some(mime @ ("image/png" | "image/webp" | "image/jpeg")) => json!({
            "content": [{ "type": "image", "data": STANDARD.encode(&answer.body), "mimeType": mime }]
        }),
        _ => text_result(&String::from_utf8_lossy(&answer.body)),
    }
}

/// A file's bytes, base64, with their count.
fn file_result(answer: &Answer) -> Value {
    let file = json!({ "bytes": answer.body.len(), "data": STANDARD.encode(&answer.body) });
    text_result(&file.to_string())
}

fn text_result(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn error_result(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

/// The host's `{ "error": { "code", "message" } }`, or the status alone.
fn api_error(answer: &Answer) -> String {
    let envelope: Value = serde_json::from_slice(&answer.body).unwrap_or(Value::Null);
    let field = |name: &str| envelope["error"][name].as_str().map(str::to_owned);
    let code = field("code").unwrap_or_else(|| "http_error".to_owned());
    let message = field("message").unwrap_or_else(|| answer.status.to_string());
    format!("{message} ({code}, HTTP {})", answer.status.as_u16())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn seat() -> SeatId {
        "seat_1".parse().expect("id")
    }

    fn args(value: Value) -> Map<String, Value> {
        props(value)
    }

    #[test]
    fn tool_names_are_unique_snake_case_and_seat_prefixed() {
        let mut seen = HashSet::new();
        for tool in TOOLS {
            assert!(seen.insert(tool.name), "duplicate {}", tool.name);
            assert!(tool.name.starts_with("seat_"), "{}", tool.name);
            assert!(
                tool.name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
                "{}",
                tool.name
            );
            assert!(tool.description.ends_with('.'), "{}", tool.name);
        }
        assert_eq!(TOOLS.len(), 20);
    }

    #[test]
    fn every_schema_is_a_closed_object_naming_its_required_properties() {
        for tool in TOOLS {
            let schema = (tool.input_schema)();
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
            let names_seat = schema["properties"]["seatId"].is_object();
            assert_eq!(names_seat, tool.kind != Kind::List, "{}", tool.name);
            for required in schema["required"].as_array().expect("required") {
                let name = required.as_str().expect("name");
                assert!(
                    schema["properties"][name].is_object(),
                    "{}: {name}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn a_call_runs_on_its_seat_the_default_or_the_only_one_running() {
        let tool = find("seat_windows").expect("tool");
        let other: SeatId = "seat_2".parse().expect("id");
        let Ok(Call {
            seat: chosen,
            request: Request::Action(action),
        }) = prepare(tool, args(json!({ "seatId": "seat_2" })), Some(&seat()))
        else {
            panic!("prepared");
        };
        assert_eq!((chosen, action), (Some(other), ControlAction::Windows));
        let chosen = prepare(tool, Map::new(), Some(&seat())).expect("prepared");
        assert_eq!(chosen.seat, Some(seat()));
        // Neither: the Seat running when it runs.
        let chosen = prepare(tool, Map::new(), None).expect("prepared");
        assert_eq!(chosen.seat, None);
        assert!(prepare(tool, args(json!({ "seatId": "../x" })), None).is_err());
    }

    #[test]
    fn seat_list_takes_no_arguments() {
        let list = find("seat_list").expect("tool");
        let listed = prepare(list, Map::new(), Some(&seat())).expect("prepared");
        assert!(matches!(listed.request, Request::List));
        assert_eq!(listed.seat, None);
        assert!(prepare(list, args(json!({ "seatId": "seat_1" })), None).is_err());
    }

    #[test]
    fn arguments_are_checked_as_the_host_checks_them() {
        let wait = find("seat_wait").expect("tool");
        assert!(prepare(wait, args(json!({ "ms": 10_000 })), Some(&seat())).is_ok());
        assert!(prepare(wait, args(json!({ "ms": 10_001 })), Some(&seat())).is_err());
        let click = find("seat_click").expect("tool");
        assert!(
            prepare(
                click,
                args(json!({ "ref": "e1", "clicks": 2 })),
                Some(&seat())
            )
            .is_ok()
        );
        assert!(
            prepare(
                click,
                args(json!({ "x": 1, "y": 2, "clicks": 3 })),
                Some(&seat())
            )
            .is_err()
        );
        assert!(
            prepare(
                click,
                args(json!({ "x": 1, "y": 2, "extra": 1 })),
                Some(&seat())
            )
            .is_err()
        );
    }

    #[test]
    fn a_refused_secret_is_never_repeated() {
        let tool = find("seat_type_secret").expect("tool");
        let refused =
            prepare(tool, args(json!({ "secret": 482_913 })), Some(&seat())).expect_err("refused");
        assert!(!refused.contains("482913"), "{refused}");
    }

    #[test]
    fn file_paths_are_checked_and_escaped_per_segment() {
        let get = find("seat_file_get").expect("tool");
        let Ok(Call {
            request: Request::FileGet { path },
            ..
        }) = prepare(
            get,
            args(json!({ "path": "reports/q1 #2.csv" })),
            Some(&seat()),
        )
        else {
            panic!("prepared");
        };
        assert_eq!(path, "reports/q1%20%232.csv");
        for path in ["/etc/passwd", "../x", "a//b", ""] {
            assert!(
                prepare(get, args(json!({ "path": path })), Some(&seat())).is_err(),
                "{path}"
            );
        }
        let put = find("seat_file_put").expect("tool");
        assert!(
            prepare(
                put,
                args(json!({ "path": "a", "data": "!!" })),
                Some(&seat())
            )
            .is_err()
        );
        assert!(
            prepare(
                put,
                args(json!({ "path": "a", "data": "", "mode": 1 })),
                Some(&seat())
            )
            .is_err()
        );
    }

    #[test]
    fn segments_keep_only_unreserved_bytes() {
        assert_eq!(percent_encode("a-Z_0.~"), "a-Z_0.~");
        assert_eq!(percent_encode("é %/?"), "%C3%A9%20%25%2F%3F");
    }
}
