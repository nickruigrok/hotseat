//! The binary frames of a Seat's live stream (`WS /v1/seats/:id/stream`).
//!
//! Every frame is `[u8 tag][u32 payload length][payload]`. Integers are
//! big-endian, `f32` is IEEE 754 big-endian, booleans are one byte (`0` or
//! `1`), strings are a `u16` byte length followed by UTF-8, and an optional
//! string is a presence byte followed by the string. A frame's last field
//! may be raw bytes, which run to the end of the payload.
//!
//! Decoding never panics and never allocates more than the frame holds:
//! a payload over [`MAX_PAYLOAD_LEN`] is refused from its header alone.

use thiserror::Error;

use crate::seat::{MouseButton, SeatMode, Viewport};
use crate::time_zone::{is_time_zone_name, is_time_zone_offset};

/// The largest payload a frame may carry: 16 MiB.
pub const MAX_PAYLOAD_LEN: usize = 16 * 1024 * 1024;

/// The most paths one [`StreamFrame::FileDrop`] carries.
pub const MAX_DROP_PATHS: usize = 64;

pub(crate) const HEADER_LEN: usize = 5;

/// Why a frame could not be encoded or decoded.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolError {
    /// The buffer ends before the frame does; read more and try again.
    #[error("incomplete frame: {needed} more bytes needed")]
    Incomplete {
        /// How many more bytes the frame needs.
        needed: usize,
    },
    /// The tag names no frame.
    #[error("unknown frame tag {0:#04x}")]
    UnknownTag(u8),
    /// The payload is larger than [`MAX_PAYLOAD_LEN`].
    #[error("payload of {0} bytes exceeds the {MAX_PAYLOAD_LEN}-byte limit")]
    PayloadTooLarge(usize),
    /// The payload ends before its fields do.
    #[error("{0} frame payload is truncated")]
    Truncated(FrameTag),
    /// The payload has bytes after its last field.
    #[error("{0} frame payload has trailing bytes")]
    TrailingBytes(FrameTag),
    /// A string field is not valid UTF-8.
    #[error("{0} is not valid UTF-8")]
    InvalidUtf8(&'static str),
    /// A field holds a value the protocol does not define.
    #[error("{0} has an invalid value")]
    InvalidValue(&'static str),
    /// A string field is longer than its `u16` length prefix allows.
    #[error("{0} is longer than 65535 bytes")]
    FieldTooLong(&'static str),
}

/// The first byte of a frame, naming its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameTag {
    /// Server to client: the stream's screen, codecs and mode.
    Config = 0x01,
    /// Server to client: a WebP image of a dirty rectangle.
    Tile = 0x02,
    /// Server to client: an Annex-B H.264 access unit.
    Video = 0x03,
    /// Server to client: the pointer's look.
    Cursor = 0x04,
    /// Both ways: clipboard contents.
    Clipboard = 0x05,
    /// Server to client: a 20 ms Opus packet.
    Audio = 0x06,
    /// Server to client: a file the viewer should save to its computer.
    FileDownload = 0x07,
    /// Client to server: pointer or keyboard input.
    Input = 0x10,
    /// Client to server: the viewer's size changed.
    Resize = 0x11,
    /// Client to server: uploaded files dropped onto the screen.
    FileDrop = 0x12,
    /// Client to server: the viewer lost its picture and needs the whole
    /// screen again, from a keyframe.
    RequestKeyframe = 0x13,
    /// Client to server: the viewer's time zone.
    TimeZone = 0x14,
    /// Client to server: whether the viewer shows the stream.
    Watch = 0x15,
    /// Both ways: a mode request or confirmation.
    Mode = 0x20,
}

impl TryFrom<u8> for FrameTag {
    type Error = ProtocolError;

    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Ok(match byte {
            0x01 => Self::Config,
            0x02 => Self::Tile,
            0x03 => Self::Video,
            0x04 => Self::Cursor,
            0x05 => Self::Clipboard,
            0x06 => Self::Audio,
            0x07 => Self::FileDownload,
            0x10 => Self::Input,
            0x11 => Self::Resize,
            0x12 => Self::FileDrop,
            0x13 => Self::RequestKeyframe,
            0x14 => Self::TimeZone,
            0x15 => Self::Watch,
            0x20 => Self::Mode,
            other => return Err(ProtocolError::UnknownTag(other)),
        })
    }
}

