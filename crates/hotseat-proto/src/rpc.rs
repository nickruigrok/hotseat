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
    A11yTree, ControlAction, SeatEvent, SeatMode, SeatSpec, UpdateSeatSpec, Viewport,
};

/// The channel of a message holding one stream frame.
pub const CHANNEL_STREAM: u8 = 0x01;
/// The channel of a message holding one JSON control message.
pub const CHANNEL_CONTROL: u8 = 0x02;

const HEADER_LEN: usize = 5;

/// The largest payload a message may carry: a stream frame of
/// [`MAX_PAYLOAD_LEN`] with its own header.
pub const MAX_MESSAGE_LEN: usize = MAX_PAYLOAD_LEN + HEADER_LEN;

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
    /// Send the whole screen and the cursor again, for a viewer that joined
    /// the stream, or fell behind it, after the guest's first frames.
    Refresh,
    /// Stop the Seat.
    Shutdown,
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
}

/// What an agent action did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// One open window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowInfo {
    /// Its stable id, as `FocusWindow` takes it.
    pub id: String,
    /// Its title.
    pub title: String,
    /// The app's id, such as `chromium`.
    pub app_id: String,
    /// Whether it has keyboard focus.
    pub focused: bool,
    /// Whether it is minimized to the taskbar.
    pub minimized: bool,
    /// Its frame's left edge.
    pub x: i32,
    /// Its frame's top edge.
    pub y: i32,
    /// Its frame's width.
    pub width: u32,
    /// Its frame's height.
    pub height: u32,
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
    let inner = frame.encode().map_err(RpcError::Frame)?;
    with_header(CHANNEL_STREAM, &inner)
}

fn encode_control<T: Serialize>(message: &T) -> Result<Vec<u8>, RpcError> {
    let json = serde_json::to_vec(message).map_err(|error| RpcError::Json(error.to_string()))?;
    with_header(CHANNEL_CONTROL, &json)
}

fn with_header(channel: u8, payload: &[u8]) -> Result<Vec<u8>, RpcError> {
    if payload.len() > MAX_MESSAGE_LEN {
        return Err(RpcError::PayloadTooLarge(payload.len()));
    }
    let len = u32::try_from(payload.len()).map_err(|_| RpcError::PayloadTooLarge(payload.len()))?;
    let mut message = Vec::with_capacity(HEADER_LEN + payload.len());
    message.push(channel);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(payload);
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
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    /// Owned, not borrowed: a string with JSON escapes, or one from a
    /// reader or a `Value`, can't be borrowed from the input.
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::frame::{FrameTag, InputEvent};
    use crate::seat::{ColorScheme, MouseButton, Theme};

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
            HostMessage::Refresh,
            HostMessage::Shutdown,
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
