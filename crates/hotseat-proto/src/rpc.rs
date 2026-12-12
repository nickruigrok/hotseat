//! The one connection between the host and the guest inside a Seat, over
//! vsock or a Unix socket.
//!
//! Every message is `[u8 channel][u32 payload length][payload]`, the length
//! big-endian:
//!
//! - [`CHANNEL_STREAM`]: one [`StreamFrame`], byte for byte as the live
//!   stream carries it, so tiles, video and audio cross without JSON or
//!   base64.
//! - [`CHANNEL_CONTROL`]: one JSON control message.
//!
//! Decoding never panics and never allocates more than the message holds:
//! a payload over [`MAX_MESSAGE_LEN`] is refused from its header alone.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::frame::{MAX_PAYLOAD_LEN, ProtocolError, StreamFrame};
use crate::seat::{
    A11yTree, CdpTarget, ControlAction, SeatEvent, SeatMode, SeatSpec, UpdateSeatSpec, Viewport,
    WindowInfo,
};

/// The channel of a message holding one stream frame.
pub const CHANNEL_STREAM: u8 = 0x01;
/// The channel of a message holding one JSON control message.
pub const CHANNEL_CONTROL: u8 = 0x02;

const HEADER_LEN: usize = 5;

/// The largest payload a message may carry: a stream frame of
/// [`MAX_PAYLOAD_LEN`] with its own header.
pub const MAX_MESSAGE_LEN: usize = MAX_PAYLOAD_LEN + HEADER_LEN;

/// The largest Chrome `DevTools` Protocol message either way through a CDP
/// session: 4 MiB, which stays inside [`MAX_MESSAGE_LEN`] once escaped as a
/// JSON string.
pub const MAX_CDP_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// The most CDP sessions one Seat holds open at once.
pub const MAX_CDP_SESSIONS: usize = 16;
/// The most bytes of CDP messages the host, and the guest, each hold queued
/// across a Seat's sessions: four of the largest. A message past it closes
/// the session holding the most bytes, as one whose peer fell behind.
pub const MAX_CDP_QUEUED_BYTES: usize = 4 * MAX_CDP_MESSAGE_BYTES;

/// Why a message could not be encoded or decoded.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RpcError {
    /// The buffer ends before the message does; read more and try again.
    #[error("incomplete message: {needed} more bytes needed")]
    Incomplete {
        /// How many more bytes the message needs.
        needed: usize,
    },
    /// The channel byte names no channel.
    #[error("unknown channel {0:#04x}")]
    UnknownChannel(u8),
    /// The payload is larger than [`MAX_MESSAGE_LEN`].
    #[error("payload of {0} bytes exceeds the {MAX_MESSAGE_LEN}-byte limit")]
    PayloadTooLarge(usize),
    /// The stream frame is invalid, or doesn't fill the payload exactly.
    #[error("invalid stream frame: {0}")]
    Frame(ProtocolError),
    /// The control message is not valid JSON of its type.
    #[error("invalid control message: {0}")]
    Json(String),
}

