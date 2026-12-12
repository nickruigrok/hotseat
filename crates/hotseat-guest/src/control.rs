//! The guest's link to the host, and the Seat session behind it.
//!
//! - [`serve`] is the I/O thread: a `current_thread` Tokio runtime on
//!   `epoll` (or `kqueue`), never `io_uring`. It accepts the host on a Unix
//!   socket or, on Linux, vsock, speaks [`hotseat_proto::rpc`], hands host
//!   messages to the compositor's thread and sends back what the compositor
//!   and the encoder produce.
//! - [`Session`] runs on the compositor's thread and turns host messages
//!   into desktop changes, every one through the [`Arbiter`].
//! - [`run`] wires the compositor, encoder and I/O threads together, and
//!   points the apps at the egress [`Bridge`] the I/O thread serves.
//!
//! Files, CDP sessions and waits never reach the compositor: the I/O
//! thread serves them itself, file I/O on Tokio's blocking pool, in any
//! mode. `cdp` and `a11y_tree` actions are the arbiter's like any other:
//! the [`Session`] admits them, then hands them back to the I/O thread as
//! an [`IoJob`], to run against the browser or the accessibility bus
//! without holding up the desktop. So does a ref click whose element must
//! be scrolled into view first: the I/O thread scrolls it, then hands the
//! click back as [`Command::Scrolled`], which the arbiter admits again.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::ops::ControlFlow;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, unbounded};
use hotseat_proto::{
    ActionData, ActionOutcome, BudgetedSender, ByteBudget, ClickAction, ClickTarget, ControlAction,
    FileOutcome, GuestMessage, HostMessage, InputEvent, Launch, MAX_CDP_QUEUED_BYTES,
    MAX_CDP_SESSIONS, MouseButton, Point, RpcError, SeatEvent, SeatMode, StreamFrame, Theme,
    Viewport, WaitMs, budgeted_queue, charge_evicting, decode_host_message, encode_guest_message,
    largest_queue,
};
use thiserror::Error;
#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{
    Receiver as MessageReceiver, Sender as MessageSender, UnboundedReceiver, UnboundedSender,
    channel,
};
use tokio::sync::{oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};

use crate::a11y::atspi::AtSpi;
use crate::a11y::{
    self, A11yBackend, A11yError, A11yRequest, Aim, Hidden, RefError, RefMap, WindowsOnly,
};
use crate::apps::AppSources;
use crate::arbiter::{Arbiter, ArbiterError, ModeTransition};
use crate::audio::AudioControl;
use crate::cdp::{self, Browser, DefaultTarget};
use crate::damage::Rect;
use crate::egress::{Bridge, Upstream};
use crate::encoder::{EncodeError, EncoderPipeline};
use crate::files::FilesRoot;
use crate::init::{self, AppLauncher, AppTimeZone, SeatUser};
use crate::mime;
use crate::portal::PortalHandle;
use crate::profile;
use crate::shell::wm::ToastKind;
use crate::shell::{DesktopDir, LockedTheme};
use crate::shell_ipc::{self, FileHandler, ShellInfo, ShellRequest, ShellResponse};
use crate::time_zone::TimeZone;
use crate::wayland::{
    Compositor, CompositorError, Desktop, DesktopDone, DesktopJob, DesktopJobs, LaunchRequest,
};
use crate::xwayland::{X11Socket, XWayland, XWaylandConfig};

/// Who the guest says ran an agent action.
const AGENT_ACTOR: &str = "agent";
/// The Wayland socket's name in the runtime directory.
const WAYLAND_SOCKET: &str = "wayland-0";
/// Bytes read from the host at a time.
const READ_CHUNK: usize = 64 * 1024;
/// The most messages waiting for the host. Past this the host isn't
/// reading: newer messages are dropped rather than held, and a dropped
/// action result closes the connection rather than leave the host waiting.
const MAX_QUEUED_MESSAGES: usize = 1024;
/// The most agent actions a connection may have run whose results haven't
/// gone back. Past this the guest stops reading the host until they have,
/// so a burst of actions waits in the host's socket and its results never
/// overflow the queue.
const MAX_IN_FLIGHT_ACTIONS: usize = 64;
/// How long to wait after the host's socket fails to accept, so a lasting
/// failure (no file descriptors left) doesn't spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// How long shutdown waits for the person's last choices to be saved.
const SAVE_TIMEOUT: Duration = Duration::from_secs(5);
/// The most messages a CDP session holds for the browser. Past this the
/// browser has fallen behind and the session closes; past
/// [`MAX_CDP_QUEUED_BYTES`] held for every session together, the session
/// holding the most closes.
const CDP_QUEUE: usize = 256;
/// The browser's flag naming its profile directory.
const USER_DATA_DIR: &str = "--user-data-dir";

/// The most pastes and drops waiting to be put on the desktop; past this
/// the worker is saturated and newer ones are refused rather than growing
/// memory without bound.
const MAX_QUEUED_DROPS: usize = 16;

/// What the I/O thread hands the compositor's thread.
#[derive(Debug)]
pub enum Command {
    /// The host connected: send it `Ready` and the whole screen.
    Connected,
    /// A message from the host.
    Host(HostMessage),
    /// A built-in app's request on the shell socket, answered on `1`.
    Shell(ShellRequest, oneshot::Sender<ShellResponse>),
    /// A paste or drop onto the desktop was done off-thread: show what it
    /// did.
    DesktopDone(DesktopDone),
    /// A ref click's element, scrolled into view: click it.
    Scrolled(Scrolled),
}

/// A ref click whose element the I/O thread scrolled into view, or
/// failed to.
#[derive(Debug)]
pub struct Scrolled {
    /// The host connection it came on.
    epoch: u64,
    /// The action's id.
    id: u64,
    unseen: Box<Unseen>,
    /// Where the click lands now.
    at: Result<Point, A11yError>,
}

/// A ref click on an element outside its window's visible client area.
#[derive(Debug, Clone)]
struct Unseen {
    click: ClickAction,
    element_ref: String,
    /// The element's window, and its frame and client area when the tree
    /// was read.
    window_id: String,
    rects: Option<(Rect, Rect)>,
    hidden: Hidden,
}

/// Where a click lands.
enum Landing {
    /// Here.
    At(Point),
    /// Nowhere until its element is scrolled into view.
    Unseen(Box<Unseen>),
}

/// An action the [`Session`] admitted, for the I/O thread to run.
#[derive(Debug, Clone)]
pub struct IoJob {
    /// The host connection it came on: a later one never hears of it.
    epoch: u64,
    /// The action's id.
    id: u64,
    /// The action.
    action: ControlAction,
    /// What running it takes.
    work: Work,
}

/// What an [`IoJob`] runs against.
#[derive(Debug, Clone)]
enum Work {
    /// A `cdp` action: the browser.
    Cdp,
    /// An `a11y_tree` action: `request` read through `backend`, its refs
    /// left in `refs` for clicks.
    A11y {
        request: A11yRequest,
        backend: Arc<dyn A11yBackend>,
        refs: Arc<Mutex<RefMap>>,
    },
    /// A ref click: its element scrolled into view through `backend`.
    Scroll {
        unseen: Box<Unseen>,
        backend: Arc<dyn A11yBackend>,
        arbiter: Arc<Arbiter>,
    },
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where the host connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A Unix socket at this path.
    Unix(PathBuf),
    /// A vsock port, for any host CID.
    #[cfg(target_os = "linux")]
    Vsock(u32),
}

/// A bound endpoint, not yet on the runtime.
#[derive(Debug)]
pub enum BoundEndpoint {
    /// A Unix socket.
    Unix(UnixListener),
    /// A vsock socket.
    #[cfg(target_os = "linux")]
    Vsock(OwnedFd),
}

impl Endpoint {
    /// Binds the endpoint, replacing a stale Unix socket.
    ///
    /// # Errors
    ///
    /// When it can't be bound.
    pub fn bind(&self) -> io::Result<BoundEndpoint> {
        match self {
            Self::Unix(path) => {
                match std::fs::remove_file(path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                let listener = UnixListener::bind(path)?;
                listener.set_nonblocking(true)?;
                Ok(BoundEndpoint::Unix(listener))
            }
            #[cfg(target_os = "linux")]
            Self::Vsock(port) => crate::vsock::listen(*port).map(BoundEndpoint::Vsock),
        }
    }
}

/// The I/O thread's ends of the channels to the other two threads.
#[derive(Debug)]
pub struct Link {
    /// To the compositor's thread.
    pub commands: Sender<Command>,
    /// Written to after each command, to wake the compositor's loop.
    pub wake: UnixStream,
    /// From the compositor's thread.
    pub messages: MessageReceiver<GuestMessage>,
    /// From the encoder thread.
    pub frames: Receiver<StreamFrame>,
    /// Notified by the encoder thread when `frames` has more.
    pub frames_ready: Arc<Notify>,
    /// Set when a message the host waits for (an action's result) didn't
    /// fit `messages`: the connection then closes at once instead.
    pub dropped_reply: Arc<watch::Sender<bool>>,
    /// Closed when the Seat shuts down: the thread stops at once, even in
    /// the middle of writing to a host that stopped reading.
    pub shutdown: watch::Receiver<()>,
    /// Reap exited children on `SIGCHLD`, as PID 1 must.
    pub reap_children: bool,
    /// The apps' way out, served beside the host's link until shutdown.
    pub egress: Option<Bridge>,
    /// Where files go to and come from.
    pub files: FilesRoot,
    /// The browser's `DevTools`.
    pub browser: Browser,
    /// The `cdp` and `a11y_tree` actions the session admitted.
    pub jobs: UnboundedReceiver<IoJob>,
    /// Bounded queue of pastes and drops onto the desktop, run one at a
    /// time off the compositor thread, if the guest serves a desktop.
    pub desktop_jobs: Option<MessageReceiver<DesktopJob>>,
    /// The built-in apps' shell socket, if the guest serves one.
    pub shell: Option<ShellSocket>,
}

/// The built-in apps' shell socket ([`crate::shell_ipc`]).
#[derive(Debug)]
pub struct ShellSocket {
    /// Bound, and non-blocking.
    pub listener: UnixListener,
    /// The apps' home, where themes set are saved.
    pub home: PathBuf,
    /// Who owns the saved theme, if not the guest's own user.
    pub user: Option<SeatUser>,
    /// The person's choices to save, from the compositor's thread.
    pub saves: watch::Receiver<Option<Theme>>,
}

/// Whether the host waits for `message`, so it may never be dropped.
fn awaited(message: &GuestMessage) -> bool {
    matches!(message, GuestMessage::Ready { .. }) || answers(message)
}

/// Whether `message` answers a request counted in [`InFlight`].
fn answers(message: &GuestMessage) -> bool {
    matches!(
        message,
        GuestMessage::ActionResult { .. } | GuestMessage::FileResult { .. }
    )
}

/// The agent actions a connection sent whose results haven't been written
/// back yet, up to [`MAX_IN_FLIGHT_ACTIONS`].
#[derive(Debug, Default)]
struct InFlight {
    count: Cell<usize>,
    replied: Notify,
}

impl InFlight {
    /// Waits for room for one more action, and takes it.
    async fn admit(&self) {
        while self.count.get() >= MAX_IN_FLIGHT_ACTIONS {
            self.replied.notified().await;
        }
        self.count.set(self.count.get() + 1);
    }

    /// An action's result went to the host.
    fn reply(&self) {
        self.count.set(self.count.get().saturating_sub(1));
        self.replied.notify_one();
    }
}

/// A connection's own tasks (file transfers, CDP sessions and commands),
/// aborted when it ends.
#[derive(Debug, Default)]
struct Tasks(RefCell<JoinSet<()>>);

impl Tasks {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
        let mut tasks = self.0.borrow_mut();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task)
    }
}

/// What a connection's requests are served with.
#[derive(Debug, Clone, Copy)]
struct Serving<'a> {
    files: &'a FilesRoot,
    browser: Browser,
    /// The connection's replies, written once `Ready` is.
    replies: &'a MessageSender<GuestMessage>,
    tasks: &'a Tasks,
}

/// Sends `command` to the compositor and wakes it; `false` when it is gone.
fn send(commands: &Sender<Command>, wake: &UnixStream, command: Command) -> bool {
    if commands.send(command).is_err() {
        return false;
    }
    // A full socket already holds a wake-up.
    while matches!(
        (&*wake).write(&[1]),
        Err(error) if error.kind() == io::ErrorKind::Interrupted
    ) {}
    true
}

/// Runs the I/O thread until the compositor stops: serves one host
/// connection at a time, and waits for the next when it drops.
///
/// # Errors
///
/// When the runtime can't start.
pub fn serve(endpoint: BoundEndpoint, link: Link) -> io::Result<()> {
    link.wake.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let saver = link
        .shell
        .as_ref()
        .map(|shell| shell_ipc::save_latest(shell.saves.clone(), shell.home.clone(), shell.user));
    runtime.block_on(async {
        let saver = saver.map(tokio::spawn);
        let result = serve_async(endpoint, link).await;
        // On a clean stop the compositor dropped the saves' sender first:
        // what a person chose last is written before the runtime stops,
        // unless the disk takes too long.
        if let Some(saver) = saver
            && result.is_ok()
            && tokio::time::timeout(SAVE_TIMEOUT, saver).await.is_err()
        {
            tracing::warn!("saving the desktop settings outlasted shutdown");
        }
        result
    })
}