impl std::fmt::Display for FrameTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// How the pointer looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorImage {
    /// A CSS cursor keyword, such as `text` or `pointer`.
    Css(String),
    /// A custom RGBA bitmap, `width * height * 4` bytes.
    Rgba {
        /// Width in pixels.
        width: u16,
        /// Height in pixels.
        height: u16,
        /// Row-major RGBA pixels.
        pixels: Vec<u8>,
    },
}

/// Pointer or keyboard input from a viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// The pointer moved.
    PointerMove {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
    },
    /// A button was pressed.
    PointerDown {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
        /// Which button.
        button: MouseButton,
    },
    /// A button was released.
    PointerUp {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
        /// Which button.
        button: MouseButton,
    },
    /// The wheel turned, or fingers scrolled on a touchpad.
    Wheel {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
        /// Horizontal distance: pixels when `continuous`, else 120 a notch.
        dx: i32,
        /// Vertical distance: pixels when `continuous`, else 120 a notch.
        dy: i32,
        /// Whether it scrolls continuously, pixel by pixel, as a touchpad
        /// does, rather than in a wheel's notches.
        continuous: bool,
    },
    /// A key was pressed.
    KeyDown {
        /// The XKB keysym.
        keysym: u32,
        /// The DOM `KeyboardEvent.code`, such as `KeyA`.
        code: String,
    },
    /// A key was released.
    KeyUp {
        /// The XKB keysym.
        keysym: u32,
        /// The DOM `KeyboardEvent.code`.
        code: String,
    },
}

/// One frame of a Seat's live stream.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamFrame {
    /// The stream's screen, codecs and mode, sent first and on change.
    Config {
        /// The virtual screen.
        viewport: Viewport,
        /// The video codec, as `WebCodecs` names it.
        video_codec: String,
        /// The audio codec, as `WebCodecs` names it.
        audio_codec: String,
        /// Who drives the Seat.
        mode: SeatMode,
    },
    /// A dirty rectangle as a WebP image.
    Tile {
        /// Left edge.
        x: u16,
        /// Top edge.
        y: u16,
        /// Width.
        width: u16,
        /// Height.
        height: u16,
        /// The WebP image.
        webp: Vec<u8>,
    },
    /// An H.264 access unit, in Annex-B format.
    Video {
        /// Presentation time in microseconds.
        ts_us: u64,
        /// Whether it decodes on its own.
        keyframe: bool,
        /// The NAL units.
        h264: Vec<u8>,
    },
    /// The pointer's look.
    Cursor {
        /// Hotspot from the left edge.
        hot_x: u16,
        /// Hotspot from the top edge.
        hot_y: u16,
        /// The image.
        image: CursorImage,
    },
    /// Clipboard contents.
    Clipboard {
        /// The MIME type, such as `text/plain;charset=utf-8`.
        mime: String,
        /// The contents.
        data: Vec<u8>,
    },
    /// A 20 ms 48 kHz stereo Opus packet; none are sent during silence.
    Audio {
        /// Presentation time in microseconds.
        ts_us: u64,
        /// The Opus packet.
        opus: Vec<u8>,
    },
    /// A file under the Seat user's home for the viewer to save.
    FileDownload {
        /// Its path under the home, as
        /// [`crate::file_path_segments`] checks it.
        path: String,
    },
    /// Viewer input.
    Input(InputEvent),
    /// The viewer's new size.
    Resize(Viewport),
    /// Files the viewer staged for a drop (`PUT` with `x-hotseat-drop: 1`),
    /// dropped at a point on the screen: `[u16 x][u16 y][u16 count][string
    /// path]...`, 1 to [`MAX_DROP_PATHS`] paths. They land only where they
    /// are dropped: moved onto the desktop or into the folder Files shows
    /// there, or read in place by an app that only opens them.
    FileDrop {
        /// From the left edge.
        x: u16,
        /// From the top edge.
        y: u16,
        /// Paths under the drop folder, as staged.
        paths: Vec<String>,
    },
    /// A mode request (client to server) or confirmation (server to client).
    Mode {
        /// The mode.
        mode: SeatMode,
        /// Who asked for it.
        actor_id: String,
        /// Why, or the person's note on hand back.
        reason: Option<String>,
    },
    /// The viewer lost its picture, its decoder having failed: the guest
    /// sends the whole screen again, from a keyframe. No payload.
    RequestKeyframe,
    /// The viewer's time zone, for the Seat's clock and apps to show its
    /// person's local time: `[string name][i16 offset_minutes]`.
    TimeZone {
        /// Its IANA name, such as `Europe/Amsterdam`
        /// ([`crate::is_time_zone_name`]), or empty when the viewer
        /// doesn't know it.
        name: String,
        /// Its offset from UTC now, in minutes east, within
        /// [`crate::MAX_TIME_ZONE_OFFSET_MINUTES`] either way: the Seat's
        /// time when it has no rules for `name`.
        offset_minutes: i16,
    },
    /// Whether the viewer shows the stream, as when its page is hidden or
    /// shown again: a Seat nobody watches encodes no picture or sound.
    /// `[bool active]`.
    Watch {
        /// The viewer shows the stream.
        active: bool,
    },
}