/// A message from the host to the guest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HostMessage {
    /// A viewer's frame: `Input`, `Resize`, `Clipboard` or `Mode`.
    #[serde(skip)]
    Stream(StreamFrame),
    /// The Seat's settings, at boot and after a restore.
    ConfigureSeat {
        /// The settings.
        spec: SeatSpec,
    },
    /// A live settings update.
    UpdateSeat {
        /// What changed.
        update: UpdateSeatSpec,
    },
    /// Hand the Seat to someone else.
    SetMode {
        /// The new mode.
        mode: SeatMode,
        /// Who asked.
        actor_id: String,
        /// What the person left for the agent on hand back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// An agent action, answered by [`GuestMessage::ActionResult`] with the
    /// same `id`.
    Action {
        /// The host's id for the action.
        id: u64,
        /// What to do.
        action: ControlAction,
    },
    /// Shows the Seat's time in a time zone: the host's at boot, then the
    /// person's whose viewer says its own.
    SetTimeZone {
        /// Its IANA name, such as `Europe/Amsterdam`
        /// ([`crate::is_time_zone_name`]), or empty when unknown.
        name: String,
        /// Its offset from UTC now, in minutes east, when the sender knows
        /// it ([`crate::is_time_zone_offset`]): the Seat's time when it
        /// has no rules for `name`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset_minutes: Option<i16>,
    },
    /// Send the whole screen and the cursor again, for a viewer that joined
    /// the stream, or fell behind it, after the guest's first frames.
    Refresh,
    /// Whether anyone watches the stream: a viewer showing it, or the
    /// Seat's replay. Unwatched, the guest encodes no picture or sound,
    /// while screenshots and everything else work as before; watched
    /// again, it sends the whole screen. A guest the host hasn't told
    /// streams.
    SetWatched {
        /// Someone watches.
        watched: bool,
    },
    /// Stop the Seat.
    Shutdown,
    /// Write a file under the Seat user's home, replacing it whole,
    /// answered by [`GuestMessage::FileResult`] with the same `id`.
    FilePut {
        /// The host's id for the transfer, shared with actions.
        id: u64,
        /// The file, relative to the home, or to the drop folder when
        /// `drop`.
        path: String,
        /// Its contents, base64 on the wire.
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
        /// Refuse, with `file_exists`, rather than replace anything already
        /// at `path`. Left off the wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_replace: bool,
        /// Stage it for a drop on the screen ([`crate::StreamFrame::FileDrop`]),
        /// in a hidden folder of the guest's own rather than among the
        /// person's files: it lands only where it is dropped. Left off the
        /// wire when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        drop: bool,
    },
    /// Read a file under the Seat user's home, answered by
    /// [`GuestMessage::FileResult`] with the same `id`.
    FileGet {
        /// The host's id for the transfer, shared with actions.
        id: u64,
        /// The file, relative to the home.
        path: String,
    },
    /// Open a CDP session to a browser target, answered by
    /// [`GuestMessage::CdpOpened`] or [`GuestMessage::CdpClosed`].
    CdpOpen {
        /// The host's id for the session.
        session: u64,
        /// The target; the browser itself without one, as CDP clients
        /// expect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<CdpTarget>,
    },
    /// A CDP message for the session's target.
    CdpSend {
        /// The session.
        session: u64,
        /// The message, JSON text as the client sent it.
        text: String,
    },
    /// Close a CDP session.
    CdpClose {
        /// The session.
        session: u64,
    },
}

/// A message from the guest to the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum GuestMessage {
    /// A frame for viewers: `Config`, `Tile`, `Video`, `Cursor`,
    /// `Clipboard`, `Audio` or `Mode`.
    #[serde(skip)]
    Stream(StreamFrame),
    /// The guest is connected and drawing.
    Ready {
        /// The virtual screen.
        viewport: Viewport,
        /// Who drives.
        mode: SeatMode,
    },
    /// The outcome of [`HostMessage::Action`] with the same `id`.
    ActionResult {
        /// The host's id for the action.
        id: u64,
        /// What happened.
        result: ActionOutcome,
    },
    /// Something happened on the Seat.
    Event {
        /// What happened.
        event: SeatEvent,
    },
    /// The outcome of [`HostMessage::FilePut`] or [`HostMessage::FileGet`]
    /// with the same `id`.
    FileResult {
        /// The host's id for the transfer.
        id: u64,
        /// What happened.
        result: FileOutcome,
    },
    /// The CDP session is open.
    CdpOpened {
        /// The session.
        session: u64,
        /// The target's `DevTools` WebSocket URL on the Seat's loopback.
        target_url: String,
    },
    /// A CDP message from the session's target: a response or an event.
    CdpMessage {
        /// The session.
        session: u64,
        /// The message, JSON text as the browser sent it.
        text: String,
    },
    /// The CDP session closed, or never opened.
    CdpClosed {
        /// The session.
        session: u64,
        /// A stable code for why, such as `target_not_found`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Why, for people.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// What a file transfer did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum FileOutcome {
    /// The file was written.
    PutOk {
        /// How many bytes it holds.
        bytes: u64,
    },
    /// The file was read.
    GetOk {
        /// Its contents, base64 on the wire.
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    /// It failed.
    Err {
        /// A stable code, such as `invalid_path`, `file_not_found` or
        /// `payload_too_large`.
        code: String,
        /// A message for people.
        message: String,
    },
}

/// What an agent action did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ActionOutcome {
    /// It ran.
    Ok {
        /// What it returned.
        data: ActionData,
    },
    /// It didn't run, or failed.
    Err {
        /// A stable code, such as `seat_in_human_mode` or `unsupported`.
        code: String,
        /// A message for people.
        message: String,
    },
}