async fn serve_async(endpoint: BoundEndpoint, link: Link) -> io::Result<()> {
    let listener = Listener::new(endpoint)?;
    let Link {
        commands,
        wake,
        mut messages,
        frames,
        frames_ready,
        dropped_reply,
        mut shutdown,
        reap_children,
        egress,
        files,
        browser,
        mut jobs,
        desktop_jobs,
        shell,
    } = link;
    let wake = Arc::new(wake);
    serve_shell(shell, &commands, &wake)?;
    serve_desktop_jobs(desktop_jobs, &commands, &wake)?;
    spawn_egress(egress, &shutdown);
    #[cfg(target_os = "linux")]
    tokio::spawn(signals(commands.clone(), wake.try_clone()?, reap_children));
    #[cfg(not(target_os = "linux"))]
    let _ = reap_children;
    let mut epoch = 0_u64;
    loop {
        // Nobody listens until the host connects: drop what comes out.
        let connection = loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(connection) => break connection,
                    Err(error) => {
                        tracing::warn!(%error, "accepting the host failed");
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                },
                message = messages.recv() => if message.is_none() {
                    return Ok(());
                },
                () = frames_ready.notified() => frames.try_iter().for_each(drop),
                Some(_) = jobs.recv() => {}
                _ = shutdown.changed() => return Ok(()),
            }
        };
        // What was queued for no one is stale: the new host starts at
        // `Ready`.
        frames.try_iter().for_each(drop);
        loop {
            match messages.try_recv() {
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        dropped_reply.send_replace(false);
        epoch = epoch.wrapping_add(1);
        if !send(&commands, &wake, Command::Connected) {
            return Ok(());
        }
        let in_flight = InFlight::default();
        let (replies_out, mut replies) = channel(MAX_QUEUED_MESSAGES);
        let tasks = Tasks::default();
        let serving = Serving {
            files: &files,
            browser,
            replies: &replies_out,
            tasks: &tasks,
        };
        let reading = read_host(&connection, &commands, &wake, &in_flight, serving);
        let jobs = run_jobs(&mut jobs, epoch, serving, (&commands, &wake));
        let writing = write_guest(
            &connection,
            &mut messages,
            &mut replies,
            Outgoing {
                frames: &frames,
                frames_ready: &frames_ready,
                in_flight: &in_flight,
                dropped_reply: &dropped_reply,
            },
        );
        // Writing first: on shutdown, what can still go out without
        // waiting does.
        tokio::select! {
            biased;
            result = writing => match result {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(%error, "writing to the host failed"),
            },
            result = reading => match result {
                Ok(()) => tracing::info!("the host disconnected"),
                Err(error) => tracing::warn!(%error, "the host connection failed"),
            },
            () = jobs => {}
            _ = shutdown.changed() => return Ok(()),
        }
    }
}

/// Serves the apps' loopback egress bridge until `shutdown`, if configured.
fn spawn_egress(egress: Option<Bridge>, shutdown: &watch::Receiver<()>) {
    let Some(bridge) = egress else {
        return;
    };
    let shutdown = shutdown.clone();
    tokio::spawn(async move {
        if let Err(error) = bridge.serve(shutdown).await {
            tracing::error!(%error, "the apps' egress bridge stopped");
        }
    });
}

/// Serves the built-in apps on `shell`, if the guest has one, each request
/// handed to the compositor's thread like the host's messages.
fn serve_shell(
    shell: Option<ShellSocket>,
    commands: &Sender<Command>,
    wake: &UnixStream,
) -> io::Result<()> {
    let Some(shell) = shell else {
        return Ok(());
    };
    let (commands, wake) = (commands.clone(), wake.try_clone()?);
    let listener = tokio::net::UnixListener::from_std(shell.listener)?;
    let ask: shell_ipc::Ask = Arc::new(move |request| {
        let (reply, answer) = oneshot::channel();
        send(&commands, &wake, Command::Shell(request, reply)).then_some(answer)
    });
    tokio::spawn(shell_ipc::serve(listener, ask));
    Ok(())
}

/// Runs pastes and drops onto the desktop one at a time on the blocking
/// pool, surviving transient host reconnects, and tells the compositor
/// what each did.
fn serve_desktop_jobs(
    jobs: Option<MessageReceiver<DesktopJob>>,
    commands: &Sender<Command>,
    wake: &UnixStream,
) -> io::Result<()> {
    let Some(mut jobs) = jobs else {
        return Ok(());
    };
    let (commands, wake) = (commands.clone(), wake.try_clone()?);
    tokio::spawn(async move {
        while let Some(job) = jobs.recv().await {
            match tokio::task::spawn_blocking(move || job.run()).await {
                Ok(done) => {
                    let _ = send(&commands, &wake, Command::DesktopDone(done));
                }
                Err(error) => {
                    tracing::warn!(%error, "a desktop paste or drop task failed");
                }
            }
        }
    });
    Ok(())
}

/// Runs the actions the session admitted for this connection, each on its
/// own task; those for an earlier connection are dropped. A scrolled ref
/// click goes back to the compositor's thread through `commands`, woken by
/// `wake`. Never returns: the jobs end with the connection.
async fn run_jobs(
    jobs: &mut UnboundedReceiver<IoJob>,
    epoch: u64,
    serving: Serving<'_>,
    (commands, wake): (&Sender<Command>, &Arc<UnixStream>),
) {
    while let Some(job) = jobs.recv().await {
        if job.epoch != epoch {
            continue;
        }
        let browser = serving.browser;
        let replies = serving.replies.clone();
        let (commands, wake) = (commands.clone(), Arc::clone(wake));
        let _ = serving.tasks.spawn(async move {
            let IoJob {
                id, action, work, ..
            } = job;
            let result = match work {
                Work::Cdp => run_cdp(browser, &action).await,
                Work::A11y {
                    request,
                    backend,
                    refs,
                } => read_a11y(request, backend, &refs).await,
                Work::Scroll {
                    unseen,
                    backend,
                    arbiter,
                } => {
                    let hidden = unseen.hidden.clone();
                    let check_action = action.clone();
                    let scroll = move || -> Result<Result<Point, A11yError>, ArbiterError> {
                        // Re-check mode through the arbiter right before issuing
                        // AT-SPI2 ScrollTo so a human takeover while this job
                        // was queued never moves the person's page; release the
                        // gate before blocking D-Bus I/O so takeover stays instant.
                        arbiter.dispatch_agent_action(&check_action, || ())?;
                        Ok(a11y::scroll_into_view(backend.as_ref(), &hidden))
                    };
                    let at = match tokio::task::spawn_blocking(scroll).await {
                        Ok(Ok(at)) => at,
                        Ok(Err(refused)) => {
                            let _ = replies
                                .send(GuestMessage::ActionResult {
                                    id,
                                    result: refusal(refused),
                                })
                                .await;
                            return;
                        }
                        Err(failure) => Err(A11yError(failure.to_string())),
                    };
                    let scrolled = Scrolled {
                        epoch,
                        id,
                        unseen,
                        at,
                    };
                    let _ = send(&commands, &wake, Command::Scrolled(scrolled));
                    return;
                }
            };
            let ran = matches!(result, ActionOutcome::Ok { .. });
            let answered = replies
                .send(GuestMessage::ActionResult { id, result })
                .await
                .is_ok();
            if answered && ran {
                let event = SeatEvent::ActionPerformed {
                    actor_id: AGENT_ACTOR.to_owned(),
                    action,
                };
                let _ = replies.send(GuestMessage::Event { event }).await;
            }
        });
    }
    std::future::pending::<()>().await;
}

/// Runs a `cdp` action against the browser.
async fn run_cdp(browser: Browser, action: &ControlAction) -> ActionOutcome {
    let ControlAction::Cdp {
        method,
        params,
        target,
    } = action
    else {
        return cdp_unavailable();
    };
    match browser.command(method, params, target.as_ref()).await {
        Ok(value) => ok(ActionData::Json { value }),
        Err(failure) => error(failure.code, failure.message),
    }
}

/// Reads an accessibility tree on the blocking pool, as the bus may be
/// slow, and leaves its refs in `refs` before the agent hears of them.
async fn read_a11y(
    request: A11yRequest,
    backend: Arc<dyn A11yBackend>,
    refs: &Mutex<RefMap>,
) -> ActionOutcome {
    let read = tokio::task::spawn_blocking(move || a11y::snapshot(backend.as_ref(), &request));
    match read.await {
        Ok((tree, map)) => {
            *lock(refs) = map;
            ok(ActionData::A11yTree { tree })
        }
        Err(failure) => error("a11y_unavailable", failure.to_string()),
    }
}

/// Answers a `wait` once it is over: on the I/O thread, so the desktop
/// carries on meanwhile. A connection that ends cancels it.
fn wait(serving: Serving<'_>, id: u64, ms: WaitMs) {
    let replies = serving.replies.clone();
    let _ = serving.tasks.spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::from(ms.millis()))).await;
        let result = ok(ActionData::Empty);
        let answered = replies
            .send(GuestMessage::ActionResult { id, result })
            .await
            .is_ok();
        // Reported like every other action that ran.
        if answered {
            let event = SeatEvent::ActionPerformed {
                actor_id: AGENT_ACTOR.to_owned(),
                action: ControlAction::Wait { ms },
            };
            let _ = replies.send(GuestMessage::Event { event }).await;
        }
    });
}

/// Serves a file transfer on the blocking pool and replies with its
/// outcome.
fn transfer(
    serving: Serving<'_>,
    id: u64,
    run: impl FnOnce(&FilesRoot) -> FileOutcome + Send + 'static,
) {
    let files = serving.files.clone();
    let replies = serving.replies.clone();
    let _ = serving.tasks.spawn(async move {
        let result = tokio::task::spawn_blocking(move || run(&files))
            .await
            .unwrap_or_else(|failure| FileOutcome::Err {
                code: "file_failed".to_owned(),
                message: failure.to_string(),
            });
        let _ = replies.send(GuestMessage::FileResult { id, result }).await;
    });
}

/// One CDP session: its queue for the browser target, and the task that
/// relays it.
#[derive(Debug)]
struct CdpSession {
    queue: BudgetedSender,
    relay: AbortHandle,
}

impl CdpSession {
    /// Stops the session at once: what is queued for the browser goes,
    /// giving its bytes back before this returns, and the relay is
    /// cancelled, even mid-send to a browser that stopped reading. Its
    /// task may run once more to drop, but holds nothing of the budget.
    fn stop(self) {
        self.queue.close_and_clear(None);
        self.relay.abort();
    }
}

/// The connection's CDP sessions, and the bytes queued for their browser
/// targets.
#[derive(Debug)]
struct CdpSessions {
    open: HashMap<u64, CdpSession>,
    budget: Arc<ByteBudget>,
}

impl Default for CdpSessions {
    fn default() -> Self {
        Self {
            open: HashMap::new(),
            budget: ByteBudget::new(MAX_CDP_QUEUED_BYTES),
        }
    }
}

impl CdpSessions {
    /// Opens `session` to `target`, unless [`MAX_CDP_SESSIONS`] are open.
    async fn open(
        &mut self,
        serving: Serving<'_>,
        session: u64,
        target: Option<hotseat_proto::CdpTarget>,
    ) {
        self.open.retain(|_, open| !open.queue.is_closed());
        self.close(session);
        if self.open.len() >= MAX_CDP_SESSIONS {
            let closed = GuestMessage::CdpClosed {
                session,
                code: Some("too_many_sessions".to_owned()),
                reason: Some(format!(
                    "at most {MAX_CDP_SESSIONS} CDP sessions are open at once"
                )),
            };
            let _ = serving.replies.send(closed).await;
            return;
        }
        let (queue, from_host) = budgeted_queue(CDP_QUEUE);
        let browser = serving.browser;
        let replies = serving.replies.clone();
        let relay = serving.tasks.spawn(async move {
            match browser
                .connect(target.as_ref(), DefaultTarget::Browser)
                .await
            {
                Ok((target_url, socket)) => {
                    let opened = GuestMessage::CdpOpened {
                        session,
                        target_url,
                    };
                    if replies.send(opened).await.is_ok() {
                        cdp::relay(socket, session, from_host, &replies).await;
                    }
                }
                Err(failure) => {
                    let closed = GuestMessage::CdpClosed {
                        session,
                        code: Some(failure.code.to_owned()),
                        reason: Some(failure.message),
                    };
                    let _ = replies.send(closed).await;
                }
            }
        });
        self.open.insert(session, CdpSession { queue, relay });
    }

    /// Passes `text` on to the session's target. A session whose browser
    /// has fallen [`CDP_QUEUE`] messages behind closes; when `text`
    /// doesn't fit in the byte budget, the session holding the most of it
    /// closes, whichever that is. A closed session stops at once
    /// ([`CdpSession::stop`]), and the host hears it was overloaded.
    async fn send(&mut self, serving: Serving<'_>, session: u64, text: String) {
        let Some(open) = self.open.get(&session) else {
            return;
        };
        if open.queue.is_closed() {
            // Its relay ended, and the host hears so from its task.
            self.open.remove(&session);
            return;
        }
        let mut overloaded = Vec::new();
        let open = &mut self.open;
        let mut evict = |open: &mut HashMap<u64, CdpSession>, id: u64| {
            if let Some(session) = open.remove(&id) {
                session.stop();
                overloaded.push(id);
            }
        };
        if open.get(&session).is_some_and(|open| open.queue.has_room()) {
            let charged = charge_evicting(&self.budget, text, &session, || {
                let queues = open.iter().map(|(&id, open)| (id, &open.queue));
                let largest = largest_queue(queues, session)?;
                evict(open, largest);
                Some(largest)
            });
            match (charged, open.get(&session)) {
                // Closed only by its relay ending, which the host hears of.
                (Some(message), Some(target)) => {
                    let _ = target.queue.push(message);
                }
                (None, Some(_)) => evict(open, session),
                _ => {}
            }
        } else {
            evict(open, session);
        }
        for session in overloaded {
            tracing::warn!(
                session,
                "a browser fell behind its CDP client; its session closes"
            );
            let closed = GuestMessage::CdpClosed {
                session,
                code: Some("overloaded".to_owned()),
                reason: Some("the browser fell behind the client".to_owned()),
            };
            let _ = serving.replies.send(closed).await;
        }
    }

    /// Stops `session` at once, as the host closed it.
    fn close(&mut self, session: u64) {
        if let Some(open) = self.open.remove(&session) {
            open.stop();
        }
    }
}