impl StreamFrame {
    /// The frame's tag.
    #[must_use]
    pub fn tag(&self) -> FrameTag {
        match self {
            Self::Config { .. } => FrameTag::Config,
            Self::Tile { .. } => FrameTag::Tile,
            Self::Video { .. } => FrameTag::Video,
            Self::Cursor { .. } => FrameTag::Cursor,
            Self::Clipboard { .. } => FrameTag::Clipboard,
            Self::Audio { .. } => FrameTag::Audio,
            Self::FileDownload { .. } => FrameTag::FileDownload,
            Self::Input(_) => FrameTag::Input,
            Self::Resize(_) => FrameTag::Resize,
            Self::FileDrop { .. } => FrameTag::FileDrop,
            Self::Mode { .. } => FrameTag::Mode,
            Self::RequestKeyframe => FrameTag::RequestKeyframe,
            Self::TimeZone { .. } => FrameTag::TimeZone,
            Self::Watch { .. } => FrameTag::Watch,
        }
    }

    /// Encodes the frame, header included.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::FieldTooLong`] for a string over 65535 bytes,
    /// [`ProtocolError::InvalidValue`] for RGBA pixels that don't match the
    /// cursor's size, a drop of no or over [`MAX_DROP_PATHS`] paths or a
    /// time zone that is no zone's, and
    /// [`ProtocolError::PayloadTooLarge`] for a payload over
    /// [`MAX_PAYLOAD_LEN`].
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut frame = Vec::new();
        self.encode_into(&mut frame)?;
        Ok(frame)
    }

    /// Appends the encoded frame, header included, to `out`, writing the
    /// payload in place rather than through a buffer of its own.
    ///
    /// # Errors
    ///
    /// As [`StreamFrame::encode`]; `out` is then left as it was.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        let start = out.len();
        out.reserve(HEADER_LEN + self.payload_size_hint());
        out.extend_from_slice(&[self.tag() as u8, 0, 0, 0, 0]);
        let written = self.encode_payload(&mut Writer(out)).and_then(|()| {
            let len = out.len() - start - HEADER_LEN;
            if len > MAX_PAYLOAD_LEN {
                return Err(ProtocolError::PayloadTooLarge(len));
            }
            u32::try_from(len).map_err(|_| ProtocolError::PayloadTooLarge(len))
        });
        match written {
            Ok(len) => {
                out[start + 1..start + HEADER_LEN].copy_from_slice(&len.to_be_bytes());
                Ok(())
            }
            Err(error) => {
                out.truncate(start);
                Err(error)
            }
        }
    }

    /// About how many payload bytes the frame encodes to: its raw bytes
    /// field plus room for the fixed fields before it.
    pub(crate) fn payload_size_hint(&self) -> usize {
        const FIELDS: usize = 16;
        FIELDS
            + match self {
                Self::Tile { webp: bytes, .. }
                | Self::Video { h264: bytes, .. }
                | Self::Audio { opus: bytes, .. }
                | Self::Clipboard { data: bytes, .. }
                | Self::Cursor {
                    image: CursorImage::Rgba { pixels: bytes, .. },
                    ..
                } => bytes.len(),
                _ => 0,
            }
    }

    /// Decodes the first frame in `buf`, returning it and the number of
    /// bytes it took, so a byte stream can be read frame by frame.
    ///
    /// # Errors
    ///
    /// [`ProtocolError::Incomplete`] when `buf` ends before the frame does;
    /// any other error means the bytes are not a valid frame.
    pub fn decode(buf: &[u8]) -> Result<(Self, usize), ProtocolError> {
        let Some((header, rest)) = buf.split_first_chunk::<HEADER_LEN>() else {
            return Err(ProtocolError::Incomplete {
                needed: HEADER_LEN - buf.len(),
            });
        };
        let [tag, len @ ..] = *header;
        let tag = FrameTag::try_from(tag)?;
        let len = usize::try_from(u32::from_be_bytes(len))
            .map_err(|_| ProtocolError::PayloadTooLarge(usize::MAX))?;
        if len > MAX_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge(len));
        }
        let Some(payload) = rest.get(..len) else {
            return Err(ProtocolError::Incomplete {
                needed: len - rest.len(),
            });
        };
        let frame = Self::decode_payload(tag, &mut Reader { buf: payload, tag })?;
        Ok((frame, HEADER_LEN + len))
    }

    fn encode_payload(&self, w: &mut Writer<'_>) -> Result<(), ProtocolError> {
        match self {
            Self::Config {
                viewport,
                video_codec,
                audio_codec,
                mode,
            } => {
                w.viewport(*viewport)?;
                w.str(video_codec, "video_codec")?;
                w.str(audio_codec, "audio_codec")?;
                w.u8(mode_to_byte(*mode));
            }
            Self::Tile {
                x,
                y,
                width,
                height,
                webp,
            } => {
                for value in [x, y, width, height] {
                    w.u16(*value);
                }
                w.bytes(webp);
            }
            Self::Video {
                ts_us,
                keyframe,
                h264,
            } => {
                w.u64(*ts_us);
                w.u8(u8::from(*keyframe));
                w.bytes(h264);
            }
            Self::Cursor {
                hot_x,
                hot_y,
                image,
            } => match image {
                CursorImage::Css(name) => {
                    w.u8(0);
                    w.u16(*hot_x);
                    w.u16(*hot_y);
                    w.str(name, "cursor name")?;
                }
                CursorImage::Rgba {
                    width,
                    height,
                    pixels,
                } => {
                    if pixels.len() != rgba_len(*width, *height) {
                        return Err(ProtocolError::InvalidValue("cursor pixels"));
                    }
                    w.u8(1);
                    w.u16(*hot_x);
                    w.u16(*hot_y);
                    w.u16(*width);
                    w.u16(*height);
                    w.bytes(pixels);
                }
            },
            Self::Clipboard { mime, data } => {
                w.str(mime, "clipboard mime")?;
                w.bytes(data);
            }
            Self::Audio { ts_us, opus } => {
                w.u64(*ts_us);
                w.bytes(opus);
            }
            Self::FileDownload { path } => w.str(path, "path")?,
            Self::Input(event) => encode_input(event, w)?,
            Self::Resize(viewport) => w.viewport(*viewport)?,
            Self::FileDrop { x, y, paths } => {
                let count = drop_count(paths.len())?;
                w.u16(*x);
                w.u16(*y);
                w.u16(count);
                for path in paths {
                    w.str(path, "path")?;
                }
            }
            Self::Mode {
                mode,
                actor_id,
                reason,
            } => {
                w.u8(mode_to_byte(*mode));
                w.str(actor_id, "actor_id")?;
                w.optional_str(reason.as_deref(), "reason")?;
            }
            Self::RequestKeyframe => {}
            Self::TimeZone {
                name,
                offset_minutes,
            } => w.time_zone(name, *offset_minutes)?,
            Self::Watch { active } => w.u8(u8::from(*active)),
        }
        Ok(())
    }

    fn decode_payload(tag: FrameTag, r: &mut Reader<'_>) -> Result<Self, ProtocolError> {
        let frame = match tag {
            FrameTag::Config => Self::Config {
                viewport: r.viewport()?,
                video_codec: r.str("video_codec")?,
                audio_codec: r.str("audio_codec")?,
                mode: mode_from_byte(r.u8()?)?,
            },
            FrameTag::Tile => Self::Tile {
                x: r.u16()?,
                y: r.u16()?,
                width: r.u16()?,
                height: r.u16()?,
                webp: r.rest(),
            },
            FrameTag::Video => Self::Video {
                ts_us: r.u64()?,
                keyframe: r.bool("keyframe")?,
                h264: r.rest(),
            },
            FrameTag::Cursor => {
                let kind = r.u8()?;
                let hot_x = r.u16()?;
                let hot_y = r.u16()?;
                let image = match kind {
                    0 => CursorImage::Css(r.str("cursor name")?),
                    1 => {
                        let width = r.u16()?;
                        let height = r.u16()?;
                        let pixels = r.rest();
                        if pixels.len() != rgba_len(width, height) {
                            return Err(ProtocolError::InvalidValue("cursor pixels"));
                        }
                        CursorImage::Rgba {
                            width,
                            height,
                            pixels,
                        }
                    }
                    _ => return Err(ProtocolError::InvalidValue("cursor kind")),
                };
                Self::Cursor {
                    hot_x,
                    hot_y,
                    image,
                }
            }
            FrameTag::Clipboard => Self::Clipboard {
                mime: r.str("clipboard mime")?,
                data: r.rest(),
            },
            FrameTag::Audio => Self::Audio {
                ts_us: r.u64()?,
                opus: r.rest(),
            },
            FrameTag::FileDownload => Self::FileDownload {
                path: r.str("path")?,
            },
            FrameTag::Input => Self::Input(decode_input(r)?),
            FrameTag::Resize => Self::Resize(r.viewport()?),
            FrameTag::FileDrop => {
                let x = r.u16()?;
                let y = r.u16()?;
                let count = drop_count(usize::from(r.u16()?))?;
                let paths = (0..count)
                    .map(|_| r.str("path"))
                    .collect::<Result<_, _>>()?;
                Self::FileDrop { x, y, paths }
            }
            FrameTag::Mode => Self::Mode {
                mode: mode_from_byte(r.u8()?)?,
                actor_id: r.str("actor_id")?,
                reason: match r.u8()? {
                    0 => None,
                    1 => Some(r.str("reason")?),
                    _ => return Err(ProtocolError::InvalidValue("reason presence")),
                },
            },
            FrameTag::RequestKeyframe => Self::RequestKeyframe,
            FrameTag::TimeZone => {
                let (name, offset_minutes) = r.time_zone()?;
                Self::TimeZone {
                    name,
                    offset_minutes,
                }
            }
            FrameTag::Watch => Self::Watch {
                active: r.bool("active")?,
            },
        };
        r.finish()?;
        Ok(frame)
    }
}

