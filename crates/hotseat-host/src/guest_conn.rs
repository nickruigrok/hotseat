//! The host's one connection to the guest inside a Seat.
//!
//! [`GuestConn::connect`] dials the guest until it answers with `Ready`.
//! After that a reader task dispatches what the guest sends: action and
//! file results to the callers waiting for them, stream frames to every
//! viewer (and a recorded Seat's replay), events to every listener, CDP
//! messages to their sessions; a writer task sends what the host has to
//! say. Either
//! failing closes the connection: callers still waiting hear
//! [`HostError::GuestDisconnected`], and viewers and listeners are told. A
//! guest that goes without the host stopping or pausing its Seat is lost:
//! listeners hear the Seat stopped.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use hotseat_proto::{
    ActionOutcome, BudgetedReceiver, BudgetedSender, ByteBudget, CdpTarget, ControlAction,
    FileOutcome, FrameTag, GuestMessage, HostMessage, MAX_CDP_QUEUED_BYTES, MAX_MESSAGE_LEN,
    Received, RpcError, SeatEvent, SeatMode, SeatStatus, StreamFrame, Viewport, budgeted_queue,
    charge_evicting, decode_guest_message, encode_host_message, largest_queue, rpc::CHANNEL_STREAM,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::driver::GuestTransport;
use crate::replay::ReplayTap;
use crate::{HostError, Result};

/// The header before every message's payload, `[u8 channel][u32 length]`.
/// A stream message's payload is the frame byte for byte, header included,
/// so viewers get it without re-encoding.
const MESSAGE_HEADER_LEN: usize = 5;
/// The header before every frame's payload, `[u8 tag][u32 length]`.
const FRAME_HEADER_LEN: usize = 5;
/// A video or audio frame's presentation time, first in its payload.
const MEDIA_TIME_LEN: usize = 8;
/// How long to wait after the first attempt to reach a guest still booting;
/// each wait doubles, up to [`MAX_RETRY_INTERVAL`], so a guest that comes up
/// fast is reached fast.
const FIRST_RETRY_INTERVAL: Duration = Duration::from_millis(1);
/// The longest wait between attempts to reach a guest still booting.
const MAX_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Bytes read from the guest at a time, at least.
const READ_CHUNK: usize = 64 * 1024;
/// Messages waiting for the writer; past this, senders wait.
const OUTGOING_QUEUE: usize = 256;
/// Stream frames a viewer may fall behind by before it skips ahead: a few
/// seconds of motion at most, as a viewer far behind is better off taking a
/// fresh screen than replaying a stale backlog.
pub(crate) const FRAME_BUFFER: usize = 16;
/// Events a listener may fall behind by before it misses some.
const EVENT_BUFFER: usize = 256;
/// How long an agent action or a file transfer may take.
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the guest may take to open a CDP session: finding the target
/// and connecting to it.
const CDP_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// CDP messages a session's client may fall behind by; past this the
/// session closes rather than hold up the guest's connection. Past
/// [`MAX_CDP_QUEUED_BYTES`] queued across the Seat's sessions, the session
/// holding the most closes.
const CDP_QUEUE: usize = 1024;
/// Why the host closes a CDP session whose client fell behind.
const FELL_BEHIND: &str = "the client fell behind";
/// The longest answer a vsock bridge gives to `CONNECT`, newline excluded:
/// `OK ` and a port.
const MAX_BRIDGE_REPLY: usize = 32;

/// What the guest said when it came up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuestReady {
    /// Its virtual screen.
    pub viewport: Viewport,
    /// Who drives it.
    pub mode: SeatMode,
}

/// What a viewer gets on joining the stream.
#[derive(Debug)]
pub struct StreamSubscription {
    /// The latest `Config`, `Mode` and `Cursor` frames, in that order, to
    /// send before anything else.
    pub initial: Vec<Bytes>,
    /// Every frame after them, encoded.
    pub frames: broadcast::Receiver<Bytes>,
}

/// The frames a viewer joining now needs before the live ones.
#[derive(Debug, Default)]
struct LatestFrames {
    config: Option<Bytes>,
    /// A `Mode` frame after the latest `Config`, which carries the mode
    /// itself.
    mode: Option<Bytes>,
    cursor: Option<Bytes>,
}

/// Connection lifecycle for attributing guest hang-ups strictly once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HangUp {
    Open,
    Expected,
    Lost,
}

/// Whether a guest connection is still open, closed on purpose, or lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnLiveness {
    /// Still connected.
    Open,
    /// Closed after the host asked for it (for instance while pausing).
    ExpectedClose,
    /// Closed unexpectedly: the guest crashed or its VM died.
    Lost,
}

/// What the guest answered a request with.
#[derive(Debug)]
enum Reply {
    Action(ActionOutcome),
    File(FileOutcome),
}

/// Something from a CDP session's target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpEvent {
    /// A message: a response or an event, JSON text.
    Message(String),
    /// The session closed, and why, if the guest said.
    Closed(Option<String>),
}

/// Why the guest didn't open a CDP session.
#[derive(Debug)]
struct CdpRefusal {
    code: Option<String>,
    reason: Option<String>,
}

/// Where one CDP session's messages go: its queue of messages from its
/// target. Dropping it closes the queue silently, as when the connection
/// closes.
#[derive(Debug)]
enum CdpRoute {
    /// Waiting for `CdpOpened`.
    Opening {
        opened: oneshot::Sender<Result<String, CdpRefusal>>,
        queue: BudgetedSender,
    },
    Open(BudgetedSender),
}

impl CdpRoute {
    fn queue(&self) -> &BudgetedSender {
        match self {
            Self::Opening { queue, .. } | Self::Open(queue) => queue,
        }
    }
}

#[derive(Debug)]
struct ConnState {
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    cdp: HashMap<u64, CdpRoute>,
    /// Closed sessions whose clients haven't drained their queued bytes
    /// yet, kept so budget pressure can drop their unread messages rather
    /// than evict live sessions.
    draining: Vec<BudgetedSender>,
    hang_up: HangUp,
    closed: bool,
}