/// Reads host messages until the host hangs up, pausing while
/// [`MAX_IN_FLIGHT_ACTIONS`] actions and file transfers wait for their
/// results. Files and CDP sessions are served here; the rest goes to the
/// compositor.
async fn read_host(
    connection: &Connection,
    commands: &Sender<Command>,
    wake: &UnixStream,
    in_flight: &InFlight,
    serving: Serving<'_>,
) -> io::Result<()> {
    let mut sessions = CdpSessions::default();
    let mut buffer = Vec::new();
    let mut chunk = vec![0; READ_CHUNK];
    loop {
        let read = connection.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        let mut used = 0;
        loop {
            match decode_host_message(&buffer[used..]) {
                Ok((message, len)) => {
                    used += len;
                    match message {
                        HostMessage::FilePut {
                            id,
                            path,
                            data,
                            no_replace,
                            drop,
                        } => {
                            in_flight.admit().await;
                            transfer(serving, id, move |files| {
                                if drop {
                                    files.stage_drop(&path, &data, SystemTime::now())
                                } else {
                                    files.put(&path, &data, no_replace)
                                }
                            });
                        }
                        HostMessage::FileGet { id, path } => {
                            in_flight.admit().await;
                            transfer(serving, id, move |files| files.get(&path));
                        }
                        HostMessage::CdpOpen { session, target } => {
                            sessions.open(serving, session, target).await;
                        }
                        HostMessage::CdpSend { session, text } => {
                            sessions.send(serving, session, text).await;
                        }
                        HostMessage::CdpClose { session } => sessions.close(session),
                        HostMessage::Action {
                            id,
                            action: ControlAction::Wait { ms },
                        } => {
                            in_flight.admit().await;
                            wait(serving, id, ms);
                        }
                        message => {
                            if matches!(message, HostMessage::Action { .. }) {
                                in_flight.admit().await;
                            }
                            if !send(commands, wake, Command::Host(message)) {
                                return Ok(());
                            }
                        }
                    }
                }
                Err(RpcError::Incomplete { .. }) => break,
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            }
        }
        buffer.drain(..used);
    }
}

/// What [`write_guest`] sends besides the compositor's messages, and the
/// connection's bookkeeping.
#[derive(Debug, Clone, Copy)]
struct Outgoing<'a> {
    /// The encoder's stream frames.
    frames: &'a Receiver<StreamFrame>,
    /// Notified when `frames` has more.
    frames_ready: &'a Notify,
    /// Told of each action result written.
    in_flight: &'a InFlight,
    /// Set when an action's result was dropped.
    dropped_reply: &'a watch::Sender<bool>,
}

/// Writes what the compositor and encoder produce until the compositor
/// stops, which returns `Ok`. The host hears nothing before `Ready`: what
/// was meant for an earlier connection is dropped. Video starts at a
/// keyframe, so the host's decoder never gets a frame it can't decode.
///
/// Messages go first, and at most one stream frame between them, so a
/// steady stream of video and audio never holds back an action's result
/// or a mode change. When an action's result was dropped because the host
/// stopped reading, the connection fails at once, even mid-write, instead
/// of carrying on without it: the host waiting for the result hears the
/// guest hang up rather than nothing.
async fn write_guest(
    connection: &Connection,
    messages: &mut MessageReceiver<GuestMessage>,
    replies: &mut MessageReceiver<GuestMessage>,
    outgoing: Outgoing<'_>,
) -> io::Result<()> {
    let mut dropped = outgoing.dropped_reply.subscribe();
    tokio::select! {
        result = write_messages(connection, messages, replies, outgoing) => result,
        _ = dropped.wait_for(|dropped| *dropped) => Err(io::Error::other(
            "the host stopped reading and an action's result was dropped",
        )),
    }
}

/// [`write_guest`]'s loop. The I/O thread's own `replies` (files, CDP)
/// come after the compositor's messages and before stream frames.
async fn write_messages(
    connection: &Connection,
    messages: &mut MessageReceiver<GuestMessage>,
    replies: &mut MessageReceiver<GuestMessage>,
    outgoing: Outgoing<'_>,
) -> io::Result<()> {
    let Outgoing {
        frames,
        frames_ready,
        in_flight,
        ..
    } = outgoing;
    let mut ready = false;
    let mut keyframe_sent = false;
    loop {
        tokio::select! {
            biased;
            message = messages.recv() => {
                let Some(message) = message else {
                    return Ok(());
                };
                ready |= matches!(message, GuestMessage::Ready { .. });
                if ready {
                    write_message(connection, &message).await?;
                    if answers(&message) {
                        in_flight.reply();
                    }
                }
            }
            Some(message) = replies.recv(), if ready => {
                write_message(connection, &message).await?;
                if answers(&message) {
                    in_flight.reply();
                }
            }
            () = frames_ready.notified() => {
                if let Ok(frame) = frames.try_recv() {
                    // More waits: come back for it after the messages.
                    if !frames.is_empty() {
                        frames_ready.notify_one();
                    }
                    let before_keyframe =
                        !keyframe_sent && matches!(frame, StreamFrame::Video { keyframe: false, .. });
                    if ready && !before_keyframe {
                        keyframe_sent |= matches!(frame, StreamFrame::Video { keyframe: true, .. });
                        write_message(connection, &GuestMessage::Stream(frame)).await?;
                    }
                }
            }
        }
    }
}

/// Writes one message. A result too large to send is answered with
/// `payload_too_large`, and a CDP message too large closes its session, so
/// the host never waits on either; anything else that can't be encoded is
/// dropped.
async fn write_message(connection: &Connection, message: &GuestMessage) -> io::Result<()> {
    let bytes = match encode_guest_message(message) {
        Ok(bytes) => bytes,
        Err(failure) => {
            tracing::warn!(%failure, "a message for the host couldn't be encoded");
            let why = format!("too large to send: {failure}");
            let refusal = match message {
                GuestMessage::ActionResult { id, .. } => GuestMessage::ActionResult {
                    id: *id,
                    result: error("payload_too_large", why),
                },
                GuestMessage::FileResult { id, .. } => GuestMessage::FileResult {
                    id: *id,
                    result: FileOutcome::Err {
                        code: "payload_too_large".to_owned(),
                        message: why,
                    },
                },
                GuestMessage::CdpMessage { session, .. } => GuestMessage::CdpClosed {
                    session: *session,
                    code: Some("payload_too_large".to_owned()),
                    reason: Some(why),
                },
                _ => return Ok(()),
            };
            match encode_guest_message(&refusal) {
                Ok(bytes) => bytes,
                Err(_) => return Ok(()),
            }
        }
    };
    connection.write_all(&bytes).await
}

/// The listening socket, on the runtime.
enum Listener {
    Unix(tokio::net::UnixListener),
    #[cfg(target_os = "linux")]
    Vsock(AsyncFd<OwnedFd>),
}

/// The host's connection, on the runtime.
enum Connection {
    Unix(tokio::net::UnixStream),
    #[cfg(target_os = "linux")]
    Vsock(AsyncFd<OwnedFd>),
}

impl Listener {
    fn new(endpoint: BoundEndpoint) -> io::Result<Self> {
        match endpoint {
            BoundEndpoint::Unix(listener) => {
                tokio::net::UnixListener::from_std(listener).map(Self::Unix)
            }
            #[cfg(target_os = "linux")]
            BoundEndpoint::Vsock(socket) => crate::vsock::register(socket).map(Self::Vsock),
        }
    }

    /// Accepts the host, retrying a call a signal interrupted.
    async fn accept(&self) -> io::Result<Connection> {
        match self {
            Self::Unix(listener) => loop {
                match listener.accept().await {
                    Ok((stream, _)) => return Ok(Connection::Unix(stream)),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            },
            #[cfg(target_os = "linux")]
            Self::Vsock(socket) => loop {
                use rustix::net::{SocketFlags, accept_with};
                let mut guard = socket.readable().await?;
                match guard.try_io(|socket| {
                    accept_with(
                        socket.get_ref(),
                        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
                    )
                    .map_err(io::Error::from)
                }) {
                    Ok(Ok(accepted)) => {
                        return crate::vsock::register(accepted).map(Connection::Vsock);
                    }
                    Ok(Err(error)) if error.kind() != io::ErrorKind::Interrupted => {
                        return Err(error);
                    }
                    _ => {}
                }
            },
        }
    }
}

/// Whether an I/O call should just be tried again: the socket wasn't
/// ready after all, or a signal (`SIGCHLD`, as PID 1) interrupted it.
fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

impl Connection {
    async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => loop {
                stream.readable().await?;
                match stream.try_read(buffer) {
                    Err(error) if retry(&error) => {}
                    result => return result,
                }
            },
            #[cfg(target_os = "linux")]
            Self::Vsock(socket) => loop {
                let mut guard = socket.readable().await?;
                match guard.try_io(|socket| {
                    rustix::io::read(socket.get_ref(), &mut *buffer).map_err(io::Error::from)
                }) {
                    Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                    Ok(result) => return result,
                    Err(_would_block) => {}
                }
            },
        }
    }

    async fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => loop {
                stream.writable().await?;
                match stream.try_write(bytes) {
                    Err(error) if retry(&error) => {}
                    result => return result,
                }
            },
            #[cfg(target_os = "linux")]
            Self::Vsock(socket) => loop {
                let mut guard = socket.writable().await?;
                match guard.try_io(|socket| {
                    rustix::io::write(socket.get_ref(), bytes).map_err(io::Error::from)
                }) {
                    Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                    Ok(result) => return result,
                    Err(_would_block) => {}
                }
            },
        }
    }

    async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.write(bytes).await? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                written => bytes = &bytes[written..],
            }
        }
        Ok(())
    }
}

/// `SIGTERM` and `SIGINT` shut the Seat down; `SIGCHLD` reaps exited
/// apps when the guest is PID 1.
#[cfg(target_os = "linux")]
async fn signals(commands: Sender<Command>, wake: UnixStream, reap_children: bool) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut terminate), Ok(mut interrupt), Ok(mut child)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
        signal(SignalKind::child()),
    ) else {
        tracing::warn!("signal handlers couldn't be installed");
        return;
    };
    loop {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = child.recv() => {
                if reap_children {
                    init::reap_zombies();
                }
                continue;
            }
        }
        tracing::info!("shutting down on a signal");
        send(&commands, &wake, Command::Host(HostMessage::Shutdown));
    }
}

// ---- The session, on the compositor's thread --------------------------------

/// A viewer's pointer move or scroll held back while more commands wait,
/// so a backlog of them, which piles up while an app takes long to draw,
/// reaches apps as one: the latest move, or a run of scrolls of one kind
/// added up at the latest point. Anything else sends it first, keeping the
/// order.
#[derive(Debug, Default)]
struct HeldInput(Option<InputEvent>);

impl HeldInput {
    /// Whether `event` is one it holds: a pointer move or a scroll.
    const fn holds(event: &InputEvent) -> bool {
        matches!(
            event,
            InputEvent::PointerMove { .. } | InputEvent::Wheel { .. }
        )
    }

    /// Holds `event`, folded into the one held when it can be. Returns the
    /// one held before when they can't fold, to send first. Scrolls that
    /// cancel out are held as nothing.
    fn hold(&mut self, event: InputEvent) -> Option<InputEvent> {
        let (earlier, held) = match (self.0.take(), event) {
            (Some(InputEvent::PointerMove { .. }), next @ InputEvent::PointerMove { .. }) => {
                (None, next)
            }
            (
                Some(InputEvent::Wheel {
                    dx: before_x,
                    dy: before_y,
                    continuous: before,
                    ..
                }),
                InputEvent::Wheel {
                    x,
                    y,
                    dx,
                    dy,
                    continuous,
                },
            ) if before == continuous => (
                None,
                InputEvent::Wheel {
                    x,
                    y,
                    dx: before_x.saturating_add(dx),
                    dy: before_y.saturating_add(dy),
                    continuous,
                },
            ),
            (earlier, next) => (earlier, next),
        };
        self.0 = Some(held).filter(|held| !matches!(held, InputEvent::Wheel { dx: 0, dy: 0, .. }));
        earlier
    }

    /// What it holds, to send now.
    const fn take(&mut self) -> Option<InputEvent> {
        self.0.take()
    }
}

/// Turns host messages into desktop changes. Who drives is decided by the
/// [`Arbiter`] alone.
pub struct Session {
    arbiter: Arc<Arbiter>,
    audio: Box<dyn FnMut(bool)>,
    jobs: Option<UnboundedSender<IoJob>>,
    /// What apps expose of their windows.
    a11y: Arc<dyn A11yBackend>,
    /// Where the last accessibility tree's refs land.
    refs: Arc<Mutex<RefMap>>,
    /// Counts host connections, as the I/O thread does.
    epoch: u64,
    /// Where files put on the Seat go: for the built-in apps, drops and
    /// downloads.
    files: FilesRoot,
    /// The host's theme, as it last configured or updated it.
    host_theme: Theme,
    /// What a person chose in Settings, which wins over the host's theme
    /// ([`shell_ipc::personalize`]), and where to send it to be saved.
    chosen_theme: Option<Theme>,
    saves: Option<watch::Sender<Option<Theme>>>,
    /// A viewer's move or scroll waiting for the commands queued after it.
    held: HeldInput,
    /// The desktop portal, which tells apps the desktop's color scheme and
    /// reduced-motion preference.
    portal: Option<PortalHandle>,
    /// Where the Start menu's apps are read from, for the built-in apps
    /// that start one, and the apps' home.
    apps: Option<AppSources>,
    /// The zone apps are told, set as the host says the Seat's.
    app_time_zone: Option<AppTimeZone>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("arbiter", &self.arbiter)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// A session enforcing `arbiter`, which turns the speaker on and off
    /// through `audio`.
    #[must_use]
    pub fn new(arbiter: Arc<Arbiter>, audio: Box<dyn FnMut(bool)>) -> Self {
        Self {
            arbiter,
            audio,
            jobs: None,
            a11y: Arc::new(WindowsOnly),
            refs: Arc::default(),
            epoch: 0,
            files: FilesRoot::new(PathBuf::new(), None),
            host_theme: Theme::default(),
            chosen_theme: None,
            saves: None,
            held: HeldInput::default(),
            portal: None,
            apps: None,
            app_time_zone: None,
        }
    }