const INPUT_POINTER_MOVE: u8 = 0x01;
const INPUT_POINTER_DOWN: u8 = 0x02;
const INPUT_POINTER_UP: u8 = 0x03;
const INPUT_WHEEL: u8 = 0x04;
const INPUT_KEY_DOWN: u8 = 0x10;
const INPUT_KEY_UP: u8 = 0x11;

fn encode_input(event: &InputEvent, w: &mut Writer<'_>) -> Result<(), ProtocolError> {
    match event {
        InputEvent::PointerMove { x, y } => {
            w.u8(INPUT_POINTER_MOVE);
            w.u16(*x);
            w.u16(*y);
        }
        InputEvent::PointerDown { x, y, button } | InputEvent::PointerUp { x, y, button } => {
            w.u8(if matches!(event, InputEvent::PointerDown { .. }) {
                INPUT_POINTER_DOWN
            } else {
                INPUT_POINTER_UP
            });
            w.u16(*x);
            w.u16(*y);
            w.u8(button_to_byte(*button));
        }
        InputEvent::Wheel {
            x,
            y,
            dx,
            dy,
            continuous,
        } => {
            w.u8(INPUT_WHEEL);
            w.u16(*x);
            w.u16(*y);
            w.i32(*dx);
            w.i32(*dy);
            w.u8(u8::from(*continuous));
        }
        InputEvent::KeyDown { keysym, code } | InputEvent::KeyUp { keysym, code } => {
            w.u8(if matches!(event, InputEvent::KeyDown { .. }) {
                INPUT_KEY_DOWN
            } else {
                INPUT_KEY_UP
            });
            w.u32(*keysym);
            w.str(code, "key code")?;
        }
    }
    Ok(())
}