#[derive(Debug)]
struct Shared {
    outgoing: mpsc::Sender<Vec<u8>>,
    state: Mutex<ConnState>,
    next_id: AtomicU64,
    latest: Mutex<LatestFrames>,
    frames: broadcast::Sender<Bytes>,
    events: broadcast::Sender<SeatEvent>,
    mode: watch::Sender<SeatMode>,
    viewport: watch::Sender<Viewport>,
    closed: watch::Sender<bool>,
    /// Incremented on real agent activity (executed actions, window changes,
    /// CDP commands), so viewers watching an active agent don't idle out even
    /// without sending input, while a still recorded Seat ticking its clock
    /// still idles out.
    agent_activity: watch::Sender<u64>,
    /// The bytes queued for every CDP session's client.
    cdp_budget: Arc<ByteBudget>,
    /// The Seat's replay, when it records one.
    tap: Option<ReplayTap>,
    /// How many viewers show the stream now ([`Watching`]).
    watchers: watch::Sender<usize>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Marks the connection closed, fails every request still waiting and
    /// closes every CDP session.
    fn close(&self) {
        self.end_replay();
        let waiting = {
            let mut state = lock(&self.state);
            state.closed = true;
            self.closed.send_replace(true);
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.cdp),
                std::mem::take(&mut state.draining),
            )
        };
        // Dropping the senders wakes each caller with an error.
        drop(waiting);
    }

    /// Ends the connection's segment of the replay: paused or gone, the
    /// Seat's time stops counting in it here.
    fn end_replay(&self) {
        if let Some(tap) = &self.tap {
            tap.end();
        }
    }

    async fn send(&self, message: &HostMessage) -> Result<()> {
        if *self.closed.borrow() {
            return Err(HostError::GuestDisconnected);
        }
        let bytes = encode_host_message(message)
            .map_err(|error| HostError::GuestProtocol(error.to_string()))?;
        self.outgoing
            .send(bytes)
            .await
            .map_err(|_| HostError::GuestDisconnected)
    }

    /// Asks the guest to close a CDP session without waiting: a guest too
    /// busy to take it keeps the session until its connection closes.
    fn close_cdp(&self, session: u64) {
        if let Ok(bytes) = encode_host_message(&HostMessage::CdpClose { session }) {
            let _ = self.outgoing.try_send(bytes);
        }
    }

    /// The guest went, by hanging up or failing: unless the host expected
    /// it, listeners hear the Seat stopped before the connection closes, so
    /// the event is among the last they get.
    fn lose(&self) {
        self.end_replay();
        let waiting = {
            let mut state = lock(&self.state);
            if state.hang_up == HangUp::Open {
                state.hang_up = HangUp::Lost;
                let _ = self.events.send(SeatEvent::StatusChanged {
                    status: SeatStatus::Stopped,
                });
            }
            state.closed = true;
            self.closed.send_replace(true);
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.cdp),
                std::mem::take(&mut state.draining),
            )
        };
        drop(waiting);
    }

    fn note_agent_activity(&self) {
        self.agent_activity.send_modify(|tick| {
            *tick = tick.wrapping_add(1);
        });
    }

    /// Hands the picture or sound frame at the front of `buffer` to viewers
    /// and the replay unread: nothing in it concerns the host, and it is
    /// most of the bytes. With no one to hand it to, it is skipped. True
    /// when it took one.
    fn pass_on(&self, buffer: &mut BytesMut) -> bool {
        let Some((tag, used)) = media_message(buffer) else {
            return false;
        };
        if (self.tap.is_none() || tag == FrameTag::Tile) && self.frames.receiver_count() == 0 {
            buffer.advance(used);
            return true;
        }
        let frame = buffer.split_to(used).freeze().slice(MESSAGE_HEADER_LEN..);
        if let Some(tap) = &self.tap {
            record_media(tap, tag, &frame);
        }
        // No viewer is no error.
        let _ = self.frames.send(frame);
        true
    }

    /// Takes the message `decode_guest_message` read from the front of
    /// `buffer`, `used` bytes long. Only a stream frame's bytes are kept, to
    /// pass on; the rest of `buffer` stays this connection's own, to read
    /// into again in place.
    fn dispatch(&self, message: GuestMessage, buffer: &mut BytesMut, used: usize) {
        if !matches!(message, GuestMessage::Stream(_)) {
            buffer.advance(used);
        }
        match message {
            GuestMessage::Stream(frame) => {
                let raw = buffer.split_to(used).freeze();
                self.stream(&frame, raw.slice(MESSAGE_HEADER_LEN..));
                if let Some(tap) = &self.tap {
                    tap.record(frame);
                }
            }
            GuestMessage::ActionResult { id, result } => self.reply(id, Reply::Action(result)),
            GuestMessage::FileResult { id, result } => self.reply(id, Reply::File(result)),
            GuestMessage::CdpOpened {
                session,
                target_url,
            } => self.cdp_opened(session, target_url),
            GuestMessage::CdpMessage { session, text } => self.cdp_message(session, text),
            GuestMessage::CdpClosed {
                session,
                code,
                reason,
            } => {
                let mut state = lock(&self.state);
                state.draining.retain(|queue| queue.queued_bytes() > 0);
                let route = state.cdp.remove(&session);
                match route {
                    Some(CdpRoute::Opening { opened, .. }) => {
                        drop(state);
                        let _ = opened.send(Err(CdpRefusal { code, reason }));
                    }
                    // The client hears why after what is queued for it; while
                    // bytes wait, keep the queue evictable under budget pressure.
                    Some(CdpRoute::Open(queue)) => {
                        queue.end(reason);
                        if queue.queued_bytes() > 0 {
                            state.draining.push(queue);
                        }
                    }
                    None => {}
                }
            }
            GuestMessage::Event { event } => {
                match &event {
                    SeatEvent::ModeChanged { to, .. } => {
                        self.mode.send_replace(*to);
                    }
                    SeatEvent::ActionPerformed { .. }
                    | SeatEvent::WindowChanged { .. }
                    | SeatEvent::HumanRequested { .. } => {
                        self.note_agent_activity();
                    }
                    SeatEvent::StatusChanged { .. } => {}
                }
                let _ = self.events.send(event);
            }
            GuestMessage::Ready { viewport, mode } => {
                self.viewport.send_replace(viewport);
                self.mode.send_replace(mode);
            }
        }
    }

    fn reply(&self, id: u64, reply: Reply) {
        if let Some(caller) = lock(&self.state).pending.remove(&id) {
            let _ = caller.send(reply);
        }
    }

    /// Hands a CDP session's `CdpOpened` to it. Out of order, or with no
    /// one waiting any more, the session closes.
    fn cdp_opened(&self, session: u64, target_url: String) {
        let mut state = lock(&self.state);
        let route = state.cdp.remove(&session);
        let opened = match route {
            Some(CdpRoute::Opening { opened, queue }) => opened
                .send(Ok(target_url))
                .is_ok()
                .then_some(CdpRoute::Open(queue)),
            Some(CdpRoute::Open(queue)) => {
                queue.close_and_clear(None);
                None
            }
            None => return,
        };
        if let Some(route) = opened {
            state.cdp.insert(session, route);
        } else {
            drop(state);
            self.close_cdp(session);
        }
    }

    /// Queues a CDP session's message for its client. A session whose
    /// client fell [`CDP_QUEUE`] messages behind closes; when the message
    /// doesn't fit in the Seat's byte budget, the session holding the most
    /// of it closes, whichever that is. Either way the closed session's
    /// queue is dropped at once, its bytes with it, and its client hears
    /// why next.
    fn cdp_message(&self, session: u64, text: String) {
        #[derive(PartialEq, Eq)]
        enum Victim {
            Draining,
            Open(u64),
        }

        let mut closed = Vec::new();
        {
            let mut state = lock(&self.state);
            state.draining.retain(|queue| queue.queued_bytes() > 0);
            let evict = |cdp: &mut HashMap<u64, CdpRoute>, closed: &mut Vec<u64>, id: u64| {
                if let Some(route) = cdp.remove(&id) {
                    tracing::warn!(session = id, "a CDP client fell behind; its session closes");
                    route.queue().close_and_clear(Some(FELL_BEHIND.to_owned()));
                    closed.push(id);
                }
            };
            match state.cdp.get(&session) {
                Some(CdpRoute::Open(queue)) if queue.has_room() => {
                    let target = Victim::Open(session);
                    let charged = charge_evicting(&self.cdp_budget, text, &target, || {
                        if let Some(index) = state
                            .draining
                            .iter()
                            .enumerate()
                            .map(|(index, queue)| (queue.queued_bytes(), std::cmp::Reverse(index)))
                            .filter(|&(bytes, _)| bytes > 0)
                            .max()
                            .map(|(_, std::cmp::Reverse(index))| index)
                        {
                            let queue = state.draining.swap_remove(index);
                            tracing::warn!(
                                "a closed CDP client's queue held the Seat's budget; \
                                 dropping its unread messages"
                            );
                            queue.close_and_clear(None);
                            return Some(Victim::Draining);
                        }
                        let queues = state.cdp.iter().map(|(&id, route)| (id, route.queue()));
                        let largest = largest_queue(queues, session)?;
                        evict(&mut state.cdp, &mut closed, largest);
                        Some(Victim::Open(largest))
                    });
                    match (charged, state.cdp.get(&session)) {
                        (Some(message), Some(CdpRoute::Open(queue))) => {
                            // Closed only by its client going, which closes
                            // the session itself.
                            let _ = queue.push(message);
                        }
                        (None, Some(_)) => evict(&mut state.cdp, &mut closed, session),
                        _ => {}
                    }
                }
                Some(CdpRoute::Open(_)) => evict(&mut state.cdp, &mut closed, session),
                // Before `CdpOpened`: the guest broke the session.
                Some(CdpRoute::Opening { .. }) => {
                    state.cdp.remove(&session);
                    closed.push(session);
                }
                None => {}
            }
        }
        for session in closed {
            self.close_cdp(session);
        }
    }

    /// Remembers what a joining viewer needs and passes the frame on. Both
    /// under one lock, so a viewer joining sees each frame exactly once:
    /// in its initial frames or live.
    fn stream(&self, frame: &StreamFrame, mut raw: Bytes) {
        if matches!(
            frame,
            StreamFrame::Config { .. } | StreamFrame::Mode { .. } | StreamFrame::Cursor { .. }
        ) {
            // Kept for joining viewers: a copy of its own, so it never holds
            // on to the larger read buffer it came in.
            raw = Bytes::copy_from_slice(&raw);
        }
        let mut latest = lock(&self.latest);
        match frame {
            StreamFrame::Config { viewport, mode, .. } => {
                latest.config = Some(raw.clone());
                latest.mode = None;
                self.viewport.send_replace(*viewport);
                self.mode.send_replace(*mode);
            }
            StreamFrame::Mode { mode, .. } => {
                latest.mode = Some(raw.clone());
                self.mode.send_replace(*mode);
            }
            StreamFrame::Cursor { .. } => latest.cursor = Some(raw.clone()),
            _ => {}
        }
        // No viewer is no error.
        let _ = self.frames.send(raw);
    }
}