/// What an action returned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ActionData {
    /// Nothing.
    Empty,
    /// The screen as an image.
    Screenshot {
        /// Width in pixels.
        width: u16,
        /// Height in pixels.
        height: u16,
        /// The image's type, such as `image/webp`.
        mime: String,
        /// The image, base64 on the wire.
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    /// The open windows, bottom to top.
    Windows {
        /// The windows.
        windows: Vec<WindowInfo>,
    },
    /// The clipboard's text.
    Clipboard {
        /// The text.
        text: String,
    },
    /// The active window's accessibility tree.
    A11yTree {
        /// The tree.
        tree: A11yTree,
    },
    /// A JSON result, such as a CDP command's.
    Json {
        /// The result.
        value: serde_json::Value,
    },
}

/// Encodes a host message, header included.
///
/// # Errors
///
/// [`RpcError::Frame`] for a stream frame that can't be encoded, and
/// [`RpcError::PayloadTooLarge`] for a control message over the limit.
pub fn encode_host_message(message: &HostMessage) -> Result<Vec<u8>, RpcError> {
    match message {
        HostMessage::Stream(frame) => encode_stream(frame),
        control => encode_control(control),
    }
}

/// Decodes the first host message in `buf`, returning it and the number of
/// bytes it took.
///
/// # Errors
///
/// [`RpcError::Incomplete`] when `buf` ends before the message does; any
/// other error means the bytes are not a valid message.
pub fn decode_host_message(buf: &[u8]) -> Result<(HostMessage, usize), RpcError> {
    decode(buf, HostMessage::Stream)
}

/// Encodes a guest message, header included.
///
/// # Errors
///
/// As [`encode_host_message`].
pub fn encode_guest_message(message: &GuestMessage) -> Result<Vec<u8>, RpcError> {
    match message {
        GuestMessage::Stream(frame) => encode_stream(frame),
        control => encode_control(control),
    }
}

/// Decodes the first guest message in `buf`, returning it and the number of
/// bytes it took.
///
/// # Errors
///
/// As [`decode_host_message`].
pub fn decode_guest_message(buf: &[u8]) -> Result<(GuestMessage, usize), RpcError> {
    decode(buf, GuestMessage::Stream)
}

fn encode_stream(frame: &StreamFrame) -> Result<Vec<u8>, RpcError> {
    let mut message =
        Vec::with_capacity(HEADER_LEN + crate::frame::HEADER_LEN + frame.payload_size_hint());
    message.extend_from_slice(&[CHANNEL_STREAM, 0, 0, 0, 0]);
    frame.encode_into(&mut message).map_err(RpcError::Frame)?;
    with_length(message)
}

fn encode_control<T: Serialize>(message: &T) -> Result<Vec<u8>, RpcError> {
    let mut out = vec![CHANNEL_CONTROL, 0, 0, 0, 0];
    serde_json::to_writer(&mut out, message).map_err(|error| RpcError::Json(error.to_string()))?;
    with_length(out)
}

/// Writes the length of the payload after the header into the header.
fn with_length(mut message: Vec<u8>) -> Result<Vec<u8>, RpcError> {
    let len = message.len() - HEADER_LEN;
    if len > MAX_MESSAGE_LEN {
        return Err(RpcError::PayloadTooLarge(len));
    }
    let len = u32::try_from(len).map_err(|_| RpcError::PayloadTooLarge(len))?;
    message[1..HEADER_LEN].copy_from_slice(&len.to_be_bytes());
    Ok(message)
}