fn decode_input(r: &mut Reader<'_>) -> Result<InputEvent, ProtocolError> {
    Ok(match r.u8()? {
        INPUT_POINTER_MOVE => InputEvent::PointerMove {
            x: r.u16()?,
            y: r.u16()?,
        },
        kind @ (INPUT_POINTER_DOWN | INPUT_POINTER_UP) => {
            let (x, y, button) = (r.u16()?, r.u16()?, button_from_byte(r.u8()?)?);
            if kind == INPUT_POINTER_DOWN {
                InputEvent::PointerDown { x, y, button }
            } else {
                InputEvent::PointerUp { x, y, button }
            }
        }
        INPUT_WHEEL => InputEvent::Wheel {
            x: r.u16()?,
            y: r.u16()?,
            dx: r.i32()?,
            dy: r.i32()?,
            continuous: r.bool("wheel continuous")?,
        },
        kind @ (INPUT_KEY_DOWN | INPUT_KEY_UP) => {
            let (keysym, code) = (r.u32()?, r.str("key code")?);
            if kind == INPUT_KEY_DOWN {
                InputEvent::KeyDown { keysym, code }
            } else {
                InputEvent::KeyUp { keysym, code }
            }
        }
        _ => return Err(ProtocolError::InvalidValue("input kind")),
    })
}