    /// Tells the apps started from now on the Seat's zone through
    /// `zone`, as the host says it.
    #[must_use]
    pub fn with_app_time_zone(mut self, zone: AppTimeZone) -> Self {
        self.app_time_zone = Some(zone);
        self
    }

    /// Starts the apps the built-in apps ask for from `apps`, as the Start
    /// menu does, and previews only folders in its home.
    #[must_use]
    pub fn with_apps(mut self, apps: AppSources) -> Self {
        self.apps = Some(apps);
        self
    }

    /// Tells the built-in apps that files go to `files`, which drops and
    /// downloads use too, keeps what a person chose, `chosen_theme`, over
    /// the host's theme, and sends their later choices to `saves`.
    #[must_use]
    pub fn with_shell(
        mut self,
        files: FilesRoot,
        chosen_theme: Option<Theme>,
        saves: watch::Sender<Option<Theme>>,
    ) -> Self {
        self.files = files;
        self.chosen_theme = chosen_theme.map(|theme| shell_ipc::chosen(&theme));
        self.saves = Some(saves);
        self
    }

    /// Tells apps the desktop's appearance settings through `portal`, as they
    /// change.
    #[must_use]
    pub fn with_portal(mut self, portal: Option<PortalHandle>) -> Self {
        self.portal = portal;
        self
    }

    /// Shows the host's theme with the person's choices on top, updates which
    /// controls the host locked, and tells apps its color scheme and motion
    /// preference.
    fn show_theme(&self, compositor: &mut Compositor) {
        let effective = shell_ipc::personalize(self.host_theme.clone(), self.chosen_theme.as_ref());
        let locked = LockedTheme::from_host(&self.host_theme, effective.mode());
        compositor.set_theme_with_locks(effective, locked);
        if let Some(portal) = &self.portal {
            portal.set_scheme(compositor.color_scheme());
            portal.set_reduced_motion(compositor.reduced_motion());
        }
    }

    /// Adds what a person chose of the desktop's look, `theme`, to their
    /// earlier choices (dropping any fields locked by the host), keeps and
    /// saves them, and shows them.
    fn choose_theme(&mut self, compositor: &mut Compositor, theme: &Theme) {
        let allowed = shell_ipc::allow_choices(&self.host_theme, theme);
        let earlier = self
            .chosen_theme
            .take()
            .unwrap_or_else(|| Theme::Config(Box::default()));
        self.keep_chosen(shell_ipc::chosen(&shell_ipc::personalize(
            earlier,
            Some(&allowed),
        )));
        self.show_theme(compositor);
    }

    /// Keeps `chosen` as the person's choices, and has them saved.
    fn keep_chosen(&mut self, chosen: Theme) {
        if let Some(saves) = &self.saves {
            saves.send_replace(Some(chosen.clone()));
        }
        self.chosen_theme = Some(chosen);
    }