/// One viewer counted as watching the stream while it is active; dropping
/// it stops counting it.
#[derive(Debug)]
pub struct Watching {
    watchers: watch::Sender<usize>,
    active: bool,
}

impl Watching {
    /// Counts the viewer while `active`, as its page is shown, and not
    /// while hidden. True when that changed whether it counts.
    pub fn set_active(&mut self, active: bool) -> bool {
        if active == self.active {
            return false;
        }
        self.active = active;
        self.watchers.send_modify(|count| {
            *count = if active {
                count.saturating_add(1)
            } else {
                count.saturating_sub(1)
            };
        });
        true
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

/// A live connection to one guest.
#[derive(Debug)]
pub struct GuestConn {
    shared: Arc<Shared>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Drop for GuestConn {
    fn drop(&mut self) {
        self.expect_hang_up();
        self.reader.abort();
        self.writer.abort();
        self.shared.close();
    }
}

impl GuestConn {
    /// Dials the guest until it answers with `Ready`, for up to `timeout`:
    /// a Seat still booting refuses or drops the connection.
    ///
    /// # Errors
    ///
    /// [`HostError::GuestTimeout`] when the guest isn't ready in time, and
    /// [`HostError::GuestProtocol`] when it answers with something else.
    pub async fn connect(
        transport: &GuestTransport,
        timeout: Duration,
    ) -> Result<(Self, GuestReady)> {
        Self::connect_recording(transport, timeout, None).await
    }

    /// As [`GuestConn::connect`], handing every video, audio and `Config`
    /// frame to `tap` as well, from the first one on.
    ///
    /// # Errors
    ///
    /// As [`GuestConn::connect`].
    pub async fn connect_recording(
        transport: &GuestTransport,
        timeout: Duration,
        tap: Option<ReplayTap>,
    ) -> Result<(Self, GuestReady)> {
        let (stream, ready, leftover) = tokio::time::timeout(timeout, dial_until_ready(transport))
            .await
            .map_err(|_| HostError::GuestTimeout)??;
        let (read, write) = stream.into_split();
        let (outgoing, queue) = mpsc::channel(OUTGOING_QUEUE);
        let shared = Arc::new(Shared {
            outgoing,
            state: Mutex::new(ConnState {
                pending: HashMap::new(),
                cdp: HashMap::new(),
                draining: Vec::new(),
                hang_up: HangUp::Open,
                closed: false,
            }),
            next_id: AtomicU64::new(1),
            latest: Mutex::new(LatestFrames::default()),
            frames: broadcast::channel(FRAME_BUFFER).0,
            events: broadcast::channel(EVENT_BUFFER).0,
            mode: watch::channel(ready.mode).0,
            viewport: watch::channel(ready.viewport).0,
            closed: watch::channel(false).0,
            agent_activity: watch::channel(0).0,
            cdp_budget: ByteBudget::new(MAX_CDP_QUEUED_BYTES),
            tap,
            watchers: watch::channel(0).0,
        });
        let reader = tokio::spawn(read_guest(read, leftover, Arc::clone(&shared)));
        let writer = tokio::spawn(write_host(write, queue, Arc::clone(&shared)));
        Ok((
            Self {
                shared,
                reader,
                writer,
            },
            ready,
        ))
    }

    /// Sends one message to the guest.
    ///
    /// # Errors
    ///
    /// [`HostError::GuestDisconnected`] once the connection closed, and
    /// [`HostError::GuestProtocol`] for a message that can't be encoded.
    pub async fn send(&self, message: &HostMessage) -> Result<()> {
        self.shared.send(message).await
    }

    /// Runs an agent action and waits for its outcome.
    ///
    /// # Errors
    ///
    /// [`HostError::GuestDisconnected`] when the connection closes first,
    /// and [`HostError::GuestTimeout`] when the guest takes too long.
    pub async fn act(&self, action: ControlAction) -> Result<ActionOutcome> {
        match self
            .request(|id| HostMessage::Action { id, action })
            .await?
        {
            Reply::Action(outcome) => Ok(outcome),
            Reply::File(_) => Err(answered_otherwise()),
        }
    }

    /// Writes the file at `path` under the Seat user's home, never over
    /// one already there when `no_replace`, or stages it for a drop when
    /// `drop`.
    ///
    /// # Errors
    ///
    /// As [`GuestConn::act`].
    pub async fn put_file(
        &self,
        path: String,
        data: Vec<u8>,
        no_replace: bool,
        drop: bool,
    ) -> Result<FileOutcome> {
        match self
            .request(|id| HostMessage::FilePut {
                id,
                path,
                data,
                no_replace,
                drop,
            })
            .await?
        {
            Reply::File(outcome) => Ok(outcome),
            Reply::Action(_) => Err(answered_otherwise()),
        }
    }

    /// Reads the file at `path` under the Seat user's home.
    ///
    /// # Errors
    ///
    /// As [`GuestConn::act`].
    pub async fn get_file(&self, path: String) -> Result<FileOutcome> {
        match self.request(|id| HostMessage::FileGet { id, path }).await? {
            Reply::File(outcome) => Ok(outcome),
            Reply::Action(_) => Err(answered_otherwise()),
        }
    }

    /// Opens a CDP session to `target`, or to the browser itself.
    ///
    /// # Errors
    ///
    /// [`HostError::Cdp`] when the guest can't open it, and as
    /// [`GuestConn::act`].
    pub async fn open_cdp(&self, target: Option<CdpTarget>) -> Result<CdpSession> {
        let session = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (opened, answer) = oneshot::channel();
        let (queue, incoming) = budgeted_queue(CDP_QUEUE);
        {
            let mut state = lock(&self.shared.state);
            if state.closed {
                return Err(HostError::GuestDisconnected);
            }
            state
                .cdp
                .insert(session, CdpRoute::Opening { opened, queue });
        }
        // Closes the session however this ends, unless it opens.
        let mut cdp = CdpSession {
            shared: Arc::clone(&self.shared),
            session,
            incoming,
            target_url: String::new(),
        };
        let answered = tokio::time::timeout(CDP_OPEN_TIMEOUT, async {
            self.send(&HostMessage::CdpOpen { session, target }).await?;
            answer.await.map_err(|_| HostError::GuestDisconnected)
        })
        .await
        .unwrap_or(Err(HostError::GuestTimeout))?;
        match answered {
            Ok(target_url) => {
                self.shared.note_agent_activity();
                cdp.target_url = target_url;
                Ok(cdp)
            }
            Err(CdpRefusal { code, reason }) => Err(HostError::Cdp {
                code: code.unwrap_or_else(|| "cdp_unavailable".to_owned()),
                message: reason.unwrap_or_else(|| "the browser's CDP isn't reachable".to_owned()),
            }),
        }
    }

    /// Sends the guest the request `make` builds with a fresh id, and waits
    /// for the answer with that id.
    async fn request(&self, make: impl FnOnce(u64) -> HostMessage) -> Result<Reply> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (caller, outcome) = oneshot::channel();
        {
            let mut state = lock(&self.shared.state);
            // Checked under the lock `Shared::close` takes, so an action is
            // either failed by it or never registered.
            if state.closed {
                return Err(HostError::GuestDisconnected);
            }
            state.pending.insert(id, caller);
        }
        // However this ends, answered, failed or cancelled with the caller,
        // the action stops waiting.
        let _waiting = Waiting {
            shared: &self.shared,
            id,
        };
        // The deadline covers the send too: a guest that stopped reading
        // fills the queue.
        let answered = tokio::time::timeout(ACTION_TIMEOUT, async {
            self.send(&make(id)).await?;
            outcome.await.map_err(|_| HostError::GuestDisconnected)
        })
        .await;
        answered.unwrap_or(Err(HostError::GuestTimeout))
    }

    /// Joins the live stream: the frames to start with, then every frame.
    /// The caller asks the guest for the whole screen with
    /// [`HostMessage::Refresh`] once it is ready to send.
    #[must_use]
    pub fn subscribe_stream(&self) -> StreamSubscription {
        let latest = lock(&self.shared.latest);
        let initial = [&latest.config, &latest.mode, &latest.cursor]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        StreamSubscription {
            initial,
            frames: self.shared.frames.subscribe(),
        }
    }

    /// Counts a viewer as watching the stream until it says it hides it
    /// ([`Watching::set_active`]) or the returned guard drops. The guest
    /// encodes the stream only while a viewer watches or the Seat records.
    #[must_use]
    pub fn watching(&self) -> Watching {
        self.shared
            .watchers
            .send_modify(|count| *count = count.saturating_add(1));
        Watching {
            watchers: self.shared.watchers.clone(),
            active: true,
        }
    }

    /// Every event from now on.
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<SeatEvent> {
        self.shared.events.subscribe()
    }

    /// Fires whenever the Seat reports agent activity (actions, window
    /// changes, or CDP traffic).
    #[must_use]
    pub fn subscribe_agent_activity(&self) -> watch::Receiver<u64> {
        self.shared.agent_activity.subscribe()
    }

    /// Tells listeners about something the host did, such as stopping the
    /// Seat.
    pub fn publish_event(&self, event: SeatEvent) {
        let _ = self.shared.events.send(event);
    }

    /// Who drives the Seat, as the guest last said.
    #[must_use]
    pub fn mode(&self) -> SeatMode {
        *self.shared.mode.borrow()
    }

    /// The Seat's screen, as the guest last said.
    #[must_use]
    pub fn viewport(&self) -> Viewport {
        *self.shared.viewport.borrow()
    }

    /// Waits up to `timeout` for the guest to say `mode` drives.
    ///
    /// # Errors
    ///
    /// [`HostError::GuestDisconnected`] when the connection closes first,
    /// and [`HostError::GuestTimeout`] when the guest doesn't say so in
    /// time.
    pub async fn wait_for_mode(&self, mode: SeatMode, timeout: Duration) -> Result<()> {
        let mut modes = self.shared.mode.subscribe();
        // The guard `wait_for` returns isn't `Send`: it is dropped inside.
        let confirmed = async { modes.wait_for(|current| *current == mode).await.is_ok() };
        tokio::select! {
            // A mode confirmed just before the guest went still counts.
            biased;
            confirmed = tokio::time::timeout(timeout, confirmed) => match confirmed {
                Ok(true) => Ok(()),
                Ok(false) => Err(HostError::GuestDisconnected),
                Err(_) => Err(HostError::GuestTimeout),
            },
            () = self.closed() => Err(HostError::GuestDisconnected),
        }
    }

    /// Whether the connection closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.shared.closed.borrow()
    }

    /// Whether the guest went without the host stopping or pausing the
    /// Seat: it crashed, or its VM died.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        lock(&self.shared.state).hang_up == HangUp::Lost
    }