fn decode<T: DeserializeOwned>(
    buf: &[u8],
    stream: impl FnOnce(StreamFrame) -> T,
) -> Result<(T, usize), RpcError> {
    let Some((header, rest)) = buf.split_first_chunk::<HEADER_LEN>() else {
        return Err(RpcError::Incomplete {
            needed: HEADER_LEN - buf.len(),
        });
    };
    let [channel, len @ ..] = *header;
    if channel != CHANNEL_STREAM && channel != CHANNEL_CONTROL {
        return Err(RpcError::UnknownChannel(channel));
    }
    let len = usize::try_from(u32::from_be_bytes(len))
        .map_err(|_| RpcError::PayloadTooLarge(usize::MAX))?;
    if len > MAX_MESSAGE_LEN {
        return Err(RpcError::PayloadTooLarge(len));
    }
    let Some(payload) = rest.get(..len) else {
        return Err(RpcError::Incomplete {
            needed: len - rest.len(),
        });
    };
    let message = if channel == CHANNEL_STREAM {
        let (frame, used) = StreamFrame::decode(payload).map_err(|error| match error {
            // The payload is all there is: a frame longer than it is cut.
            ProtocolError::Incomplete { .. } => {
                RpcError::Frame(ProtocolError::InvalidValue("stream frame length"))
            }
            other => RpcError::Frame(other),
        })?;
        if used != payload.len() {
            return Err(RpcError::Frame(ProtocolError::TrailingBytes(frame.tag())));
        }
        stream(frame)
    } else {
        serde_json::from_slice(payload).map_err(|error| RpcError::Json(error.to_string()))?
    };
    Ok((message, HEADER_LEN + len))
}