    /// The desktop as the built-in apps see it.
    fn shell_info(&self, compositor: &Compositor) -> ShellInfo {
        let theme = compositor.theme().clone();
        ShellInfo {
            scheme: theme.mode(),
            locked: compositor.locked(),
            theme,
            viewport: compositor.viewport(),
            xwayland_active: compositor.xwayland_active(),
            files_dir: self.files.dir().to_path_buf(),
            apps_count: compositor.apps_count(),
            browser: self
                .apps
                .as_ref()
                .map(|apps| apps.browser.to_string_lossy().into_owned())
                .unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    /// Hands the `cdp` and `a11y_tree` actions it admits to `jobs`, which
    /// the I/O thread runs. Without, they fail with `cdp_unavailable` and
    /// `a11y_unavailable`.
    #[must_use]
    pub fn with_jobs(mut self, jobs: UnboundedSender<IoJob>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    /// Reads accessibility trees through `backend`, rather than only the
    /// windows themselves.
    #[must_use]
    pub fn with_a11y(mut self, backend: Arc<dyn A11yBackend>) -> Self {
        self.a11y = backend;
        self
    }

    /// Handles one command; breaks on `Shutdown`. A viewer's move or
    /// scroll waits while `more` commands are queued behind it, folding
    /// into those that follow ([`HeldInput`]). What the person chose of the
    /// desktop's look on the desktop itself, as the input it brought chose
    /// it, is kept as their choices in Settings are.
    pub fn handle(
        &mut self,
        compositor: &mut Compositor,
        command: Command,
        more: bool,
    ) -> ControlFlow<()> {
        let flow = match command {
            Command::Host(HostMessage::Stream(StreamFrame::Input(event)))
                if HeldInput::holds(&event) =>
            {
                if let Some(earlier) = self.held.hold(event) {
                    self.viewer_input(compositor, &earlier);
                }
                if !more {
                    self.send_held(compositor);
                }
                ControlFlow::Continue(())
            }
            command => {
                self.send_held(compositor);
                self.handle_command(compositor, command)
            }
        };
        if let Some(theme) = compositor.take_theme_choice() {
            self.choose_theme(compositor, &theme);
        }
        flow
    }

    /// Handles one command; breaks on `Shutdown`.
    fn handle_command(&mut self, compositor: &mut Compositor, command: Command) -> ControlFlow<()> {
        let message = match command {
            Command::Connected => {
                self.epoch = self.epoch.wrapping_add(1);
                compositor.emit(GuestMessage::Ready {
                    viewport: compositor.viewport(),
                    mode: self.arbiter.mode(),
                });
                compositor.emit(GuestMessage::Stream(compositor.config_frame()));
                compositor.refresh();
                return ControlFlow::Continue(());
            }
            Command::Host(message) => message,
            Command::Shell(request, reply) => {
                let response = self.shell_request(compositor, request);
                // The app may have gone; then nobody waits.
                let _ = reply.send(response);
                return ControlFlow::Continue(());
            }
            Command::DesktopDone(done) => {
                compositor.finish_desktop_job(done);
                return ControlFlow::Continue(());
            }
            Command::Scrolled(scrolled) => {
                // A later connection never hears of an earlier one's click.
                if scrolled.epoch == self.epoch {
                    self.click_scrolled(compositor, scrolled);
                }
                return ControlFlow::Continue(());
            }
        };
        match message {
            HostMessage::Stream(frame) => self.viewer_frame(compositor, frame),
            HostMessage::ConfigureSeat { spec } => {
                self.host_theme = spec.theme;
                self.show_theme(compositor);
                if !compositor.resize(spec.viewport) {
                    tracing::warn!(viewport = ?spec.viewport, "the host asked for a screen the Seat can't show; it keeps its size");
                }
                (self.audio)(spec.audio);
                compositor.set_recording(spec.record);
                compositor.emit(GuestMessage::Stream(compositor.config_frame()));
            }
            HostMessage::UpdateSeat { update } => {
                // Egress is the host's to enforce; the guest only draws.
                if let Some(theme) = update.theme {
                    if let Some(chosen) = &self.chosen_theme {
                        let kept = shell_ipc::yield_to_host(chosen, &theme);
                        if kept != *chosen {
                            self.keep_chosen(kept);
                        }
                    }
                    self.host_theme.apply_update(theme);
                    self.show_theme(compositor);
                }
            }
            HostMessage::SetTimeZone {
                name,
                offset_minutes,
            } => self.set_time_zone(compositor, &name, offset_minutes),
            HostMessage::SetMode {
                mode,
                actor_id,
                note,
            } => switch_mode(
                &self.arbiter,
                compositor,
                mode,
                actor_id,
                note.clone(),
                note,
            ),
            HostMessage::Action {
                id,
                action: action @ (ControlAction::Cdp { .. } | ControlAction::A11yTree { .. }),
            } => self.io_action(compositor, id, &action),
            HostMessage::Action { id, action } => {
                if let Some(result) = self.action(compositor, id, &action) {
                    answer(compositor, id, action, result);
                }
            }
            HostMessage::Refresh => compositor.refresh(),
            HostMessage::SetWatched { watched } => compositor.set_watched(watched),
            HostMessage::Shutdown => return ControlFlow::Break(()),
            // The I/O thread serves these itself.
            HostMessage::FilePut { .. }
            | HostMessage::FileGet { .. }
            | HostMessage::CdpOpen { .. }
            | HostMessage::CdpSend { .. }
            | HostMessage::CdpClose { .. } => {}
        }
        ControlFlow::Continue(())
    }

    /// Answers a built-in app.
    fn shell_request(
        &mut self,
        compositor: &mut Compositor,
        request: ShellRequest,
    ) -> ShellResponse {
        match request {
            ShellRequest::GetInfo => {}
            // Only the desktop's look, and only what a person may choose of
            // it: the theme is checked by its type, and the host's own
            // fields are dropped.
            ShellRequest::SetTheme { theme } => self.choose_theme(compositor, &theme),
            // Only to the person driving, and only a file the host could
            // get: the viewer fetches it from there.
            ShellRequest::Download { path } => {
                if self.arbiter.mode() != SeatMode::Human {
                    return ShellResponse::Error(
                        "only a person driving the Seat can download files".to_owned(),
                    );
                }
                if let Err(error) = self.files.check(&path) {
                    return ShellResponse::Error(error);
                }
                compositor.emit(GuestMessage::Stream(StreamFrame::FileDownload { path }));
            }
            // Only an absolute path: a folder in Files, a file with the app
            // the XDG MIME specifications pick or the one asked for among
            // those; the browser starts with the Seat's flags, which only
            // the desktop knows.
            ShellRequest::Open { path, app_id } => {
                if !path.is_absolute() {
                    return ShellResponse::Error("only an absolute path can be opened".to_owned());
                }
                if let Err(error) = compositor.open_file(&path, app_id.as_deref()) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only an `http` or `https` address, checked as it was read,
            // in the Seat's browser with its flags.
            ShellRequest::OpenUrl { url } => {
                if let Err(error) = compositor.launch(Some(url.as_str())) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only a file in the apps' home, reached through no link on
            // the way; Quick Look runs as the apps' user.
            ShellRequest::Preview { path } => {
                if let Err(error) = compositor.preview(&path) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only an app the Start menu offers, by its id, started as it
            // starts it.
            ShellRequest::Launch { app_id } => {
                if let Err(error) = self.launch_app(compositor, &app_id) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only a real folder in the apps' home, reached through no
            // link; the terminal runs as the apps' user.
            ShellRequest::OpenTerminal { path } => {
                if let Err(error) = compositor.open_terminal(&path) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            ShellRequest::Handlers { path } => {
                if !path.is_absolute() {
                    return ShellResponse::Error(
                        "only an absolute path's apps can be listed".to_owned(),
                    );
                }
                return ShellResponse::Handlers(
                    compositor
                        .file_handlers(&path)
                        .into_iter()
                        .map(FileHandler::from)
                        .collect(),
                );
            }
            // Only a file in the apps' home and one of the apps that open
            // it; the choice is written to the user's own `mimeapps.list`.
            ShellRequest::SetDefaultHandler { path, app_id } => {
                if let Err(error) = compositor.set_default_handler(&path, &app_id) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only an app the guest reads, as where its entry is says.
            ShellRequest::AppRemoval { app_id } => {
                return ShellResponse::Removal(
                    self.apps.as_ref().and_then(|apps| apps.removal(&app_id)),
                );
            }
            // Only a package the app container's root installed, as the
            // guest finds it again, uninstalled in the app container as
            // the apps' user, through `sudo`, as the Package Installer
            // installs one.
            ShellRequest::UninstallApp { app_id } => {
                let Some(entry) = self
                    .apps
                    .as_ref()
                    .and_then(|apps| apps.package_entry(&app_id))
                else {
                    return ShellResponse::Error(format!(
                        "\"{app_id}\" isn't an app installed into the Seat"
                    ));
                };
                let args = [app_id.into(), entry.into_os_string()];
                if let Err(error) = compositor.open_guest_app("uninstall", &args) {
                    return ShellResponse::Error(error.to_string());
                }
            }
            // Only a note in a toast, on one line and of a label's bounded
            // length, and the desktop's folder listed again when asked.
            ShellRequest::Notify { message, refresh } => {
                if let Some(note) = shell_ipc::toast_note(&message) {
                    compositor.show_toast(ToastKind::Note, note);
                }
                if refresh {
                    compositor.refresh_desktop();
                }
            }
        }
        ShellResponse::Info(self.shell_info(compositor))
    }

    /// Starts the app `app_id` names, as the Start menu would.
    fn launch_app(&self, compositor: &mut Compositor, app_id: &str) -> io::Result<()> {
        let app = self
            .apps
            .as_ref()
            .and_then(|apps| apps.find(app_id))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no app \"{app_id}\" is installed"),
                )
            })?;
        if app.is_browser {
            return compositor.launch(None);
        }
        let text = |value: &std::ffi::OsStr| {
            value.to_str().map(str::to_owned).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "the app's command isn't text")
            })
        };
        let program = text(&app.program)?;
        let args = app
            .args
            .iter()
            .map(|arg| text(arg))
            .collect::<io::Result<Vec<_>>>()?;
        compositor.launch_program(&program, &args)
    }

    /// Shows the Seat's time in the zone `name`, or `offset_minutes` east
    /// of UTC when the image has no zone of that name: on its clock, and
    /// in the apps started from now on. A guest that owns the Seat's VM
    /// points the system's zone there too, for the apps already running.
    fn set_time_zone(&self, compositor: &mut Compositor, name: &str, offset_minutes: Option<i16>) {
        let zone = TimeZone::load(name, offset_minutes);
        let tz = zone.env_value();
        if let Some(apps) = &self.app_time_zone {
            apps.set(Some(&tz));
        }
        #[cfg(target_os = "linux")]
        if init::owns_vm()
            && let Err(error) = init::set_localtime_zone(&zone)
        {
            tracing::warn!(%error, tz, "couldn't set the system's time zone");
        }
        compositor.set_time_zone(zone);
    }

    /// A viewer's frame: input, clipboard and drops only while a person
    /// drives.
    fn viewer_frame(&self, compositor: &mut Compositor, frame: StreamFrame) {
        match frame {
            StreamFrame::Input(event) => self.viewer_input(compositor, &event),
            StreamFrame::Clipboard { mime, data } => {
                if self.arbiter.accepts_viewer_input() && !compositor.set_clipboard_as(&mime, &data)
                {
                    tracing::debug!(mime, "a viewer's clipboard the Seat doesn't hold; ignored");
                }
            }
            StreamFrame::FileDrop { x, y, paths } => {
                if !self.arbiter.accepts_viewer_input() {
                    return;
                }
                // The paths are of files staged for the drop; those that
                // leave the drop folder are dropped here. An app under the
                // point is offered them to move, as Files takes them into
                // the folder there, or to copy, as an app that only opens
                // them reads them where they wait. On no app, they move
                // onto the desktop, or into its folder under the point.
                let drops = self.files.drops();
                let dropped_on_app = drops
                    .uri_list(&paths)
                    .is_some_and(|uris| compositor.drop_files(x, y, &uris));
                if dropped_on_app {
                    return;
                }
                if compositor.drop_host_files(x, y, &drops, paths) {
                    return;
                }
                tracing::debug!(x, y, "a viewer's drop landed on nothing that takes it");
            }
            StreamFrame::Resize(viewport) => {
                // A screen the Seat can't show keeps the current one, which
                // the config frame tells the viewer.
                if !compositor.resize(viewport) {
                    tracing::debug!(?viewport, "a viewer asked for a screen the Seat can't show");
                }
                compositor.emit(GuestMessage::Stream(compositor.config_frame()));
            }
            StreamFrame::Mode {
                mode,
                actor_id,
                reason,
            } => switch_mode(
                &self.arbiter,
                compositor,
                mode,
                actor_id,
                reason.clone(),
                reason,
            ),
            // Frames only the guest sends, a keyframe request, which the
            // host answers with a refresh, a viewer's zone, which it turns
            // into `SetTimeZone`, and whether a viewer watches, which it
            // turns into `SetWatched`.
            StreamFrame::Config { .. }
            | StreamFrame::Tile { .. }
            | StreamFrame::Video { .. }
            | StreamFrame::Cursor { .. }
            | StreamFrame::Audio { .. }
            | StreamFrame::FileDownload { .. }
            | StreamFrame::Watch { .. }
            | StreamFrame::RequestKeyframe
            | StreamFrame::TimeZone { .. } => {}
        }
    }

    /// A viewer's input, only while a person drives.
    fn viewer_input(&self, compositor: &mut Compositor, event: &InputEvent) {
        if self.arbiter.accepts_viewer_input() {
            compositor.input(event);
        }
    }

    /// Sends the viewer's move or scroll held back, if any.
    fn send_held(&mut self, compositor: &mut Compositor) {
        if let Some(event) = self.held.take() {
            self.viewer_input(compositor, &event);
        }
    }

    /// Admits a `cdp` or `a11y_tree` action if the arbiter lets the agent,
    /// and hands it to the I/O thread, which answers it. The browser runs a
    /// `cdp` action after the admission: a person taking over then doesn't
    /// recall it.
    fn io_action(&self, compositor: &mut Compositor, id: u64, action: &ControlAction) {
        let epoch = self.epoch;
        let queued = self.arbiter.dispatch_agent_action(action, || {
            let (work, unavailable) = match action {
                ControlAction::A11yTree {
                    window_id,
                    max_depth,
                    roles,
                } => {
                    let Some(window) = compositor.a11y_window(window_id.as_deref()) else {
                        return Err(no_window(window_id.as_deref()));
                    };
                    let viewport = compositor.viewport();
                    let request = A11yRequest {
                        window,
                        screen: (viewport.width, viewport.height),
                        depth: max_depth.unwrap_or_default().levels(),
                        roles: roles.clone(),
                    };
                    let work = Work::A11y {
                        request,
                        backend: Arc::clone(&self.a11y),
                        refs: Arc::clone(&self.refs),
                    };
                    (work, a11y_unavailable as fn() -> ActionOutcome)
                }
                _ => (Work::Cdp, cdp_unavailable as fn() -> ActionOutcome),
            };
            let job = IoJob {
                epoch,
                id,
                action: action.clone(),
                work,
            };
            let sent = self
                .jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(job).is_ok());
            if sent { Ok(()) } else { Err(unavailable()) }
        });
        let result = match queued {
            Ok(Ok(())) => return,
            Ok(Err(outcome)) => outcome,
            Err(refused) => refusal(refused),
        };
        compositor.emit(GuestMessage::ActionResult { id, result });
    }

    /// Runs an agent action if the arbiter lets the agent, atomically with
    /// respect to mode changes: its outcome, or `None` once a ref click
    /// went to the I/O thread to scroll its element into view first.
    fn action(
        &self,
        compositor: &mut Compositor,
        id: u64,
        action: &ControlAction,
    ) -> Option<ActionOutcome> {
        let arbiter = &self.arbiter;
        let run = || {
            let mut refs = lock(&self.refs);
            match run_action(arbiter, compositor, &refs, action) {
                Ok(outcome) => Some(outcome),
                Err(unseen) => self.scroll_first(id, action, unseen, &mut refs),
            }
        };
        match arbiter.dispatch_agent_action(action, run) {
            Ok(outcome) => outcome,
            Err(refused) => Some(refusal(refused)),
        }
    }

    /// Hands `unseen` to the I/O thread to scroll into view: `None` once it
    /// has, else the refusal.
    fn scroll_first(
        &self,
        id: u64,
        action: &ControlAction,
        unseen: Box<Unseen>,
        refs: &mut RefMap,
    ) -> Option<ActionOutcome> {
        let element_ref = unseen.element_ref.clone();
        let job = IoJob {
            epoch: self.epoch,
            id,
            action: action.clone(),
            work: Work::Scroll {
                unseen,
                backend: Arc::clone(&self.a11y),
                arbiter: Arc::clone(&self.arbiter),
            },
        };
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        if sent {
            // Scrolling changes where every element in the window sits, so
            // invalidate the cached pre-scroll positions before any later
            // click can use them.
            *refs = RefMap::default();
            None
        } else {
            Some(offscreen(
                &element_ref,
                "the Seat can't scroll it into view",
            ))
        }
    }

    /// Clicks where a ref's element came to rest once scrolled into view,
    /// if the arbiter still lets the agent, its window still has focus when
    /// the click names one, and the element's window hasn't moved.
    fn click_scrolled(&self, compositor: &mut Compositor, scrolled: Scrolled) {
        let Scrolled { id, unseen, at, .. } = scrolled;
        let action = ControlAction::Click(unseen.click.clone());
        let run = || {
            if let Some(refused) = unfocused(compositor, &action) {
                return refused;
            }
            let element_ref = &unseen.element_ref;
            if let Err(refused) = unmoved(compositor, element_ref, &unseen.window_id, unseen.rects)
            {
                return refused;
            }
            // The screen may have shrunk while it scrolled.
            let screen = compositor.viewport();
            match at {
                Ok(at) if at.x < screen.width && at.y < screen.height => {
                    play(compositor, &click_events(at, &unseen.click))
                }
                Ok(_) => offscreen(element_ref, "the screen shrank while it scrolled"),
                Err(failure) => offscreen(element_ref, &failure.to_string()),
            }
        };
        let result = match self.arbiter.dispatch_agent_action(&action, run) {
            Ok(outcome) => outcome,
            Err(refused) => refusal(refused),
        };
        answer(compositor, id, action, result);
    }
}

/// Answers action `id` with `result` and, when it ran, tells the host the
/// agent performed it.
fn answer(compositor: &mut Compositor, id: u64, action: ControlAction, result: ActionOutcome) {
    let ran = matches!(result, ActionOutcome::Ok { .. });
    compositor.emit(GuestMessage::ActionResult { id, result });
    if ran {
        compositor.emit(GuestMessage::Event {
            event: SeatEvent::ActionPerformed {
                actor_id: AGENT_ACTOR.to_owned(),
                action: action.redacted(),
            },
        });
    }
}

/// The outcome of an action the arbiter refused.
fn refusal(refused: ArbiterError) -> ActionOutcome {
    error(
        refused.code(),
        match refused {
            ArbiterError::SeatInHumanMode => "a person drives the Seat",
            ArbiterError::SeatInObserveMode => "the Seat is read-only",
        },
    )
}

/// Switches who drives, releasing what the last driver held, and tells
/// the host and viewers. `note` goes to the `mode_changed` event, `reason`
/// to the viewers' `Mode` frame.
fn switch_mode(
    arbiter: &Arbiter,
    compositor: &mut Compositor,
    mode: SeatMode,
    actor_id: String,
    note: Option<String>,
    reason: Option<String>,
) {
    if let Some(transition) = arbiter.set_mode(mode, actor_id, note) {
        show_transition(compositor, transition, reason);
    }
}

/// Shows a mode change on the desktop and tells the host and viewers.
fn show_transition(
    compositor: &mut Compositor,
    transition: ModeTransition,
    reason: Option<String>,
) {
    let mode = transition.to;
    let actor_id = transition.actor_id.clone();
    compositor.set_mode(mode);
    compositor.emit(GuestMessage::Event {
        event: transition.into_event(),
    });
    compositor.emit(GuestMessage::Stream(StreamFrame::Mode {
        mode,
        actor_id,
        reason,
    }));
}

fn ok(data: ActionData) -> ActionOutcome {
    ActionOutcome::Ok { data }
}

fn error(code: &str, message: impl Into<String>) -> ActionOutcome {
    ActionOutcome::Err {
        code: code.to_owned(),
        message: message.into(),
    }
}

fn cdp_unavailable() -> ActionOutcome {
    error("cdp_unavailable", "the Seat has no browser DevTools")
}

fn a11y_unavailable() -> ActionOutcome {
    error(
        "a11y_unavailable",
        "the Seat can't read accessibility trees",
    )
}

fn no_window(window_id: Option<&str>) -> ActionOutcome {
    error(
        "window_not_found",
        window_id.map_or_else(
            || "no window is open".to_owned(),
            |id| format!("no window {id:?}"),
        ),
    )
}

/// Plays `events` as the agent's input.
fn play(compositor: &mut Compositor, events: &[InputEvent]) -> ActionOutcome {
    for event in events {
        compositor.input(event);
    }
    ok(ActionData::Empty)
}

/// Refuses a click on `element_ref` that would land outside its window.
fn offscreen(element_ref: &str, why: &str) -> ActionOutcome {
    error(
        "element_offscreen",
        format!(
            "{element_ref:?} is outside its window's visible area: {why}; scroll it into view, \
             or read the accessibility tree again"
        ),
    )
}

/// Where `click` lands: its point, or where its ref's element is in the
/// last accessibility tree, if its window is still where it was.
fn click_point(
    compositor: &Compositor,
    refs: &RefMap,
    click: &ClickAction,
) -> Result<Landing, ActionOutcome> {
    let element_ref = match &click.target {
        ClickTarget::Point(point) => return Ok(Landing::At(*point)),
        ClickTarget::Ref(element_ref) => element_ref,
    };
    let (window_id, aim) = refs.resolve(element_ref).map_err(|failure| match failure {
        RefError::NotFound => error(
            "element_not_found",
            format!("{element_ref:?}: {failure}; read the accessibility tree again"),
        ),
        RefError::Offscreen => offscreen(element_ref, "it can't be scrolled there"),
    })?;
    let rects = refs.window_rects();
    unmoved(compositor, element_ref, window_id, rects)?;
    Ok(match aim {
        Aim::At(point) => Landing::At(point),
        Aim::Hidden(hidden) => Landing::Unseen(Box::new(Unseen {
            click: click.clone(),
            element_ref: element_ref.clone(),
            window_id: window_id.to_owned(),
            rects,
            hidden,
        })),
    })
}

/// Refuses a click on `element_ref` once its window has closed, or been
/// minimized, moved or resized since its frame and client area were
/// `rects`: it isn't under its element any more, and the click would land
/// on another control or whatever lies beneath.
fn unmoved(
    compositor: &Compositor,
    element_ref: &str,
    window_id: &str,
    rects: Option<(Rect, Rect)>,
) -> Result<(), ActionOutcome> {
    let gone = match compositor
        .windows()
        .iter()
        .find(|window| window.id == window_id)
    {
        None => "closed",
        Some(window) if window.minimized => "is minimized",
        Some(_) => {
            let current = compositor
                .a11y_window(Some(window_id))
                .map(|window| (window.frame, window.client));
            if current.is_some() && current == rects {
                return Ok(());
            }
            "moved or resized"
        }
    };
    Err(error(
        "stale_ref",
        format!("{element_ref:?}'s window {gone}; read the accessibility tree again"),
    ))
}

/// Refuses `action` when the window it names doesn't have focus, before
/// any input: a guarded action sends none to the wrong window.
fn unfocused(compositor: &Compositor, action: &ControlAction) -> Option<ActionOutcome> {
    let expected = action.expected_window_id()?;
    let focused = compositor.focused_window_id();
    (focused.as_deref() != Some(expected)).then(|| focus_mismatch(expected, focused.as_deref()))
}

/// A click's events: to the point, then the button pressed once or twice.
fn click_events(Point { x, y }: Point, click: &ClickAction) -> Vec<InputEvent> {
    let button = click.button;
    let mut events = vec![InputEvent::PointerMove { x, y }];
    for _ in 0..click.clicks.presses() {
        events.push(InputEvent::PointerDown { x, y, button });
        events.push(InputEvent::PointerUp { x, y, button });
    }
    events
}

/// A drag's events, with the left button.
fn drag_events(from: Point, to: Point) -> [InputEvent; 4] {
    let button = MouseButton::Left;
    [
        InputEvent::PointerMove {
            x: from.x,
            y: from.y,
        },
        InputEvent::PointerDown {
            x: from.x,
            y: from.y,
            button,
        },
        InputEvent::PointerMove { x: to.x, y: to.y },
        InputEvent::PointerUp {
            x: to.x,
            y: to.y,
            button,
        },
    ]
}

/// Refuses an action whose window doesn't have focus.
fn focus_mismatch(expected: &str, focused: Option<&str>) -> ActionOutcome {
    let now = focused.map_or_else(
        || "no window has it".to_owned(),
        |id| format!("window {id:?} has it"),
    );
    error(
        "window_focus_mismatch",
        format!("window {expected:?} doesn't have focus; {now}"),
    )
}

/// Runs `action`: its outcome, or the ref click whose element must be
/// scrolled into view first.
fn run_action(
    arbiter: &Arbiter,
    compositor: &mut Compositor,
    refs: &RefMap,
    action: &ControlAction,
) -> Result<ActionOutcome, Box<Unseen>> {
    if let Some(refused) = unfocused(compositor, action) {
        return Ok(refused);
    }
    Ok(match action {
        ControlAction::Click(click) => match click_point(compositor, refs, click) {
            Ok(Landing::At(at)) => play(compositor, &click_events(at, click)),
            Ok(Landing::Unseen(unseen)) => return Err(unseen),
            Err(refused) => refused,
        },
        &ControlAction::Move { x, y } => play(compositor, &[InputEvent::PointerMove { x, y }]),
        &ControlAction::Drag { from, to, .. } => play(compositor, &drag_events(from, to)),
        &ControlAction::Scroll { x, y, dx, dy, .. } => play(
            compositor,
            &[
                InputEvent::PointerMove { x, y },
                InputEvent::Wheel {
                    x,
                    y,
                    dx,
                    dy,
                    continuous: true,
                },
            ],
        ),
        ControlAction::Screenshot => match compositor.screenshot() {
            Ok(data) => ok(data),
            Err(failure) => error("screenshot_failed", failure.to_string()),
        },
        ControlAction::Type { text, .. } => match compositor.type_text(text) {
            Ok(()) => ok(ActionData::Empty),
            Err(c) => error(
                "invalid_input",
                format!("no key on the keyboard types {c:?}"),
            ),
        },
        ControlAction::TypeSecret { secret, .. } => match compositor.type_text(secret.expose()) {
            Ok(()) => ok(ActionData::Empty),
            // Never which character: it is part of the secret.
            Err(_) => error(
                "invalid_input",
                "the secret holds a character no key on the keyboard types",
            ),
        },
        ControlAction::Key { chord, .. } => {
            if compositor.press_chord(chord) {
                ok(ActionData::Empty)
            } else {
                error("invalid_input", format!("{chord:?} is not a key chord"))
            }
        }
        // The I/O thread answers waits, and the session hands these to it.
        ControlAction::Wait { .. } => ok(ActionData::Empty),
        ControlAction::A11yTree { .. } => a11y_unavailable(),
        ControlAction::Cdp { .. } => cdp_unavailable(),
        ControlAction::Windows => ok(ActionData::Windows {
            windows: compositor.windows(),
        }),
        ControlAction::FocusWindow { window_id } => {
            if compositor.focus_window(window_id) {
                ok(ActionData::Empty)
            } else {
                no_window(Some(window_id))
            }
        }
        ControlAction::Launch(launch) => {
            let started = match launch {
                Launch::Browser { url } => compositor.launch(url.as_deref()),
                Launch::Program { program, args } => compositor.launch_program(program, args),
            };
            match started {
                Ok(()) => ok(ActionData::Empty),
                Err(failure) => error("launch_failed", failure.to_string()),
            }
        }
        ControlAction::ClipboardGet => ok(ActionData::Clipboard {
            text: compositor.clipboard().unwrap_or_default(),
        }),
        ControlAction::ClipboardSet { text } => {
            compositor.set_clipboard(text.as_bytes());
            ok(ActionData::Empty)
        }
        ControlAction::RequestHuman { reason } => {
            // The agent hands over at once; the reason reaches viewers on
            // the mode frame and listeners on the `human_requested` event.
            // Only the driving agent hands over: an observed Seat stays
            // read-only.
            match arbiter.request_human(AGENT_ACTOR, None) {
                Ok(Some(transition)) => {
                    show_transition(compositor, transition, Some(reason.clone()));
                }
                Ok(None) => {}
                Err(refused) => return Ok(refusal(refused)),
            }
            compositor.emit(GuestMessage::Event {
                event: SeatEvent::HumanRequested {
                    reason: reason.clone(),
                },
            });
            ok(ActionData::Empty)
        }
    })
}

// ---- Wiring -----------------------------------------------------------------

/// Why the guest stopped.
#[derive(Debug, Error)]
pub enum GuestError {
    /// A socket, directory or thread couldn't be set up.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The encoder couldn't start.
    #[error(transparent)]
    Encoder(#[from] EncodeError),
    /// The compositor couldn't start or failed.
    #[error(transparent)]
    Compositor(#[from] CompositorError),
}

/// How the guest runs.
#[derive(Debug, Clone)]
pub struct GuestConfig {
    /// Where the host connects.
    pub endpoint: Endpoint,
    /// Where the Wayland socket and the speaker's socket go.
    pub runtime_dir: PathBuf,
    /// The virtual screen until the host configures the Seat.
    pub viewport: Viewport,
    /// The browser `Launch` and the Start menu start.
    pub browser: OsString,
    /// Its arguments, before the page.
    pub browser_args: Vec<OsString>,
    /// Where the host's egress proxy listens, if the Seat has one: apps,
    /// the browser first, send their traffic there through a proxy on the
    /// Seat's loopback.
    pub egress: Option<Upstream>,
    /// Who apps run as, if not the guest's own user.
    pub user: Option<SeatUser>,
    /// Reap exited children on `SIGCHLD`, as PID 1 must.
    pub reap_children: bool,
    /// Start apps in the app container ([`crate::contain`]), as a
    /// microVM's root may; without it, or when it can't start, apps start
    /// beside the guest, unable to gain privileges.
    pub contain_apps: bool,
    /// Run X11 apps through Xwayland, started when the first connects.
    pub xwayland: Option<XWaylandConfig>,
    /// Where files go to and come from: by default the apps' home.
    pub files_dir: Option<PathBuf>,
    /// The apps' home, where the desktop settings a person chooses are
    /// kept.
    pub home: PathBuf,
    /// The port the browser's `DevTools` listen on, on the Seat's loopback.
    pub cdp_port: u16,
    /// Where the Start menu's desktop entries are, most important first
    /// ([`crate::apps::default_dirs`]).
    pub apps_dirs: Vec<PathBuf>,
    /// Where the apps' PNG icons are, most important first
    /// ([`crate::apps::default_icon_dirs`]).
    pub icon_dirs: Vec<PathBuf>,
    /// The `dbus-daemon` that runs the apps' session bus, which carries
    /// their accessibility trees too; without one, a tree holds only the
    /// window itself.
    pub dbus_daemon: Option<OsString>,
    /// What reads the apps' accessibility trees: AT-SPI2 on their session
    /// bus unless given.
    pub a11y: Option<Arc<dyn A11yBackend>>,
}

impl GuestConfig {
    /// Where the Start menu's apps, their icons and what opens which file
    /// are read from: the `mimeapps.list` files of the user's and the
    /// system's configuration and of each of `apps_dirs`.
    fn app_sources(&self) -> AppSources {
        AppSources {
            home: self.home.clone(),
            dirs: self.apps_dirs.clone(),
            icon_dirs: self.icon_dirs.clone(),
            browser: self.browser.clone(),
            mimeapps: mime::mimeapps_paths(&self.home, &self.apps_dirs),
            mime_types: mime::default_mime_types_paths(),
        }
    }

    /// Where files go to and come from, owned by the apps' user.
    fn files(&self) -> FilesRoot {
        let dir = self
            .files_dir
            .clone()
            .unwrap_or_else(|| FilesRoot::default_dir(self.user));
        FilesRoot::new(dir, self.user)
    }

    /// The accessibility backend: the one given, else the apps' own on
    /// their session bus.
    fn a11y_backend(&self) -> Arc<dyn A11yBackend> {
        self.a11y
            .clone()
            .unwrap_or_else(|| Arc::new(AtSpi::new(self.runtime_dir.join(init::SESSION_BUS))))
    }
}

/// The Wayland socket apps connect to under `runtime_dir`.
#[must_use]
pub fn wayland_socket(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(WAYLAND_SOCKET)
}

/// Runs the Seat until the host or a signal shuts it down: the compositor
/// on this thread, the encoder and the I/O thread beside it.
///
/// # Errors
///
/// When a thread, socket or the compositor can't start, or the compositor
/// fails.
pub fn run(config: &GuestConfig) -> Result<(), GuestError> {
    make_runtime_dir(config)?;
    let endpoint = config.endpoint.bind()?;
    let egress = config.egress.clone().map(Bridge::bind).transpose()?;
    let proxy = egress.as_ref().map(|bridge| bridge.url().to_owned());
    let (jobs_out, jobs) = tokio::sync::mpsc::unbounded_channel();
    let (desktop_jobs_out, desktop_jobs) = channel(MAX_QUEUED_DROPS);
    // Bound before the bus, the first of the apps' user's processes, so
    // nothing of theirs runs while root hands the socket over.
    let (saves, shell) = bind_shell(config)?;
    let chosen_theme = shell_ipc::load_theme(&config.home, config.user);
    // Held until the Seat stops, when dropping it stops the bus.
    let bus = session_bus(config);

    let frames_ready = Arc::new(Notify::new());
    let dropped_reply = Arc::new(watch::channel(false).0);
    let (stop_io, shutdown) = watch::channel(());
    let notify = Arc::clone(&frames_ready);
    let (pipeline, frames) =
        EncoderPipeline::spawn_with_waker(Instant::now(), move || notify.notify_one())?;
    let encoder = Arc::new(pipeline);
    let (commands, commands_in) = unbounded();
    let (wake, wake_in) = UnixStream::pair()?;
    let (messages_out, messages) = channel(MAX_QUEUED_MESSAGES);
    // Kept alive across `drop(compositor)` and `flush_before_disconnect` so
    // the I/O thread doesn't close the host socket before the container
    // stops its apps and dirty disk pages finish syncing.
    let keep_messages = messages_out.clone();
    let link = Link {
        commands,
        wake,
        messages,
        frames,
        frames_ready,
        dropped_reply: Arc::clone(&dropped_reply),
        shutdown,
        reap_children: config.reap_children,
        egress,
        files: config.files(),
        browser: Browser::new(config.cdp_port),
        jobs,
        desktop_jobs: Some(desktop_jobs),
        shell: Some(shell),
    };
    let io = thread::Builder::new()
        .name("hotseat-control".to_owned())
        .spawn(move || serve(endpoint, link))?;

    let socket = wayland_socket(&config.runtime_dir);
    let x11 = config
        .xwayland
        .as_ref()
        .and_then(|xwayland| bind_x11(xwayland, config.user));
    let launcher = app_launcher(
        config,
        &socket,
        proxy.as_deref(),
        x11.as_ref().map(|(socket, _)| socket.display()),
        bus.as_ref(),
    );
    let app_time_zone = launcher.time_zone();
    let fresh = FreshBrowser::new(config);
    let mut compositor = Compositor::new(
        &socket,
        Desktop {
            viewport: config.viewport,
            theme: shell_ipc::personalize(Theme::default(), chosen_theme.as_ref()),
            mode: SeatMode::default(),
        },
        Arc::clone(&encoder),
        Box::new(message_sink(messages_out, dropped_reply)),
        Box::new(move |request| start_app(&launcher, &fresh, request)),
    )?;
    show_apps(&mut compositor, config);
    compositor.set_desktop_jobs(queue_desktop_jobs(desktop_jobs_out));
    if let Some(user) = config.user {
        std::os::unix::fs::chown(&socket, Some(user.uid), Some(user.gid))?;
    }
    if let Some((socket, binary)) = x11 {
        compositor.enable_xwayland(XWayland::new(
            socket,
            binary,
            config.user,
            &config.runtime_dir,
        ));
    }

    let audio = audio_switch(&encoder, &compositor.audio_control(), config);
    let portal = desktop_portal(config, bus.as_ref(), &compositor);
    let mut session = Session::new(Arc::new(Arbiter::default()), audio)
        .with_jobs(jobs_out)
        .with_a11y(config.a11y_backend())
        .with_shell(config.files(), chosen_theme, saves)
        .with_portal(portal)
        .with_apps(config.app_sources())
        .with_app_time_zone(app_time_zone);
    drop(encoder);
    let result = compositor.run(&commands_in, &wake_in, |compositor, command| {
        session.handle(compositor, command, !commands_in.is_empty())
    });
    // Dropping the session drops the saves' sender so the I/O thread saves
    // the person's last choices; `keep_messages` holds the host connection
    // open while the compositor stops the app container and disks sync,
    // then dropping `(keep_messages, stop_io)` closes it cleanly.
    drop(session);
    drop(compositor);
    flush_before_disconnect(config.reap_children);
    drop((keep_messages, stop_io));
    finish_io(io);
    result.map_err(GuestError::from)
}

/// Flushes dirty disk pages after apps and the container have stopped,
/// before closing the host control socket so `hotseat rm` or Ctrl+C
/// doesn't kill the VM ahead of `sync()`.
fn flush_before_disconnect(reap_children: bool) {
    #[cfg(target_os = "linux")]
    if reap_children {
        rustix::fs::sync();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = reap_children;
}

/// Hands compositor messages to the I/O thread, closing a stalled host's
/// connection rather than silently dropping an awaited action result.
fn message_sink(
    messages_out: MessageSender<GuestMessage>,
    dropped_reply: Arc<watch::Sender<bool>>,
) -> impl FnMut(GuestMessage) + 'static {
    move |message| {
        if let Err(TrySendError::Full(message)) = messages_out.try_send(message) {
            if awaited(&message) {
                tracing::warn!(
                    "the host isn't reading; its connection closes rather than lose an action's result"
                );
                dropped_reply.send_replace(true);
            } else {
                tracing::warn!("the host isn't reading; a message for it was dropped");
            }
        }
    }
}

fn finish_io(io: thread::JoinHandle<io::Result<()>>) {
    match io.join() {
        Ok(Err(error)) => tracing::warn!(%error, "the I/O thread failed"),
        Err(_) => tracing::warn!("the I/O thread panicked"),
        Ok(Ok(())) => {}
    }
}

/// Queues pastes and drops onto the desktop on `queue`, for the I/O
/// thread to run, handing back one too many.
fn queue_desktop_jobs(queue: MessageSender<DesktopJob>) -> DesktopJobs {
    Box::new(move |job| queue.try_send(job).err().map(TrySendError::into_inner))
}

/// Fills the Start menu with the apps, kept up to date as they are
/// installed, and the desktop with the icons of `Desktop` in the apps'
/// home, whose selection an open Quick Look follows.
fn show_apps(compositor: &mut Compositor, config: &GuestConfig) {
    compositor.set_app_sources(config.app_sources());
    compositor.set_quick_look(
        config.runtime_dir.join(crate::preview_app::SOCKET),
        config.user.map(|user| user.uid),
    );
    compositor.set_desktop(DesktopDir::new(
        &config.home,
        config.user,
        config.icon_dirs.clone(),
        config.browser.clone(),
    ));
}

/// Makes the runtime directory, the apps' user's alone.
fn make_runtime_dir(config: &GuestConfig) -> io::Result<()> {
    std::fs::create_dir_all(&config.runtime_dir)?;
    std::fs::set_permissions(&config.runtime_dir, std::fs::Permissions::from_mode(0o700))?;
    if let Some(user) = config.user {
        std::os::unix::fs::chown(&config.runtime_dir, Some(user.uid), Some(user.gid))?;
    }
    Ok(())
}

/// Binds the built-in apps' shell socket in the runtime directory, the
/// apps' user's alone, with the channel the person's choices are saved
/// through. It is bound before any of the user's processes runs, so none
/// can swap it for a link while root sets its mode and owner.
fn bind_shell(config: &GuestConfig) -> io::Result<(watch::Sender<Option<Theme>>, ShellSocket)> {
    let path = shell_ipc::socket_path(&config.runtime_dir);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    if let Some(user) = config.user {
        std::os::unix::fs::lchown(&path, Some(user.uid), Some(user.gid))?;
    }
    let (sender, saves) = watch::channel(None);
    Ok((
        sender,
        ShellSocket {
            listener,
            home: config.home.clone(),
            user: config.user,
            saves,
        },
    ))
}

/// The desktop portal, which apps read the color scheme and reduced-motion
/// preference from, on the apps' session `bus` when there is one.
fn desktop_portal(
    config: &GuestConfig,
    bus: Option<&init::SessionBus>,
    compositor: &Compositor,
) -> Option<PortalHandle> {
    bus?;
    PortalHandle::start(
        config.runtime_dir.join(init::SESSION_BUS),
        compositor.color_scheme(),
        compositor.reduced_motion(),
    )
    .inspect_err(|error| tracing::warn!(%error, "the desktop portal didn't start"))
    .ok()
}

/// The apps' session bus, if the Seat has a `dbus-daemon` and it starts.
fn session_bus(config: &GuestConfig) -> Option<init::SessionBus> {
    let program = config.dbus_daemon.as_deref()?;
    init::start_session_bus(program, &config.runtime_dir, config.user)
        .inspect_err(|error| {
            tracing::warn!(%error, "the session bus didn't start; accessibility trees hold only windows");
        })
        .ok()
}

/// The browser's arguments: the configured ones, then its way out through
/// the egress `proxy` and its `DevTools` on the Seat's loopback alone.
fn browser_args(config: &GuestConfig, proxy: Option<&str>) -> Vec<OsString> {
    let mut args = config.browser_args.clone();
    if let Some(url) = proxy {
        args.push(format!("--proxy-server={url}").into());
    }
    // The pages' accessibility trees, for `a11y_tree`, whether or not a
    // screen reader asks.
    args.push("--force-renderer-accessibility".into());
    args.push("--remote-debugging-address=127.0.0.1".into());
    args.push(format!("--remote-debugging-port={}", config.cdp_port).into());
    // Chromium 136 and later refuse remote debugging on their default
    // profile: the Seat's lives in its home, so it persists with it.
    if !names_profile(&config.browser_args) {
        let mut flag = OsString::from(format!("{USER_DATA_DIR}="));
        flag.push(profile::user_data_dir(&config.home));
        args.push(flag);
    }
    args
}

/// Whether the browser's configured `args` name its profile.
fn names_profile(args: &[OsString]) -> bool {
    args.iter().any(|arg| {
        arg.to_str().is_some_and(|arg| {
            arg == USER_DATA_DIR
                || arg
                    .strip_prefix(USER_DATA_DIR)
                    .is_some_and(|rest| rest.starts_with('='))
        })
    })
}

/// What starts apps: the browser, at the Wayland `socket`, the X11
/// `display`, through the egress `proxy` and on the session `bus`, when
/// there are.
fn app_launcher(
    config: &GuestConfig,
    socket: &Path,
    proxy: Option<&str>,
    display: Option<String>,
    bus: Option<&init::SessionBus>,
) -> AppLauncher {
    #[cfg(target_os = "linux")]
    let pulse_server = Some(crate::audio::Speaker::server(&config.runtime_dir));
    #[cfg(not(target_os = "linux"))]
    let pulse_server = None;
    let launcher = AppLauncher::new(
        config.browser.clone(),
        browser_args(config, proxy),
        socket,
        &config.runtime_dir,
        pulse_server,
        config.user,
    );
    let launcher = match proxy {
        Some(url) => launcher.with_proxy(url),
        None => launcher,
    };
    let launcher = match bus {
        Some(bus) => launcher.with_session_bus(bus.address()),
        None => launcher,
    };
    #[cfg(target_os = "linux")]
    let launcher = match app_container(config) {
        Some(container) => launcher.with_container(container),
        None => launcher,
    };
    match display {
        Some(display) => launcher.with_x11_display(&display),
        None => launcher,
    }
}

/// The app container, when the guest contains apps and it starts.
#[cfg(target_os = "linux")]
fn app_container(config: &GuestConfig) -> Option<Arc<crate::contain::AppContainer>> {
    if !config.contain_apps {
        return None;
    }
    crate::contain::AppContainer::start()
        .inspect_err(|error| {
            tracing::error!(%error, "the app container didn't start; apps run without it and can't use sudo");
        })
        .ok()
        .map(Arc::new)
}

/// How the browser starts afresh at a page with only that page.
#[derive(Debug)]
struct FreshBrowser {
    /// The apps' home, which holds the Seat's profile, unless the
    /// browser's arguments name another.
    home: Option<PathBuf>,
    /// Whose it is.
    user: Option<SeatUser>,
    /// Where its `DevTools` answer while it runs.
    cdp_port: u16,
    /// When a browser launch last succeeded, so back-to-back launches do
    /// not clean the profile while the first browser is still starting up.
    last_launch: Mutex<Option<Instant>>,
}

/// How long the browser's `DevTools` have to answer on the loopback.
const BROWSER_PROBE: Duration = Duration::from_millis(200);
/// Window after spawning the browser during which it may still be starting
/// up before creating `SingletonLock` or binding `DevTools`.
const BROWSER_START_GRACE: Duration = Duration::from_secs(5);

impl FreshBrowser {
    fn new(config: &GuestConfig) -> Self {
        Self {
            home: (!names_profile(&config.browser_args)).then(|| config.home.clone()),
            user: config.user,
            cdp_port: config.cdp_port,
            last_launch: Mutex::new(None),
        }
    }

    fn recently_launched(&self) -> bool {
        lock(&self.last_launch).is_some_and(|at| at.elapsed() < BROWSER_START_GRACE)
    }

    fn note_launch(&self) {
        *lock(&self.last_launch) = Some(Instant::now());
    }

    fn profile_in_use(&self, home: &Path, browser_name: Option<&std::ffi::OsStr>) -> bool {
        if self.recently_launched() || browser_running(self.cdp_port) {
            return true;
        }
        match profile::is_locked(home, self.user, browser_name) {
            Ok(locked) => locked,
            Err(error) => {
                tracing::warn!(%error, "couldn't check browser profile lock; leaving last session alone");
                true
            }
        }
    }
}

/// Starts what `request` asks for with `launcher`. A browser not yet
/// running, asked for a page, forgets its last session first, so it opens
/// only that page.
fn start_app(
    launcher: &AppLauncher,
    fresh: &FreshBrowser,
    request: LaunchRequest<'_>,
) -> io::Result<()> {
    match request {
        LaunchRequest::Browser(url) => {
            if url.is_some()
                && let Some(home) = &fresh.home
                && !fresh.profile_in_use(home, launcher.browser_name())
                && let Err(error) = profile::forget_last_session(home, fresh.user)
            {
                tracing::warn!(%error, "the browser's last session stays; it may reopen its tabs");
            }
            let started = launcher.launch(url);
            if started.is_ok() {
                fresh.note_launch();
            }
            started
        }
        LaunchRequest::Program { program, args } => {
            let started = launcher.launch_command(program, args);
            if started.is_ok() && launcher.is_browser(program) {
                fresh.note_launch();
            }
            started
        }
    }
}

/// Whether the browser runs, by its `DevTools` answering on the loopback:
/// in the app container its processes are out of the guest's sight.
fn browser_running(cdp_port: u16) -> bool {
    let devtools = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, cdp_port));
    std::net::TcpStream::connect_timeout(&devtools, BROWSER_PROBE).is_ok()
}

/// The X11 display's socket and the X server to start for it; `None`, with
/// a warning, when it can't be bound: a Seat without X11 still runs every
/// Wayland app.
fn bind_x11(xwayland: &XWaylandConfig, user: Option<SeatUser>) -> Option<(X11Socket, OsString)> {
    match X11Socket::bind(&xwayland.socket_dir, user) {
        Ok(socket) => Some((socket, xwayland.binary.clone())),
        Err(error) => {
            tracing::warn!(
                %error,
                dir = %xwayland.socket_dir.display(),
                "the X11 display couldn't be bound; X11 apps won't run"
            );
            None
        }
    }
}

/// Turns the virtual speaker on and off, at `audio`'s volume: a no-op
/// where there is none.
#[cfg(target_os = "linux")]
fn audio_switch(
    encoder: &Arc<EncoderPipeline>,
    audio: &Arc<AudioControl>,
    config: &GuestConfig,
) -> Box<dyn FnMut(bool)> {
    let encoder = Arc::clone(encoder);
    let audio = Arc::clone(audio);
    let runtime_dir = config.runtime_dir.clone();
    let home = config.home.clone();
    let user = config.user;
    let mut speaker = None;
    Box::new(move |on| {
        if !on {
            speaker = None;
        } else if speaker.is_none() {
            speaker = Some(crate::audio::Speaker::start(
                Arc::clone(&encoder),
                Arc::clone(&audio),
                &runtime_dir,
                &home,
                user,
            ));
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn audio_switch(
    _encoder: &Arc<EncoderPipeline>,
    _audio: &Arc<AudioControl>,
    _config: &GuestConfig,
) -> Box<dyn FnMut(bool)> {
    Box::new(|on| {
        if on {
            tracing::info!("the virtual speaker needs Linux; the Seat stays silent");
        }
    })
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use hotseat_proto::{RpcError, decode_guest_message};
    use serde_json::{Value, json};

    use super::*;
    use crate::cdp::fake::{FakeCdp, page};

    /// What reaches apps of `events` arriving in one batch.
    fn held(events: Vec<InputEvent>) -> Vec<InputEvent> {
        let mut held = HeldInput::default();
        let mut sent = Vec::new();
        for event in events {
            if HeldInput::holds(&event) {
                sent.extend(held.hold(event));
            } else {
                sent.extend(held.take());
                sent.push(event);
            }
        }
        sent.extend(held.take());
        sent
    }

    fn moved(x: u16) -> InputEvent {
        InputEvent::PointerMove { x, y: 1 }
    }

    fn wheel(x: u16, dy: i32, continuous: bool) -> InputEvent {
        InputEvent::Wheel {
            x,
            y: 1,
            dx: 1,
            dy,
            continuous,
        }
    }

    #[test]
    fn a_batch_of_moves_reaches_apps_as_the_latest() {
        assert_eq!(held(vec![moved(1), moved(2), moved(3)]), [moved(3)]);
        assert_eq!(held(vec![moved(1)]), [moved(1)], "alone, at once");
    }

    #[test]
    fn a_batch_of_scrolls_of_one_kind_adds_up_at_the_latest_point() {
        assert_eq!(
            held(vec![
                wheel(1, 10, true),
                wheel(2, 20, true),
                wheel(3, 5, true)
            ]),
            [InputEvent::Wheel {
                x: 3,
                y: 1,
                dx: 3,
                dy: 35,
                continuous: true,
            }]
        );
        assert_eq!(
            held(vec![wheel(1, i32::MAX, false), wheel(2, 1, false)]),
            [InputEvent::Wheel {
                x: 2,
                y: 1,
                dx: 2,
                dy: i32::MAX,
                continuous: false,
            }],
            "within range"
        );
    }

    #[test]
    fn scrolls_that_cancel_out_reach_apps_as_nothing() {
        let back = InputEvent::Wheel {
            x: 2,
            y: 1,
            dx: -1,
            dy: -10,
            continuous: true,
        };
        assert_eq!(held(vec![wheel(1, 10, true), back]), []);
    }

    #[test]
    fn scrolls_of_two_kinds_and_input_between_keep_their_order() {
        let down = InputEvent::PointerDown {
            x: 2,
            y: 1,
            button: MouseButton::Left,
        };
        let key = InputEvent::KeyDown {
            keysym: 0x61,
            code: "KeyA".to_owned(),
        };
        assert_eq!(
            held(vec![
                wheel(1, 10, true),
                wheel(1, 120, false),
                moved(1),
                moved(2),
                down.clone(),
                moved(3),
                key.clone(),
                wheel(4, 5, true),
                moved(5),
            ]),
            [
                wheel(1, 10, true),
                wheel(1, 120, false),
                moved(2),
                down,
                moved(3),
                key,
                wheel(4, 5, true),
                moved(5),
            ]
        );
    }

    /// Reads the next guest message from `host`.
    fn next(host: &mut UnixStream, received: &mut Vec<u8>) -> GuestMessage {
        loop {
            match decode_guest_message(received) {
                Ok((message, used)) => {
                    received.drain(..used);
                    return message;
                }
                Err(RpcError::Incomplete { .. }) => {}
                Err(error) => panic!("bad message: {error}"),
            }
            let mut chunk = vec![0; 1 << 20];
            let read = host.read(&mut chunk).expect("reads");
            assert_ne!(read, 0, "the writer hung up");
            received.extend_from_slice(&chunk[..read]);
        }
    }

    /// `write_guest` on its own thread, and its other ends.
    struct Writer {
        host: UnixStream,
        messages: tokio::sync::mpsc::Sender<GuestMessage>,
        frames: Sender<StreamFrame>,
        frames_ready: Arc<Notify>,
        thread: thread::JoinHandle<io::Result<()>>,
    }

    fn writer() -> Writer {
        let (host, guest) = UnixStream::pair().expect("pair");
        guest.set_nonblocking(true).expect("non-blocking");
        let (messages_out, mut messages) = channel(16);
        let (_replies_out, mut replies) = channel(16);
        let (frames_out, frames) = unbounded();
        let frames_ready = Arc::new(Notify::new());
        let ready = Arc::clone(&frames_ready);
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let connection =
                    Connection::Unix(tokio::net::UnixStream::from_std(guest).expect("socket"));
                let in_flight = InFlight::default();
                let dropped_reply = watch::channel(false).0;
                let outgoing = Outgoing {
                    frames: &frames,
                    frames_ready: &ready,
                    in_flight: &in_flight,
                    dropped_reply: &dropped_reply,
                };
                write_guest(&connection, &mut messages, &mut replies, outgoing).await
            })
        });
        Writer {
            host,
            messages: messages_out,
            frames: frames_out,
            frames_ready,
            thread,
        }
    }

    fn video(keyframe: bool) -> StreamFrame {
        StreamFrame::Video {
            ts_us: 0,
            keyframe,
            h264: vec![0, 0, 0, 1],
        }
    }

    #[test]
    fn a_result_never_waits_behind_a_backlog_of_stream_frames() {
        let Writer {
            mut host,
            messages: messages_out,
            frames: frames_out,
            frames_ready,
            thread: writer,
        } = writer();
        let mut received = Vec::new();
        messages_out
            .blocking_send(GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            })
            .expect("queued");
        assert!(matches!(
            next(&mut host, &mut received),
            GuestMessage::Ready { .. }
        ));

        // A backlog of large frames: the writer blocks on the first, as the
        // host isn't reading, while a result comes in behind them.
        for _ in 0..20 {
            frames_out
                .send(StreamFrame::Tile {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                    webp: vec![0; 1 << 20],
                })
                .expect("queued");
        }
        frames_ready.notify_one();
        thread::sleep(Duration::from_millis(200));
        messages_out
            .blocking_send(GuestMessage::ActionResult {
                id: 7,
                result: ok(ActionData::Empty),
            })
            .expect("queued");

        let position = (0..20)
            .position(|_| {
                matches!(
                    next(&mut host, &mut received),
                    GuestMessage::ActionResult { id: 7, .. }
                )
            })
            .expect("the result arrives");
        assert!(position <= 1, "the result came after {position} frames");
        drop(messages_out);
        drop(host);
        let _ = writer.join();
    }