    /// Reads whether the connection is open, closed as expected, or lost
    /// atomically under the connection state lock.
    #[must_use]
    pub(crate) fn liveness(&self) -> ConnLiveness {
        let state = lock(&self.shared.state);
        match (state.closed, state.hang_up) {
            (false, _) => ConnLiveness::Open,
            (true, HangUp::Lost) => ConnLiveness::Lost,
            (true, HangUp::Expected | HangUp::Open) => ConnLiveness::ExpectedClose,
        }
    }

    /// Tells the connection the host is stopping or pausing the Seat: the
    /// guest going after this is no loss, and the host tells listeners
    /// why itself.
    pub fn expect_hang_up(&self) {
        let mut state = lock(&self.shared.state);
        if state.hang_up == HangUp::Open {
            state.hang_up = HangUp::Expected;
        }
    }

    /// Claims the Seat's terminal `Stopped` event under the connection lock
    /// so `Stopped` is published strictly once and before `closed` becomes
    /// `true`.
    pub fn claim_stop(&self) {
        let mut state = lock(&self.shared.state);
        if state.hang_up == HangUp::Open {
            state.hang_up = HangUp::Expected;
            let _ = self.shared.events.send(SeatEvent::StatusChanged {
                status: SeatStatus::Stopped,
            });
        }
    }

    /// Reverses [`Self::expect_hang_up`] if a pause attempt failed; if the
    /// connection already closed meanwhile, reports the unexpected loss.
    pub fn cancel_expected_hang_up(&self) {
        let mut state = lock(&self.shared.state);
        if state.hang_up == HangUp::Expected {
            if state.closed {
                state.hang_up = HangUp::Lost;
                let _ = self.shared.events.send(SeatEvent::StatusChanged {
                    status: SeatStatus::Stopped,
                });
            } else {
                state.hang_up = HangUp::Open;
            }
        }
    }

    /// Resolves once the connection closes.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        until_closed(self.shared.closed.subscribe())
    }

    /// Closes the connection: waiting callers, viewers and listeners are
    /// told at once.
    pub fn close(&self) {
        self.expect_hang_up();
        self.reader.abort();
        self.shared.close();
    }

    /// Asks the guest to stop and waits up to `timeout` for it to hang up.
    pub async fn shut_down(&self, timeout: Duration) {
        self.expect_hang_up();
        let _ = tokio::time::timeout(timeout, async {
            if self.send(&HostMessage::Shutdown).await.is_ok() {
                self.closed().await;
            }
        })
        .await;
    }
}

fn answered_otherwise() -> HostError {
    HostError::GuestProtocol("the guest answered a request with another's result".to_owned())
}

