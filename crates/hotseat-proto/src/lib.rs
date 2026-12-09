//! Wire types shared by the Hotseat host, the guest inside each Seat, and
//! clients.
//!
//! - [`seat`]: the JSON types of the host's HTTP, event and MCP APIs.
//! - [`frame`]: the binary frames of a Seat's live stream
//!   (`WS /v1/seats/:id/stream`), which `@hotseat/viewer` reads and writes
//!   byte for byte.
//! - [`rpc`]: the messages between the host and the guest inside a Seat.

pub mod frame;
pub mod rpc;
pub mod seat;

pub use frame::{CursorImage, FrameTag, InputEvent, MAX_PAYLOAD_LEN, ProtocolError, StreamFrame};
pub use rpc::{
    ActionData, ActionOutcome, GuestMessage, HostMessage, MAX_MESSAGE_LEN, RpcError, WindowInfo,
    decode_guest_message, decode_host_message, encode_guest_message, encode_host_message,
};
pub use seat::{
    A11yBounds, A11yNode, A11yTree, ClickAction, ClickTarget, ColorScheme, ControlAction,
    CornerRadius, EgressPolicy, HexColor, InvalidClickAction, InvalidCornerRadius, InvalidHexColor,
    InvalidSeatId, Launch, MAX_CORNER_RADIUS, MouseButton, Point, Resources, SeatEvent, SeatId,
    SeatInfo, SeatMode, SeatSpec, SeatStatus, TaskbarPosition, Theme, ThemeConfig, ThemePalette,
    UpdateSeatSpec, Viewport, WindowChrome, WindowControlsPosition,
};