    #[test]
    fn a_new_host_gets_no_video_before_a_keyframe() {
        let Writer {
            mut host,
            messages: messages_out,
            frames: frames_out,
            frames_ready,
            thread: writer,
        } = writer();
        messages_out
            .blocking_send(GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            })
            .expect("queued");
        let mut received = Vec::new();
        assert!(matches!(
            next(&mut host, &mut received),
            GuestMessage::Ready { .. }
        ));
        // Deltas encoded before the host connected depend on frames it
        // never got.
        for frame in [video(false), video(false), video(true), video(false)] {
            frames_out.send(frame).expect("queued");
            frames_ready.notify_one();
        }
        assert_eq!(
            next(&mut host, &mut received),
            GuestMessage::Stream(video(true))
        );
        assert_eq!(
            next(&mut host, &mut received),
            GuestMessage::Stream(video(false))
        );
        drop(messages_out);
        assert!(writer.join().expect("no panic").is_ok());
    }

    #[test]
    fn a_browser_profile_the_image_names_is_kept() {
        let mut config = GuestConfig {
            endpoint: Endpoint::Unix(PathBuf::from("/nonexistent")),
            runtime_dir: PathBuf::from("/nonexistent"),
            viewport: Viewport::default(),
            browser: "chromium".into(),
            browser_args: Vec::new(),
            egress: None,
            user: None,
            reap_children: false,
            contain_apps: false,
            xwayland: None,
            files_dir: None,
            home: PathBuf::from("/nonexistent"),
            cdp_port: cdp::DEFAULT_CDP_PORT,
            apps_dirs: Vec::new(),
            icon_dirs: Vec::new(),
            dbus_daemon: None,
            a11y: None,
        };
        let profiles = |config: &GuestConfig| -> Vec<OsString> {
            browser_args(config, None)
                .into_iter()
                .filter(|arg| arg.to_string_lossy().starts_with("--user-data-dir"))
                .collect()
        };
        let mut seat = OsString::from("--user-data-dir=");
        seat.push("/nonexistent/.config/hotseat-chromium");
        assert_eq!(profiles(&config), [seat.clone()]);
        for named in [
            vec!["--user-data-dir=/profile".into()],
            vec!["--user-data-dir".into(), "/profile".into()],
        ] {
            config.browser_args = named;
            assert_eq!(
                browser_args(&config, None).len(),
                config.browser_args.len() + 3
            );
            assert!(!profiles(&config).contains(&seat));
        }
        // A flag that only starts the same is another flag.
        config.browser_args = vec!["--user-data-directory=/x".into()];
        assert!(profiles(&config).contains(&seat));
    }

    #[test]
    fn shutdown_stops_the_io_thread_while_it_writes_to_a_host_that_stopped_reading() {
        let path = std::env::temp_dir().join(format!("hotseat-io-{}", std::process::id()));
        let endpoint = Endpoint::Unix(path.clone()).bind().expect("binds");
        let (commands, commands_in) = unbounded();
        let (wake, _wake_in) = UnixStream::pair().expect("pair");
        let (messages_out, messages) = channel(64);
        let (_frames_out, frames) = unbounded();
        let (stop_io, shutdown) = watch::channel(());
        let link = Link {
            commands,
            wake,
            messages,
            frames,
            frames_ready: Arc::new(Notify::new()),
            dropped_reply: Arc::new(watch::channel(false).0),
            shutdown,
            reap_children: false,
            egress: None,
            files: FilesRoot::new(std::env::temp_dir().join("hotseat-io-files"), None),
            browser: Browser::new(cdp::DEFAULT_CDP_PORT),
            jobs: tokio::sync::mpsc::unbounded_channel().1,
            desktop_jobs: None,
            shell: None,
        };
        let io = thread::spawn(move || serve(endpoint, link));
        let host = UnixStream::connect(&path).expect("connects");
        assert!(matches!(
            commands_in.recv_timeout(Duration::from_secs(5)),
            Ok(Command::Connected)
        ));
        // Far more than the socket holds: the host reads none of it.
        messages_out
            .blocking_send(GuestMessage::Ready {
                viewport: Viewport::default(),
                mode: SeatMode::Agent,
            })
            .expect("queued");
        for _ in 0..32 {
            let tile = StreamFrame::Tile {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                webp: vec![0; 1 << 20],
            };
            messages_out
                .blocking_send(GuestMessage::Stream(tile))
                .expect("queued");
        }
        thread::sleep(Duration::from_millis(200));
        assert!(!io.is_finished(), "the writer must be stuck on the host");

        // The Seat shuts down as `run` does: the compositor's end closes,
        // then the signal.
        drop(messages_out);
        drop(stop_io);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !io.is_finished() {
            assert!(Instant::now() < deadline, "the I/O thread hung on shutdown");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(io.join().expect("no panic").is_ok());
        drop(host);
        let _ = std::fs::remove_file(&path);
    }

    const MIB: usize = 1024 * 1024;

    /// A CDP command for the fake browser, `pad` bytes larger than bare.
    fn command(id: u64, method: &str, pad: usize) -> String {
        json!({ "id": id, "method": method, "params": { "pad": "x".repeat(pad) } }).to_string()
    }

    /// What a connection's CDP sessions are served with, beside the fake
    /// browser, on a runtime of one thread as the guest's I/O thread is.
    struct CdpHarness {
        fake: FakeCdp,
        files: FilesRoot,
        tasks: Tasks,
        replies: MessageSender<GuestMessage>,
        from_guest: MessageReceiver<GuestMessage>,
        sessions: CdpSessions,
    }

    impl CdpHarness {
        async fn start() -> Self {
            let (replies, from_guest) = channel(64);
            Self {
                fake: FakeCdp::start(|port| json!([page(port, "A")])).await,
                files: FilesRoot::new(std::env::temp_dir().join("hotseat-cdp-files"), None),
                tasks: Tasks::default(),
                replies,
                from_guest,
                sessions: CdpSessions::default(),
            }
        }

        async fn next(&mut self) -> GuestMessage {
            tokio::time::timeout(Duration::from_secs(10), self.from_guest.recv())
                .await
                .expect("in time")
                .expect("a message")
        }

        async fn open(&mut self, session: u64, target: Option<&str>) {
            let target = target.map(|target| target.parse().expect("valid"));
            let serving = Serving {
                files: &self.files,
                browser: Browser::new(self.fake.port),
                replies: &self.replies,
                tasks: &self.tasks,
            };
            self.sessions.open(serving, session, target).await;
            assert!(matches!(
                self.next().await,
                GuestMessage::CdpOpened { session: opened, .. } if opened == session
            ));
        }

        async fn send(&mut self, session: u64, text: String) {
            let serving = Serving {
                files: &self.files,
                browser: Browser::new(self.fake.port),
                replies: &self.replies,
                tasks: &self.tasks,
            };
            self.sessions.send(serving, session, text).await;
        }

        /// Stalls `session`'s browser, then sends it commands until more
        /// than 15 MiB of the 16 MiB budget wait for it, past what the
        /// sockets between take.
        async fn stall(&mut self, session: u64) {
            self.send(session, command(1, "Fake.stall", 0)).await;
            for id in 2..256 {
                if self.sessions.budget.used() > 15 * MIB {
                    assert!(self.from_guest.try_recv().is_err(), "nothing closed");
                    return;
                }
                self.send(session, command(id, "Fake.echo", MIB / 2)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            }
            panic!("the browser never stalled");
        }

        /// `session`'s messages until the reply to `id`.
        async fn reply(&mut self, session: u64, id: u64) -> Value {
            loop {
                match self.next().await {
                    GuestMessage::CdpMessage {
                        session: from,
                        text,
                    } if from == session => {
                        let message: Value = serde_json::from_str(&text).expect("JSON");
                        if message["id"] == id {
                            return message;
                        }
                    }
                    other => panic!("expected session {session}'s messages, got {other:?}"),
                }
            }
        }
    }

    fn cdp_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn a_host_closing_a_stalled_cdp_session_gives_its_bytes_back_at_once() {
        cdp_runtime().block_on(async {
            let mut harness = CdpHarness::start().await;
            harness.open(1, None).await;
            harness.stall(1).await;

            // The host closes it while its relay waits on the browser.
            harness.sessions.close(1);
            assert_eq!(harness.sessions.budget.used(), 0);

            // A new session carries a message as large as the budget had
            // left before.
            harness.open(2, Some("A")).await;
            harness.send(2, command(7, "Fake.echo", 3 * MIB)).await;
            let reply = harness.reply(2, 7).await;
            assert_eq!(
                reply["result"]["params"]["pad"].as_str().map(str::len),
                Some(3 * MIB)
            );
            assert_eq!(harness.sessions.budget.used(), 0);
        });
    }

    #[test]
    fn a_stalled_cdp_session_gives_way_to_a_healthy_one_when_the_budget_is_full() {
        cdp_runtime().block_on(async {
            let mut harness = CdpHarness::start().await;
            harness.open(1, None).await;
            harness.stall(1).await;
            harness.open(2, Some("A")).await;

            // The healthy session's message doesn't fit beside the stalled
            // one's: the stalled one, holding the most, goes.
            harness.send(2, command(7, "Fake.echo", 3 * MIB)).await;
            assert!(harness.sessions.budget.used() <= 4 * MIB);
            assert!(!harness.sessions.open.contains_key(&1));
            let GuestMessage::CdpClosed {
                session: 1, code, ..
            } = harness.next().await
            else {
                panic!("expected the stalled session to close");
            };
            assert_eq!(code.as_deref(), Some("overloaded"));

            // The healthy one carries on, uninterrupted.
            for id in 7..10 {
                if id > 7 {
                    harness.send(2, command(id, "Fake.echo", 3 * MIB)).await;
                }
                let reply = harness.reply(2, id).await;
                assert_eq!(
                    reply["result"]["params"]["pad"].as_str().map(str::len),
                    Some(3 * MIB)
                );
            }
            assert_eq!(harness.sessions.budget.used(), 0);
        });
    }
}