/// One CDP session through the guest to a browser target. Dropping it
/// closes it.
#[derive(Debug)]
pub struct CdpSession {
    shared: Arc<Shared>,
    session: u64,
    incoming: BudgetedReceiver,
    target_url: String,
}

impl CdpSession {
    /// The target's `DevTools` URL on the Seat's loopback.
    #[must_use]
    pub fn target_url(&self) -> &str {
        &self.target_url
    }

    /// Sends the target a message.
    ///
    /// # Errors
    ///
    /// [`HostError::GuestDisconnected`] once the guest is gone, and
    /// [`HostError::GuestProtocol`] for a message too large to send.
    pub async fn send(&self, text: String) -> Result<()> {
        self.shared.note_agent_activity();
        self.shared
            .send(&HostMessage::CdpSend {
                session: self.session,
                text,
            })
            .await
    }

    /// The next thing from the target: its messages, then
    /// [`CdpEvent::Closed`] once if the guest or the host closed the
    /// session. `None` after that, or once the connection closed and
    /// everything before was taken.
    pub async fn recv(&mut self) -> Option<CdpEvent> {
        Some(match self.incoming.recv().await? {
            Received::Message(message) => CdpEvent::Message(message.into_text()),
            Received::Closed(reason) => CdpEvent::Closed(reason),
        })
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        let route = lock(&self.shared.state).cdp.remove(&self.session);
        if route.is_some() {
            self.shared.close_cdp(self.session);
        }
    }
}

/// An action waiting for its outcome; dropping it forgets the action.
struct Waiting<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        lock(&self.shared.state).pending.remove(&self.id);
    }
}

/// Resolves once `closed` is `true`.
async fn until_closed(mut closed: watch::Receiver<bool>) {
    // The guard `wait_for` returns isn't `Send`: it is dropped here, inside.
    let _ = closed.wait_for(|closed| *closed).await;
}

/// Connects and reads `Ready`, again and again until the guest is up.
async fn dial_until_ready(
    transport: &GuestTransport,
) -> Result<(UnixStream, GuestReady, BytesMut)> {
    let mut retry = FIRST_RETRY_INTERVAL;
    loop {
        match open(transport).await {
            Ok(mut stream) => {
                if let Some((ready, leftover)) = read_ready(&mut stream).await? {
                    return Ok((stream, ready, leftover));
                }
                tracing::debug!("the guest hung up before it was ready; dialing again");
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(HostError::GuestProtocol(error.to_string()));
            }
            Err(error) => tracing::trace!(%error, "the guest isn't listening yet"),
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY_INTERVAL);
    }
}

/// Reads the guest's first message, which must be `Ready`. `None` when the
/// connection closes first, as a bridge to a guest still booting does.
async fn read_ready(stream: &mut UnixStream) -> Result<Option<(GuestReady, BytesMut)>> {
    let mut buffer = BytesMut::new();
    loop {
        match decode_guest_message(&buffer) {
            Ok((GuestMessage::Ready { viewport, mode }, used)) => {
                let _ = buffer.split_to(used);
                return Ok(Some((GuestReady { viewport, mode }, buffer)));
            }
            Ok(_) => {
                return Err(HostError::GuestProtocol(
                    "the guest spoke before it was ready".to_owned(),
                ));
            }
            Err(RpcError::Incomplete { .. }) => {}
            Err(error) => return Err(HostError::GuestProtocol(error.to_string())),
        }
        buffer.reserve(READ_CHUNK);
        match stream.read_buf(&mut buffer).await {
            Ok(0) | Err(_) => return Ok(None),
            Ok(_) => {}
        }
    }
}

/// The frame's tag and the length of the complete stream message at the
/// front of `buffer` when it carries a tile, video or audio frame whose own
/// length agrees with the message's and whose fixed fields
/// `StreamFrame::decode` would take, so it reaches a viewer framed as it
/// would decoded. Any other message is decoded, and a bad one closes the
/// guest as ever.
fn media_message(buffer: &[u8]) -> Option<(FrameTag, usize)> {
    let (&[channel, len @ ..], rest) = buffer.split_first_chunk::<MESSAGE_HEADER_LEN>()?;
    let len = usize::try_from(u32::from_be_bytes(len)).ok()?;
    if channel != CHANNEL_STREAM || len > MAX_MESSAGE_LEN {
        return None;
    }
    let (&[tag, inner @ ..], payload) = rest.get(..len)?.split_first_chunk::<FRAME_HEADER_LEN>()?;
    let inner = usize::try_from(u32::from_be_bytes(inner)).ok()?;
    // A tile's position and size, a video's timestamp and keyframe flag,
    // an audio frame's timestamp.
    let tag = FrameTag::try_from(tag).ok()?;
    let fixed = match tag {
        FrameTag::Tile | FrameTag::Audio => payload.len() >= 8,
        FrameTag::Video => matches!(payload.get(MEDIA_TIME_LEN), Some(0 | 1)),
        _ => false,
    };
    (fixed && inner.checked_add(FRAME_HEADER_LEN) == Some(len))
        .then_some((tag, MESSAGE_HEADER_LEN + len))
}

/// Hands a video or audio frame, header included, whose fixed fields
/// [`media_message`] checked, to `tap` as a slice of it: its time, then a
/// video frame's keyframe flag, then the H.264 or Opus to the end.
fn record_media(tap: &ReplayTap, tag: FrameTag, frame: &Bytes) {
    let time = FRAME_HEADER_LEN..FRAME_HEADER_LEN + MEDIA_TIME_LEN;
    let Some(ts_us) = frame
        .get(time.clone())
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_be_bytes)
    else {
        return;
    };
    match tag {
        // After the keyframe flag.
        FrameTag::Video if frame.len() > time.end => tap.video(ts_us, frame.slice(time.end + 1..)),
        FrameTag::Audio => tap.audio(ts_us, frame.slice(time.end..)),
        _ => {}
    }
}

async fn read_guest(mut read: OwnedReadHalf, mut buffer: BytesMut, shared: Arc<Shared>) {
    loop {
        loop {
            if shared.pass_on(&mut buffer) {
                continue;
            }
            match decode_guest_message(&buffer) {
                Ok((message, used)) => shared.dispatch(message, &mut buffer, used),
                Err(RpcError::Incomplete { .. }) => break,
                Err(error) => {
                    tracing::warn!(%error, "the guest sent a bad message; closing its connection");
                    shared.lose();
                    return;
                }
            }
        }
        buffer.reserve(READ_CHUNK);
        match read.read_buf(&mut buffer).await {
            Ok(0) => {
                tracing::debug!("the guest hung up");
                break;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "reading from the guest failed");
                break;
            }
        }
    }
    shared.lose();
}

async fn write_host(
    mut write: OwnedWriteHalf,
    mut queue: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
) {
    let closed = until_closed(shared.closed.subscribe());
    tokio::pin!(closed);
    // The guest hears at once whether anyone watches, then each time that
    // changes: a recorded Seat always is, for its replay.
    let mut watchers = shared.watchers.subscribe();
    let mut told = None;
    loop {
        let watched = shared.tap.is_some() || *watchers.borrow_and_update() > 0;
        let message = if told == Some(watched) {
            tokio::select! {
                message = queue.recv() => {
                    let Some(message) = message else { break };
                    message
                }
                // `shared` holds the sender, so it never closes here.
                _ = watchers.changed() => continue,
                () = &mut closed => break,
            }
        } else {
            told = Some(watched);
            match encode_host_message(&HostMessage::SetWatched { watched }) {
                Ok(message) => message,
                Err(error) => {
                    tracing::warn!(%error, "couldn't encode a message for the guest");
                    continue;
                }
            }
        };
        if let Err(error) = write.write_all(&message).await {
            tracing::warn!(%error, "writing to the guest failed");
            shared.lose();
            break;
        }
    }
    let _ = write.shutdown().await;
}