/// Bytes as a standard base64 string.
mod base64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::{Error, Visitor};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    /// Decodes a borrowed string in place; a string with JSON escapes, or
    /// one from a reader or a `Value`, arrives owned instead.
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        deserializer.deserialize_str(Base64)
    }

    struct Base64;

    impl Visitor<'_> for Base64 {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a base64 string")
        }

        fn visit_str<E: Error>(self, text: &str) -> Result<Vec<u8>, E> {
            STANDARD.decode(text).map_err(E::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::frame::{FrameTag, InputEvent};
    use crate::seat::{ColorScheme, MouseButton, Theme};

    fn with_header(channel: u8, payload: &[u8]) -> Result<Vec<u8>, RpcError> {
        let mut message = vec![channel, 0, 0, 0, 0];
        message.extend_from_slice(payload);
        with_length(message)
    }

    fn control_payload(bytes: &[u8]) -> Value {
        assert_eq!(bytes[0], CHANNEL_CONTROL);
        serde_json::from_slice(&bytes[HEADER_LEN..]).expect("json")
    }

    #[test]
    fn host_messages_round_trip_through_their_channels() {
        let messages = [
            HostMessage::Stream(StreamFrame::Input(InputEvent::PointerDown {
                x: 10,
                y: 20,
                button: MouseButton::Left,
            })),
            HostMessage::ConfigureSeat {
                spec: SeatSpec::default(),
            },
            HostMessage::UpdateSeat {
                update: UpdateSeatSpec {
                    theme: Some(Theme::Mode(ColorScheme::Dark)),
                    egress: None,
                },
            },
            HostMessage::SetMode {
                mode: SeatMode::Human,
                actor_id: "user_1".to_owned(),
                note: None,
            },
            HostMessage::Action {
                id: 7,
                action: ControlAction::Windows,
            },
            HostMessage::SetTimeZone {
                name: "Europe/Amsterdam".to_owned(),
                offset_minutes: Some(60),
            },
            HostMessage::SetTimeZone {
                name: "Asia/Kolkata".to_owned(),
                offset_minutes: None,
            },
            HostMessage::Refresh,
            HostMessage::SetWatched { watched: false },
            HostMessage::Shutdown,
            HostMessage::FilePut {
                id: 8,
                path: "reports/q1.bin".to_owned(),
                data: vec![0, 1, 2, 255],
                no_replace: false,
                drop: false,
            },
            HostMessage::FilePut {
                id: 8,
                path: "reports/q1.bin".to_owned(),
                data: vec![0, 1, 2, 255],
                no_replace: true,
                drop: true,
            },
            HostMessage::FileGet {
                id: 9,
                path: "reports/q1.bin".to_owned(),
            },
            HostMessage::CdpOpen {
                session: 10,
                target: Some("ABC".parse().expect("valid")),
            },
            HostMessage::CdpSend {
                session: 10,
                text: r#"{"id":1,"method":"Page.reload"}"#.to_owned(),
            },
            HostMessage::CdpClose { session: 10 },
        ];
        let mut stream = Vec::new();
        for message in &messages {
            stream.extend(encode_host_message(message).expect("encodes"));
        }
        let mut rest = &stream[..];
        for message in messages {
            let (decoded, used) = decode_host_message(rest).expect("decodes");
            assert_eq!(decoded, message);
            rest = &rest[used..];
        }
        assert_eq!(rest, &[] as &[u8]);
    }

    #[test]
    fn a_stream_message_carries_the_frame_byte_for_byte() {
        let frame = StreamFrame::Tile {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
            webp: vec![9; 32],
        };
        let message = encode_guest_message(&GuestMessage::Stream(frame.clone())).expect("encodes");
        let inner = frame.encode().expect("encodes");
        assert_eq!(message[0], CHANNEL_STREAM);
        assert_eq!(
            message[1..HEADER_LEN],
            u32::try_from(inner.len()).expect("fits").to_be_bytes()
        );
        assert_eq!(message[HEADER_LEN..], inner[..]);
        assert_eq!(
            decode_guest_message(&message),
            Ok((GuestMessage::Stream(frame), message.len()))
        );
    }

    #[test]
    fn control_messages_are_tagged_snake_case_with_camel_case_fields() {
        let set_mode = encode_host_message(&HostMessage::SetMode {
            mode: SeatMode::Agent,
            actor_id: "user_1".to_owned(),
            note: Some("done".to_owned()),
        })
        .expect("encodes");
        assert_eq!(
            control_payload(&set_mode),
            json!({ "type": "set_mode", "mode": "agent", "actorId": "user_1", "note": "done" })
        );

        let refused = encode_guest_message(&GuestMessage::ActionResult {
            id: 3,
            result: ActionOutcome::Err {
                code: "seat_in_human_mode".to_owned(),
                message: "a person drives the Seat".to_owned(),
            },
        })
        .expect("encodes");
        assert_eq!(
            control_payload(&refused),
            json!({
                "type": "action_result",
                "id": 3,
                "result": {
                    "type": "err",
                    "code": "seat_in_human_mode",
                    "message": "a person drives the Seat"
                }
            })
        );

        let screenshot = GuestMessage::ActionResult {
            id: 4,
            result: ActionOutcome::Ok {
                data: ActionData::Screenshot {
                    width: 2,
                    height: 1,
                    mime: "image/webp".to_owned(),
                    data: b"RIFF".to_vec(),
                },
            },
        };
        let bytes = encode_guest_message(&screenshot).expect("encodes");
        assert_eq!(
            control_payload(&bytes)["result"]["data"],
            json!({ "type": "screenshot", "width": 2, "height": 1, "mime": "image/webp", "data": "UklGRg==" })
        );
        assert_eq!(decode_guest_message(&bytes), Ok((screenshot, bytes.len())));

        let event = GuestMessage::Event {
            event: SeatEvent::ModeChanged {
                from: SeatMode::Agent,
                to: SeatMode::Human,
                actor_id: "user_1".to_owned(),
                note: None,
            },
        };
        let bytes = encode_guest_message(&event).expect("encodes");
        assert_eq!(
            control_payload(&bytes),
            json!({
                "type": "event",
                "event": { "type": "mode_changed", "from": "agent", "to": "human", "actorId": "user_1" }
            })
        );
        assert_eq!(decode_guest_message(&bytes), Ok((event, bytes.len())));
    }

    #[test]
    fn file_and_cdp_messages_are_tagged_snake_case_with_camel_case_fields() {
        let put = encode_host_message(&HostMessage::FilePut {
            id: 1,
            path: "a.bin".to_owned(),
            data: b"RIFF".to_vec(),
            no_replace: false,
            drop: false,
        })
        .expect("encodes");
        assert_eq!(
            control_payload(&put),
            json!({ "type": "file_put", "id": 1, "path": "a.bin", "data": "UklGRg==" })
        );
        let put_new = encode_host_message(&HostMessage::FilePut {
            id: 1,
            path: "a.bin".to_owned(),
            data: b"RIFF".to_vec(),
            no_replace: true,
            drop: true,
        })
        .expect("encodes");
        assert_eq!(
            control_payload(&put_new),
            json!({ "type": "file_put", "id": 1, "path": "a.bin", "data": "UklGRg==", "noReplace": true, "drop": true })
        );
        let messages = [
            (
                GuestMessage::FileResult {
                    id: 2,
                    result: FileOutcome::GetOk {
                        data: vec![0xff, 0xff],
                    },
                },
                json!({ "type": "file_result", "id": 2, "result": { "type": "get_ok", "data": "//8=" } }),
            ),
            (
                GuestMessage::FileResult {
                    id: 3,
                    result: FileOutcome::PutOk { bytes: 4 },
                },
                json!({ "type": "file_result", "id": 3, "result": { "type": "put_ok", "bytes": 4 } }),
            ),
            (
                GuestMessage::CdpOpened {
                    session: 4,
                    target_url: "ws://127.0.0.1:9222/devtools/page/A".to_owned(),
                },
                json!({ "type": "cdp_opened", "session": 4, "targetUrl": "ws://127.0.0.1:9222/devtools/page/A" }),
            ),
            (
                GuestMessage::CdpClosed {
                    session: 4,
                    code: Some("target_not_found".to_owned()),
                    reason: None,
                },
                json!({ "type": "cdp_closed", "session": 4, "code": "target_not_found" }),
            ),
            (
                GuestMessage::ActionResult {
                    id: 5,
                    result: ActionOutcome::Ok {
                        data: ActionData::Json {
                            value: json!({ "result": { "value": 2 } }),
                        },
                    },
                },
                json!({
                    "type": "action_result",
                    "id": 5,
                    "result": { "type": "ok", "data": { "type": "json", "value": { "result": { "value": 2 } } } }
                }),
            ),
        ];
        for (message, wire) in messages {
            let bytes = encode_guest_message(&message).expect("encodes");
            assert_eq!(control_payload(&bytes), wire);
            assert_eq!(decode_guest_message(&bytes), Ok((message, bytes.len())));
        }
    }

    #[test]
    fn the_largest_file_fits_a_message_once_base64() {
        let message = HostMessage::FilePut {
            id: u64::MAX,
            path: "a/".repeat(crate::files::MAX_FILE_PATH_LEN / 2 - 1) + "b",
            data: vec![0xff; crate::files::MAX_FILE_BYTES],
            no_replace: true,
            drop: true,
        };
        let bytes = encode_host_message(&message).expect("fits");
        assert_eq!(decode_host_message(&bytes), Ok((message, bytes.len())));
        let result = GuestMessage::FileResult {
            id: u64::MAX,
            result: FileOutcome::GetOk {
                data: vec![0xff; crate::files::MAX_FILE_BYTES],
            },
        };
        assert!(encode_guest_message(&result).is_ok());
        // A CDP message of quotes escapes to twice its size, and still fits.
        let cdp = GuestMessage::CdpMessage {
            session: u64::MAX,
            text: "\"".repeat(MAX_CDP_MESSAGE_BYTES),
        };
        assert!(encode_guest_message(&cdp).is_ok());
    }

    #[test]
    fn base64_reads_escaped_strings_and_values() {
        // `//8=` with JSON's escaped solidus: not borrowable from the input.
        let escaped =
            br#"{"type":"screenshot","width":1,"height":1,"mime":"image/webp","data":"\/\/8="}"#;
        let expected = ActionData::Screenshot {
            width: 1,
            height: 1,
            mime: "image/webp".to_owned(),
            data: vec![0xff, 0xff],
        };
        assert_eq!(
            serde_json::from_slice::<ActionData>(escaped).expect("escaped"),
            expected
        );
        let value = serde_json::to_value(&expected).expect("value");
        assert_eq!(
            serde_json::from_value::<ActionData>(value).expect("from a value"),
            expected
        );
        assert_eq!(
            serde_json::from_reader::<_, ActionData>(&escaped[..]).expect("from a reader"),
            expected
        );
    }

    #[test]
    fn decode_asks_for_more_bytes_on_a_partial_message() {
        let message = encode_guest_message(&GuestMessage::Ready {
            viewport: Viewport::default(),
            mode: SeatMode::Agent,
        })
        .expect("encodes");
        assert_eq!(
            decode_guest_message(&[]),
            Err(RpcError::Incomplete { needed: HEADER_LEN })
        );
        assert_eq!(
            decode_guest_message(&message[..2]),
            Err(RpcError::Incomplete { needed: 3 })
        );
        for cut in HEADER_LEN..message.len() {
            assert_eq!(
                decode_guest_message(&message[..cut]),
                Err(RpcError::Incomplete {
                    needed: message.len() - cut
                })
            );
        }
    }

    #[test]
    fn decode_refuses_oversized_payloads_from_the_header() {
        for len in [u32::try_from(MAX_MESSAGE_LEN + 1).expect("fits"), u32::MAX] {
            let mut header = vec![CHANNEL_STREAM];
            header.extend_from_slice(&len.to_be_bytes());
            assert_eq!(
                decode_host_message(&header),
                Err(RpcError::PayloadTooLarge(len as usize))
            );
        }
    }

    #[test]
    fn encode_refuses_oversized_control_messages() {
        let message = HostMessage::Action {
            id: 1,
            action: ControlAction::Type {
                text: "a".repeat(MAX_MESSAGE_LEN),
                expected_window_id: None,
            },
        };
        assert!(matches!(
            encode_host_message(&message),
            Err(RpcError::PayloadTooLarge(_))
        ));
    }

    #[test]
    fn decode_refuses_malformed_messages() {
        let mut unknown = vec![0x7f];
        unknown.extend_from_slice(&0_u32.to_be_bytes());
        assert_eq!(
            decode_host_message(&unknown),
            Err(RpcError::UnknownChannel(0x7f))
        );

        // A stream payload with one byte after its frame.
        let mut inner = StreamFrame::Resize(Viewport::default())
            .encode()
            .expect("encodes");
        inner.push(0);
        let padded = with_header(CHANNEL_STREAM, &inner).expect("fits");
        assert_eq!(
            decode_host_message(&padded),
            Err(RpcError::Frame(ProtocolError::TrailingBytes(
                FrameTag::Resize
            )))
        );

        // A stream payload cut inside its frame.
        let whole = StreamFrame::Resize(Viewport::default())
            .encode()
            .expect("encodes");
        let cut = with_header(CHANNEL_STREAM, &whole[..whole.len() - 1]).expect("fits");
        assert!(matches!(decode_host_message(&cut), Err(RpcError::Frame(_))));

        for json in [
            &b"{"[..],
            br#"{"type":"explode"}"#,
            br#"{"type":"set_mode","mode":"agent","actorId":"a","extra":1}"#,
            br#"{"type":"stream"}"#,
        ] {
            let message = with_header(CHANNEL_CONTROL, json).expect("fits");
            assert!(
                matches!(decode_host_message(&message), Err(RpcError::Json(_))),
                "{}",
                String::from_utf8_lossy(json)
            );
        }
    }
}
