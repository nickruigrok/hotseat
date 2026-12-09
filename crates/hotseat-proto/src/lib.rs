//! Wire types shared by the Hotseat host, the guest inside each Seat, and
//! clients.
//!
//! - [`seat`]: the JSON types of the host's HTTP, event and MCP APIs.
//! - [`frame`]: the binary frames of a Seat's live stream
//!   (`WS /v1/seats/:id/stream`), which `@hotseat/viewer` reads and writes
//!   byte for byte.
//! - [`rpc`]: the messages between the host and the guest inside a Seat.
//! - [`files`]: the paths of files moved in and out of a Seat.
//! - [`budget`]: the byte budget the host and the guest each hold a Seat's
//!   CDP queues to, and those queues.

pub mod budget;
pub mod files;
pub mod frame;
pub mod rpc;
pub mod seat;

pub use budget::{
    Budgeted, BudgetedReceiver, BudgetedSender, ByteBudget, Received, Rejected, budgeted_queue,
    charge_evicting, largest_queue,
};
pub use files::{
    InvalidFilePath, MAX_FILE_BYTES, MAX_FILE_PATH_LEN, MAX_FILE_SEGMENT_LEN, file_path_segments,
};
pub use frame::{CursorImage, FrameTag, InputEvent, MAX_PAYLOAD_LEN, ProtocolError, StreamFrame};
pub use rpc::{
    ActionData, ActionOutcome, FileOutcome, GuestMessage, HostMessage, MAX_CDP_MESSAGE_BYTES,
    MAX_CDP_QUEUED_BYTES, MAX_CDP_SESSIONS, MAX_MESSAGE_LEN, RpcError, WindowInfo,
    decode_guest_message, decode_host_message, encode_guest_message, encode_host_message,
};
pub use seat::{
    A11yBounds, A11yNode, A11yTree, CDP_METHOD_MAX_LEN, CDP_TARGET_MAX_LEN, CdpMethod, CdpTarget,
    ClickAction, ClickTarget, ColorScheme, ControlAction, CornerRadius, EgressPolicy, HexColor,
    InvalidCdpMethod, InvalidCdpTarget, InvalidClickAction, InvalidCornerRadius, InvalidHexColor,
    InvalidSeatId, Launch, MAX_CORNER_RADIUS, MouseButton, Point, Resources, SeatEvent, SeatId,
    SeatInfo, SeatMode, SeatSpec, SeatStatus, TaskbarPosition, Theme, ThemeConfig, ThemePalette,
    UpdateSeatSpec, Viewport, WindowChrome, WindowControlsPosition,
};