/// Opens one connection to the guest. A bridge that answers with
/// something it shouldn't is [`io::ErrorKind::InvalidData`].
async fn open(transport: &GuestTransport) -> io::Result<UnixStream> {
    match transport {
        GuestTransport::Unix(path) => open_unix(path).await,
        GuestTransport::VsockUds { path, port } => open_vsock_uds(path, *port).await,
        GuestTransport::Vsock { cid, port } => open_vsock(*cid, *port).await,
    }
}

async fn open_unix(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path).await
}

/// Connects to the guest's vsock `port` through the VM's vsock socket at
/// `path`: `CONNECT <port>\n`, answered by `OK <host port>\n`. A bridge that
/// hangs up instead has no guest listening yet.
async fn open_vsock_uds(path: &Path, port: u32) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    // Byte by byte, so nothing of the guest's own bytes after it is taken.
    let mut reply = Vec::with_capacity(MAX_BRIDGE_REPLY);
    loop {
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        if reply.len() == MAX_BRIDGE_REPLY {
            return Err(bad_bridge_reply(&reply));
        }
        reply.push(byte);
    }
    let accepted = reply
        .strip_prefix(b"OK ")
        .and_then(|port| std::str::from_utf8(port).ok())
        .is_some_and(|port| {
            !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && port.parse::<u32>().is_ok()
        });
    if accepted {
        Ok(stream)
    } else {
        Err(bad_bridge_reply(&reply))
    }
}

fn bad_bridge_reply(reply: &[u8]) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the VM's vsock socket answered {:?} instead of OK",
            String::from_utf8_lossy(reply)
        ),
    )
}

#[cfg(target_os = "linux")]
async fn open_vsock(cid: u32, port: u32) -> io::Result<UnixStream> {
    let stream = tokio::task::spawn_blocking(move || vsock::connect(cid, port))
        .await
        .map_err(io::Error::other)??;
    UnixStream::from_std(stream)
}

#[cfg(not(target_os = "linux"))]
fn open_vsock(_cid: u32, _port: u32) -> impl Future<Output = io::Result<UnixStream>> {
    std::future::ready(Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "vsock needs Linux; libkrun bridges it to a Unix socket",
    )))
}

#[cfg(target_os = "linux")]
mod vsock {
    //! Connecting an `AF_VSOCK` socket: the one call `rustix` has no safe
    //! vsock address for.
    #![allow(unsafe_code)]

    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use rustix::net::{AddressFamily, SocketFlags, SocketType, socket_with};