/// Refuses a zone name that is neither empty nor a zone's, and an offset
/// no zone has.
fn check_time_zone(name: &str, offset_minutes: i16) -> Result<(), ProtocolError> {
    if !name.is_empty() && !is_time_zone_name(name) {
        return Err(ProtocolError::InvalidValue("time zone name"));
    }
    if !is_time_zone_offset(offset_minutes) {
        return Err(ProtocolError::InvalidValue("time zone offset"));
    }
    Ok(())
}

/// A drop's path count, 1 to [`MAX_DROP_PATHS`]; the bound keeps a decoder
/// from allocating for paths the payload can't hold.
fn drop_count(len: usize) -> Result<u16, ProtocolError> {
    match u16::try_from(len) {
        Ok(count) if (1..=MAX_DROP_PATHS).contains(&len) => Ok(count),
        _ => Err(ProtocolError::InvalidValue("path count")),
    }
}

fn rgba_len(width: u16, height: u16) -> usize {
    usize::from(width) * usize::from(height) * 4
}

fn mode_to_byte(mode: SeatMode) -> u8 {
    match mode {
        SeatMode::Agent => 0,
        SeatMode::Human => 1,
        SeatMode::Observe => 2,
    }
}

fn mode_from_byte(byte: u8) -> Result<SeatMode, ProtocolError> {
    match byte {
        0 => Ok(SeatMode::Agent),
        1 => Ok(SeatMode::Human),
        2 => Ok(SeatMode::Observe),
        _ => Err(ProtocolError::InvalidValue("mode")),
    }
}

fn button_to_byte(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

fn button_from_byte(byte: u8) -> Result<MouseButton, ProtocolError> {
    match byte {
        0 => Ok(MouseButton::Left),
        1 => Ok(MouseButton::Middle),
        2 => Ok(MouseButton::Right),
        _ => Err(ProtocolError::InvalidValue("button")),
    }
}

struct Writer<'a>(&'a mut Vec<u8>);

impl Writer<'_> {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.0.extend_from_slice(value);
    }

    fn str(&mut self, value: &str, field: &'static str) -> Result<(), ProtocolError> {
        let len = u16::try_from(value.len()).map_err(|_| ProtocolError::FieldTooLong(field))?;
        self.u16(len);
        self.bytes(value.as_bytes());
        Ok(())
    }

    /// A presence byte, then the string when there is one.
    fn optional_str(
        &mut self,
        value: Option<&str>,
        field: &'static str,
    ) -> Result<(), ProtocolError> {
        self.u8(u8::from(value.is_some()));
        value.map_or(Ok(()), |value| self.str(value, field))
    }

    fn time_zone(&mut self, name: &str, offset_minutes: i16) -> Result<(), ProtocolError> {
        check_time_zone(name, offset_minutes)?;
        self.str(name, "time zone name")?;
        self.0.extend_from_slice(&offset_minutes.to_be_bytes());
        Ok(())
    }

    fn viewport(&mut self, viewport: Viewport) -> Result<(), ProtocolError> {
        if !viewport.dpr.is_finite() || viewport.dpr <= 0.0 {
            return Err(ProtocolError::InvalidValue("dpr"));
        }
        self.u16(viewport.width);
        self.u16(viewport.height);
        self.0.extend_from_slice(&viewport.dpr.to_be_bytes());
        Ok(())
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    tag: FrameTag,
}

impl<'a> Reader<'a> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtocolError> {
        let (head, rest) = self
            .buf
            .split_first_chunk::<N>()
            .ok_or(ProtocolError::Truncated(self.tag))?;
        self.buf = rest;
        Ok(*head)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        let (head, rest) = self
            .buf
            .split_at_checked(len)
            .ok_or(ProtocolError::Truncated(self.tag))?;
        self.buf = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        self.array().map(u8::from_be_bytes)
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        self.array().map(u16::from_be_bytes)
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        self.array().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, ProtocolError> {
        self.array().map(u64::from_be_bytes)
    }

    fn i32(&mut self) -> Result<i32, ProtocolError> {
        self.array().map(i32::from_be_bytes)
    }

    fn bool(&mut self, field: &'static str) -> Result<bool, ProtocolError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ProtocolError::InvalidValue(field)),
        }
    }

    fn str(&mut self, field: &'static str) -> Result<String, ProtocolError> {
        let len = self.u16()?;
        let bytes = self.take(usize::from(len))?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ProtocolError::InvalidUtf8(field))
    }

    fn time_zone(&mut self) -> Result<(String, i16), ProtocolError> {
        let name = self.str("time zone name")?;
        let offset_minutes = self.array().map(i16::from_be_bytes)?;
        check_time_zone(&name, offset_minutes)?;
        Ok((name, offset_minutes))
    }

    fn viewport(&mut self) -> Result<Viewport, ProtocolError> {
        let width = self.u16()?;
        let height = self.u16()?;
        let dpr = self.array().map(f32::from_be_bytes)?;
        if !dpr.is_finite() || dpr <= 0.0 {
            return Err(ProtocolError::InvalidValue("dpr"));
        }
        Ok(Viewport { width, height, dpr })
    }

    fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf).to_vec()
    }

    fn finish(&self) -> Result<(), ProtocolError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::TrailingBytes(self.tag))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(tag: u8, len: u32) -> Vec<u8> {
        let mut bytes = vec![tag];
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes
    }

    fn frame(tag: FrameTag, payload: &[u8]) -> Vec<u8> {
        let mut bytes = header(tag as u8, u32::try_from(payload.len()).expect("fits"));
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn mode_frame_has_the_documented_bytes() {
        let mode = StreamFrame::Mode {
            mode: SeatMode::Human,
            actor_id: "ab".to_owned(),
            reason: Some("x".to_owned()),
        };
        let bytes = vec![
            0x20, 0, 0, 0, 9, // tag, payload length
            1, // human
            0, 2, b'a', b'b', // actor_id
            1, 0, 1, b'x', // reason
        ];
        assert_eq!(mode.encode(), Ok(bytes.clone()));
        assert_eq!(StreamFrame::decode(&bytes), Ok((mode, bytes.len())));
    }

    #[test]
    fn decode_asks_for_more_bytes_on_a_partial_frame() {
        assert_eq!(
            StreamFrame::decode(&[]),
            Err(ProtocolError::Incomplete { needed: 5 })
        );
        assert_eq!(
            StreamFrame::decode(&[0x11, 0, 0]),
            Err(ProtocolError::Incomplete { needed: 2 })
        );
        assert_eq!(
            StreamFrame::decode(&[0x11, 0, 0, 0, 8, 0, 1, 0]),
            Err(ProtocolError::Incomplete { needed: 5 })
        );
    }

    #[test]
    fn decode_refuses_unknown_tags() {
        for tag in [0x00, 0x08, 0x16, 0x21, 0xff] {
            assert_eq!(
                StreamFrame::decode(&header(tag, 0)),
                Err(ProtocolError::UnknownTag(tag))
            );
        }
    }

    #[test]
    fn decode_refuses_oversized_payloads_from_the_header() {
        let over = u32::try_from(MAX_PAYLOAD_LEN + 1).expect("fits");
        assert_eq!(
            StreamFrame::decode(&header(FrameTag::Tile as u8, over)),
            Err(ProtocolError::PayloadTooLarge(MAX_PAYLOAD_LEN + 1))
        );
        assert_eq!(
            StreamFrame::decode(&header(FrameTag::Tile as u8, u32::MAX)),
            Err(ProtocolError::PayloadTooLarge(u32::MAX as usize))
        );
    }

    #[test]
    fn encode_refuses_oversized_payloads() {
        let clipboard = StreamFrame::Clipboard {
            mime: String::new(),
            data: vec![0; MAX_PAYLOAD_LEN],
        };
        assert_eq!(
            clipboard.encode(),
            Err(ProtocolError::PayloadTooLarge(MAX_PAYLOAD_LEN + 2))
        );
    }

    #[test]
    fn encode_refuses_strings_longer_than_their_prefix() {
        let mode = StreamFrame::Mode {
            mode: SeatMode::Agent,
            actor_id: "a".repeat(usize::from(u16::MAX) + 1),
            reason: None,
        };
        assert_eq!(mode.encode(), Err(ProtocolError::FieldTooLong("actor_id")));
    }

    #[test]
    fn encode_refuses_drops_of_no_or_too_many_paths() {
        for count in [0, MAX_DROP_PATHS + 1] {
            let drop = StreamFrame::FileDrop {
                x: 0,
                y: 0,
                paths: vec!["a".to_owned(); count],
            };
            assert_eq!(
                drop.encode(),
                Err(ProtocolError::InvalidValue("path count"))
            );
        }
    }

    #[test]
    fn a_time_zone_names_a_zone_or_nothing_within_fourteen_hours() {
        let zone = |name: &str, offset_minutes| StreamFrame::TimeZone {
            name: name.to_owned(),
            offset_minutes,
        };
        for refused in [zone("../etc/passwd", 0), zone("UTC", 841), zone("", -841)] {
            assert!(matches!(
                refused.encode(),
                Err(ProtocolError::InvalidValue(_))
            ));
        }
        let mut payload = vec![0, 3];
        payload.extend_from_slice(b"../");
        payload.extend_from_slice(&0_i16.to_be_bytes());
        assert_eq!(
            StreamFrame::decode(&frame(FrameTag::TimeZone, &payload)),
            Err(ProtocolError::InvalidValue("time zone name"))
        );
        let mut payload = vec![0, 0];
        payload.extend_from_slice(&(-900_i16).to_be_bytes());
        assert_eq!(
            StreamFrame::decode(&frame(FrameTag::TimeZone, &payload)),
            Err(ProtocolError::InvalidValue("time zone offset"))
        );
        assert_eq!(
            StreamFrame::decode(&frame(FrameTag::TimeZone, &[0, 0, 1])),
            Err(ProtocolError::Truncated(FrameTag::TimeZone))
        );
    }

    #[test]
    fn rgba_cursor_pixels_must_match_its_size() {
        let cursor = StreamFrame::Cursor {
            hot_x: 0,
            hot_y: 0,
            image: CursorImage::Rgba {
                width: 2,
                height: 2,
                pixels: vec![0; 15],
            },
        };
        assert_eq!(
            cursor.encode(),
            Err(ProtocolError::InvalidValue("cursor pixels"))
        );
        let payload = [1, 0, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0];
        assert_eq!(
            StreamFrame::decode(&frame(FrameTag::Cursor, &payload)),
            Err(ProtocolError::InvalidValue("cursor pixels"))
        );
    }

    #[test]
    fn decode_refuses_malformed_payloads() {
        let cases: [(FrameTag, &[u8], ProtocolError); 17] = [
            (
                FrameTag::Resize,
                &[0, 1, 0, 1, 0],
                ProtocolError::Truncated(FrameTag::Resize),
            ),
            (
                FrameTag::Resize,
                &[0, 1, 0, 1, 0x3f, 0x80, 0, 0, 9],
                ProtocolError::TrailingBytes(FrameTag::Resize),
            ),
            (
                FrameTag::Resize,
                &[0, 1, 0, 1, 0, 0, 0, 0],
                ProtocolError::InvalidValue("dpr"),
            ),
            (
                FrameTag::Resize,
                &[0, 1, 0, 1, 0x7f, 0xc0, 0, 0],
                ProtocolError::InvalidValue("dpr"),
            ),
            (
                FrameTag::Mode,
                &[3, 0, 0, 0],
                ProtocolError::InvalidValue("mode"),
            ),
            (
                FrameTag::Mode,
                &[0, 0, 0, 2],
                ProtocolError::InvalidValue("reason presence"),
            ),
            (
                FrameTag::Mode,
                &[0, 0, 2, 0xff, 0xfe, 0],
                ProtocolError::InvalidUtf8("actor_id"),
            ),
            (
                FrameTag::Mode,
                &[0, 0xff, 0xff, b'a'],
                ProtocolError::Truncated(FrameTag::Mode),
            ),
            (
                FrameTag::Video,
                &[0, 0, 0, 0, 0, 0, 0, 0, 2],
                ProtocolError::InvalidValue("keyframe"),
            ),
            (
                FrameTag::Cursor,
                &[2, 0, 0, 0, 0],
                ProtocolError::InvalidValue("cursor kind"),
            ),
            (
                FrameTag::Input,
                &[0x7f],
                ProtocolError::InvalidValue("input kind"),
            ),
            (
                FrameTag::Input,
                &[INPUT_POINTER_DOWN, 0, 0, 0, 0, 3],
                ProtocolError::InvalidValue("button"),
            ),
            (
                FrameTag::FileDrop,
                &[0, 0, 0, 0, 0, 0],
                ProtocolError::InvalidValue("path count"),
            ),
            (
                FrameTag::FileDrop,
                &[0, 0, 0, 0, 0, 65],
                ProtocolError::InvalidValue("path count"),
            ),
            (
                FrameTag::FileDrop,
                &[0, 0, 0, 0, 0, 2, 0, 1, b'a'],
                ProtocolError::Truncated(FrameTag::FileDrop),
            ),
            (FrameTag::Watch, &[2], ProtocolError::InvalidValue("active")),
            (
                FrameTag::Watch,
                &[1, 0],
                ProtocolError::TrailingBytes(FrameTag::Watch),
            ),
        ];
        for (tag, payload, error) in cases {
            assert_eq!(
                StreamFrame::decode(&frame(tag, payload)),
                Err(error),
                "{tag} {payload:?}"
            );
        }
    }
}