    /// A connected, non-blocking stream to vsock `port` on `cid`.
    ///
    /// The descriptor is carried as a `UnixStream`: both are stream sockets
    /// read and written with the same calls, and only those are used.
    pub(super) fn connect(cid: u32, port: u32) -> io::Result<UnixStream> {
        let socket = socket_with(
            AddressFamily::VSOCK,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )?;
        let address = libc::sockaddr_vm {
            svm_family: libc::sa_family_t::try_from(libc::AF_VSOCK)
                .map_err(|_| io::ErrorKind::InvalidInput)?,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_zero: [0; 4],
        };
        let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_vm>())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: `socket` is an open socket this function owns; `address`
        // is a fully initialized `sockaddr_vm` that lives across the call,
        // and `len` is exactly its size, so the kernel reads only that
        // struct.
        let connected =
            unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), len) };
        if connected != 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = UnixStream::from(socket);
        stream.set_nonblocking(true)?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use hotseat_proto::encode_guest_message;
    use tokio::net::UnixListener;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-conn-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A VM's vsock socket that answers `CONNECT` with `reply` and then,
    /// when it is `OK`, says `Ready` for the guest.
    fn bridge(path: &Path, reply: &'static [u8]) -> JoinHandle<String> {
        let listener = UnixListener::bind(path).expect("binds");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = Vec::new();
            while !request.ends_with(b"\n") {
                request.push(stream.read_u8().await.expect("reads"));
            }
            stream.write_all(reply).await.expect("writes");
            if reply.starts_with(b"OK ") {
                let ready = encode_guest_message(&GuestMessage::Ready {
                    viewport: Viewport {
                        width: 800,
                        height: 600,
                        dpr: 2.0,
                    },
                    mode: SeatMode::Human,
                })
                .expect("encodes");
                stream.write_all(&ready).await.expect("writes");
                // Held open, as a guest would.
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest).await;
            }
            String::from_utf8(request).expect("utf-8")
        })
    }

    #[tokio::test]
    async fn a_vsock_bridge_connects_to_the_guests_port() {
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let bridge = bridge(&path, b"OK 1073741824\n");
        let transport = GuestTransport::VsockUds {
            path: path.clone(),
            port: 1024,
        };
        let (conn, ready) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        assert_eq!(
            ready,
            GuestReady {
                viewport: Viewport {
                    width: 800,
                    height: 600,
                    dpr: 2.0,
                },
                mode: SeatMode::Human,
            }
        );
        drop(conn);
        assert_eq!(bridge.await.expect("bridge"), "CONNECT 1024\n");
    }

    #[tokio::test]
    async fn a_vsock_bridge_that_answers_otherwise_is_refused() {
        for reply in [
            &b"NOPE\n"[..],
            b"OK\n",
            b"OK \n",
            b"OK port\n",
            b"OK 99999999999\n",
            b"ok 1\n",
            b"OK 1 2\n",
            b"OK 00000000000000000000000000000001\n",
        ] {
            let dir = Dir::new();
            let path = dir.0.join("vsock.sock");
            let _bridge = bridge(&path, reply);
            let transport = GuestTransport::VsockUds { path, port: 1024 };
            assert!(
                matches!(
                    GuestConn::connect(&transport, TIMEOUT).await,
                    Err(HostError::GuestProtocol(_))
                ),
                "{}",
                String::from_utf8_lossy(reply)
            );
        }
    }

    async fn write_guest(stream: &mut UnixStream, message: &GuestMessage) {
        let bytes = encode_guest_message(message).expect("encodes");
        stream.write_all(&bytes).await.expect("writes");
    }

    async fn read_host(stream: &mut UnixStream, buffer: &mut Vec<u8>) -> HostMessage {
        loop {
            match hotseat_proto::decode_host_message(buffer) {
                Ok((message, used)) => {
                    buffer.drain(..used);
                    return message;
                }
                Err(RpcError::Incomplete { .. }) => {}
                Err(error) => panic!("bad message: {error}"),
            }
            let mut chunk = vec![0; 4096];
            let read = stream.read(&mut chunk).await.expect("reads");
            assert_ne!(read, 0, "the host hung up");
            buffer.extend_from_slice(&chunk[..read]);
        }
    }

    #[tokio::test]
    async fn the_guest_hears_whether_anyone_watches_as_viewers_come_hide_and_go() {
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let (told, mut heard) = mpsc::unbounded_channel();
        let guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            loop {
                if let HostMessage::SetWatched { watched } =
                    read_host(&mut stream, &mut buffer).await
                {
                    told.send(watched).expect("the test listens");
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        let mut next = async || {
            tokio::time::timeout(TIMEOUT, heard.recv())
                .await
                .expect("in time")
                .expect("the guest")
        };
        assert!(!next().await, "nobody watches a new Seat");
        let mut first = conn.watching();
        assert!(next().await, "a viewer watches as it connects");
        let second = conn.watching();
        assert!(first.set_active(false), "hiding counts");
        assert!(!first.set_active(false), "hiding twice changes nothing");
        drop(second);
        assert!(!next().await, "the last shown viewer went");
        assert!(first.set_active(true));
        assert!(next().await, "a viewer shown again watches");
        guest.abort();
    }

    #[tokio::test]
    async fn a_cdp_client_that_falls_behind_hears_why_at_once() {
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        // A guest whose browser sends more than the client takes, which
        // returns the session the host then closes.
        let guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            loop {
                match read_host(&mut stream, &mut buffer).await {
                    HostMessage::CdpOpen { session, .. } => {
                        let opened = GuestMessage::CdpOpened {
                            session,
                            target_url: "ws://127.0.0.1:9222/devtools/page/A".to_owned(),
                        };
                        write_guest(&mut stream, &opened).await;
                        for n in 0..=CDP_QUEUE {
                            let text = n.to_string();
                            write_guest(&mut stream, &GuestMessage::CdpMessage { session, text })
                                .await;
                        }
                    }
                    HostMessage::CdpClose { session } => return (session, stream),
                    _ => {}
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        let mut session = conn.open_cdp(None).await.expect("opens");
        let (closed, _stream) = tokio::time::timeout(TIMEOUT, guest)
            .await
            .expect("in time")
            .expect("the guest");
        assert_eq!(closed, session.session);
        // What was queued for it went with the session: it hears why next.
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        assert_eq!(
            session.recv().await,
            Some(CdpEvent::Closed(Some(FELL_BEHIND.to_owned())))
        );
        assert_eq!(session.recv().await, None);
    }

    #[tokio::test]
    async fn a_cdp_client_that_falls_behind_gives_the_byte_budget_back_as_it_closes() {
        const MIB: usize = 1024 * 1024;
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let (close_tx, mut close_rx) = mpsc::unbounded_channel();
        // A guest whose browser sends the first session 1 MiB messages, far
        // fewer than its count of them but more bytes than the Seat's
        // budget, and the second one message of 3 MiB.
        let _guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            let mut opened = 0;
            loop {
                match read_host(&mut stream, &mut buffer).await {
                    HostMessage::CdpOpen { session, .. } => {
                        opened += 1;
                        let reply = GuestMessage::CdpOpened {
                            session,
                            target_url: "ws://127.0.0.1:9222/devtools/browser/x".to_owned(),
                        };
                        write_guest(&mut stream, &reply).await;
                        let (count, size) = if opened == 1 { (24, MIB) } else { (1, 3 * MIB) };
                        for _ in 0..count {
                            let text = "x".repeat(size);
                            write_guest(&mut stream, &GuestMessage::CdpMessage { session, text })
                                .await;
                        }
                    }
                    HostMessage::CdpClose { session } => {
                        let _ = close_tx.send(session);
                    }
                    _ => {}
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        let mut slow = conn.open_cdp(None).await.expect("opens");
        let session = tokio::time::timeout(TIMEOUT, close_rx.recv())
            .await
            .expect("in time")
            .expect("a close");
        assert_eq!(session, slow.session, "the slow session closes");
        // What it held went with it, at once: it hears why next.
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        assert_eq!(
            slow.recv().await,
            Some(CdpEvent::Closed(Some(FELL_BEHIND.to_owned())))
        );

        // With the budget back, a healthy client gets messages as large.
        let mut healthy = conn.open_cdp(None).await.expect("opens");
        let Some(CdpEvent::Message(text)) = healthy.recv().await else {
            panic!("expected a message");
        };
        assert_eq!(text.len(), 3 * MIB);
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        drop(healthy);

        // A client that goes with a message untaken gives its bytes back.
        let untaken = conn.open_cdp(None).await.expect("opens");
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while conn.shared.cdp_budget.used() < 3 * MIB {
            assert!(tokio::time::Instant::now() < deadline, "nothing arrived");
            tokio::task::yield_now().await;
        }
        drop(untaken);
        assert_eq!(conn.shared.cdp_budget.used(), 0);
    }

    #[tokio::test]
    async fn a_slow_cdp_client_gives_way_to_a_healthy_one_when_the_budget_is_full() {
        const MIB: usize = 1024 * 1024;
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let (close_tx, mut close_rx) = mpsc::unbounded_channel();
        // A guest whose browser sends the first session the whole budget in
        // 1 MiB messages, then the second three messages as large.
        let _guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            let mut opened = 0;
            loop {
                match read_host(&mut stream, &mut buffer).await {
                    HostMessage::CdpOpen { session, .. } => {
                        opened += 1;
                        let reply = GuestMessage::CdpOpened {
                            session,
                            target_url: "ws://127.0.0.1:9222/devtools/browser/x".to_owned(),
                        };
                        write_guest(&mut stream, &reply).await;
                        let count = if opened == 1 {
                            MAX_CDP_QUEUED_BYTES / MIB
                        } else {
                            3
                        };
                        for _ in 0..count {
                            let text = "x".repeat(MIB);
                            write_guest(&mut stream, &GuestMessage::CdpMessage { session, text })
                                .await;
                        }
                    }
                    HostMessage::CdpClose { session } => {
                        let _ = close_tx.send(session);
                    }
                    _ => {}
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        // The slow client takes nothing. Its messages come before the
        // second session opens, so they fill the budget first.
        let mut slow = conn.open_cdp(None).await.expect("opens");
        let mut healthy = conn.open_cdp(None).await.expect("opens");
        let closed = tokio::time::timeout(TIMEOUT, close_rx.recv())
            .await
            .expect("in time")
            .expect("a close");
        assert_eq!(closed, slow.session, "the session holding the most closes");
        assert!(conn.shared.cdp_budget.used() <= 3 * MIB);
        assert_eq!(
            slow.recv().await,
            Some(CdpEvent::Closed(Some(FELL_BEHIND.to_owned())))
        );
        // The healthy one gets every message, uninterrupted.
        for _ in 0..3 {
            let Some(CdpEvent::Message(text)) = healthy.recv().await else {
                panic!("expected a message");
            };
            assert_eq!(text.len(), MIB);
        }
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        assert!(close_rx.try_recv().is_err(), "only the slow session closed");
        drop(healthy);
    }

    #[tokio::test]
    async fn a_closed_slow_cdp_client_cannot_pin_the_budget_for_a_healthy_one() {
        const MIB: usize = 1024 * 1024;
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let (close_tx, mut close_rx) = mpsc::unbounded_channel();
        // The first session fills the whole budget and is then closed by
        // the guest before its slow client reads anything; the second
        // session then receives 3 MiB.
        let _guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            let mut opened = 0;
            loop {
                match read_host(&mut stream, &mut buffer).await {
                    HostMessage::CdpOpen { session, .. } => {
                        opened += 1;
                        let reply = GuestMessage::CdpOpened {
                            session,
                            target_url: "ws://127.0.0.1:9222/devtools/browser/x".to_owned(),
                        };
                        write_guest(&mut stream, &reply).await;
                        if opened == 1 {
                            for _ in 0..(MAX_CDP_QUEUED_BYTES / MIB) {
                                let text = "x".repeat(MIB);
                                write_guest(
                                    &mut stream,
                                    &GuestMessage::CdpMessage { session, text },
                                )
                                .await;
                            }
                            write_guest(
                                &mut stream,
                                &GuestMessage::CdpClosed {
                                    session,
                                    code: Some("target_closed".to_owned()),
                                    reason: Some("the page went away".to_owned()),
                                },
                            )
                            .await;
                        } else {
                            for _ in 0..3 {
                                let text = "y".repeat(MIB);
                                write_guest(
                                    &mut stream,
                                    &GuestMessage::CdpMessage { session, text },
                                )
                                .await;
                            }
                        }
                    }
                    HostMessage::CdpClose { session } => {
                        let _ = close_tx.send(session);
                    }
                    _ => {}
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        let mut slow = conn.open_cdp(None).await.expect("opens");
        // Wait until the slow session's queue is full and closed (draining).
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while conn.shared.cdp_budget.used() < MAX_CDP_QUEUED_BYTES
            || !lock(&conn.shared.state).cdp.is_empty()
        {
            assert!(tokio::time::Instant::now() < deadline, "never drained");
            tokio::task::yield_now().await;
        }
        let mut healthy = conn.open_cdp(None).await.expect("opens");
        for _ in 0..3 {
            let Some(CdpEvent::Message(text)) = tokio::time::timeout(TIMEOUT, healthy.recv())
                .await
                .expect("in time")
            else {
                panic!("expected a message");
            };
            assert_eq!(text.len(), MIB);
        }
        // The draining slow session gave back its unread bytes, kept its
        // original close reason, and didn't trigger a redundant CdpClose.
        assert_eq!(
            slow.recv().await,
            Some(CdpEvent::Closed(Some("the page went away".to_owned())))
        );
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        assert!(
            close_rx.try_recv().is_err(),
            "already-closed session needs no CdpClose"
        );
        drop(healthy);
    }

    #[tokio::test]
    async fn smaller_draining_queues_are_evicted_before_a_larger_live_session() {
        const MIB: usize = 1024 * 1024;
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let (close_tx, mut close_rx) = mpsc::unbounded_channel();
        // Sessions 1..=4 each hold 3 MiB (12 MiB total) and close unread.
        // Session 5 stays live holding 4 MiB, then receives 2 MiB more: a
        // draining queue must give way before the live session is touched.
        let _guest = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            };
            write_guest(&mut stream, &ready).await;
            let mut buffer = Vec::new();
            let mut opened = 0;
            loop {
                match read_host(&mut stream, &mut buffer).await {
                    HostMessage::CdpOpen { session, .. } => {
                        opened += 1;
                        let target_url = "ws://127.0.0.1:9222/devtools/browser/x".to_owned();
                        write_guest(
                            &mut stream,
                            &GuestMessage::CdpOpened {
                                session,
                                target_url,
                            },
                        )
                        .await;
                        let sizes: &[usize] = if opened <= 4 { &[3] } else { &[4, 2] };
                        for &mb in sizes {
                            let text = "x".repeat(mb * MIB);
                            write_guest(&mut stream, &GuestMessage::CdpMessage { session, text })
                                .await;
                        }
                        if opened <= 4 {
                            let closed = GuestMessage::CdpClosed {
                                session,
                                code: Some("target_closed".to_owned()),
                                reason: Some("closed".to_owned()),
                            };
                            write_guest(&mut stream, &closed).await;
                        }
                    }
                    HostMessage::CdpClose { session } => {
                        let _ = close_tx.send(session);
                    }
                    _ => {}
                }
            }
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        let mut draining = Vec::new();
        for _ in 0..4 {
            draining.push(conn.open_cdp(None).await.expect("opens"));
        }
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while conn.shared.cdp_budget.used() < 12 * MIB || !lock(&conn.shared.state).cdp.is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "never drained");
            tokio::task::yield_now().await;
        }
        // Live session holds 4 MiB (larger than each 3 MiB draining queue)
        // and receives 2 MiB more: wait until a draining queue had to give way.
        let mut live = conn.open_cdp(None).await.expect("opens");
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while lock(&conn.shared.state).draining.len() == 4 {
            assert!(tokio::time::Instant::now() < deadline, "never evicted");
            tokio::task::yield_now().await;
        }
        assert_eq!(lock(&conn.shared.state).draining.len(), 3);
        for expected in [4 * MIB, 2 * MIB] {
            let Some(CdpEvent::Message(text)) = tokio::time::timeout(TIMEOUT, live.recv())
                .await
                .expect("in time")
            else {
                panic!("expected live message");
            };
            assert_eq!(text.len(), expected);
        }
        assert!(close_rx.try_recv().is_err(), "live session stayed open");
        drop(draining);
        assert_eq!(conn.shared.cdp_budget.used(), 0);
        drop(live);
    }

    /// A stream message carrying a frame of `tag` with `payload`, framed
    /// as the guest frames it however malformed the payload.
    fn media(tag: FrameTag, payload: &[u8]) -> Vec<u8> {
        let inner = u32::try_from(payload.len()).expect("fits");
        let mut frame = vec![tag as u8];
        frame.extend_from_slice(&inner.to_be_bytes());
        frame.extend_from_slice(payload);
        let len = u32::try_from(frame.len()).expect("fits");
        let mut message = vec![CHANNEL_STREAM];
        message.extend_from_slice(&len.to_be_bytes());
        message.extend_from_slice(&frame);
        message
    }

    #[tokio::test]
    async fn a_malformed_picture_or_sound_frame_closes_the_guest_as_any_bad_message() {
        let tile = StreamFrame::Tile {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
            webp: vec![9],
        };
        let mut video = vec![0; 8];
        video.push(2);
        for bad in [
            media(FrameTag::Tile, &[0; 7]),
            media(FrameTag::Video, &[0; 8]),
            media(FrameTag::Video, &video),
            media(FrameTag::Audio, &[0; 7]),
        ] {
            let dir = Dir::new();
            let path = dir.0.join("vsock.sock");
            let listener = UnixListener::bind(&path).expect("binds");
            let sent = tile.clone();
            let guest = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accepts");
                let mut request = [0; "CONNECT 7\n".len()];
                stream.read_exact(&mut request).await.expect("reads");
                stream.write_all(b"OK 5\n").await.expect("writes");
                write_guest(
                    &mut stream,
                    &GuestMessage::Ready {
                        viewport: Viewport::default(),
                        mode: SeatMode::Agent,
                    },
                )
                .await;
                write_guest(&mut stream, &GuestMessage::Stream(sent)).await;
                stream.write_all(&bad).await.expect("writes");
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest).await;
            });
            let transport = GuestTransport::VsockUds { path, port: 7 };
            let (conn, _) = GuestConn::connect(&transport, TIMEOUT)
                .await
                .expect("connects");
            let mut frames = conn.subscribe_stream().frames;
            let shown = tokio::time::timeout(TIMEOUT, frames.recv())
                .await
                .expect("in time")
                .expect("a frame");
            assert_eq!(
                StreamFrame::decode(&shown).expect("decodes").0,
                tile,
                "a good frame passes"
            );
            tokio::time::timeout(TIMEOUT, conn.closed())
                .await
                .expect("the bad frame closes the guest");
            assert!(conn.is_lost());
            guest.abort();
        }
    }

    #[tokio::test]
    async fn a_vsock_bridge_with_no_guest_yet_is_dialed_again() {
        let dir = Dir::new();
        let path = dir.0.join("vsock.sock");
        let listener = UnixListener::bind(&path).expect("binds");
        let bridge = tokio::spawn(async move {
            // The first connection finds no guest: the bridge hangs up.
            drop(listener.accept().await.expect("accepts"));
            let (mut stream, _) = listener.accept().await.expect("accepts");
            let mut request = [0; "CONNECT 7\n".len()];
            stream.read_exact(&mut request).await.expect("reads");
            stream.write_all(b"OK 5\n").await.expect("writes");
            let ready = encode_guest_message(&GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            })
            .expect("encodes");
            stream.write_all(&ready).await.expect("writes");
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        });
        let transport = GuestTransport::VsockUds { path, port: 7 };
        let (conn, ready) = GuestConn::connect(&transport, TIMEOUT)
            .await
            .expect("connects");
        assert_eq!(ready.mode, SeatMode::Agent);
        drop(conn);
        bridge.await.expect("bridge");
    }
}
