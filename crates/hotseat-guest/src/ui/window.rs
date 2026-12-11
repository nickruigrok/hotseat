//! A Wayland window for the built-in apps: one decorated toplevel that an
//! [`AppView`] draws with `tiny-skia`, double-buffered in shared memory,
//! which can put text and files on the clipboard and paste them from it,
//! take files dropped on it, and drag files out of it.
//!
//! Each frame is drawn whole and compared with the one shown before it:
//! only the rectangle that changed is written to shared memory and
//! damaged, so a keystroke or a hover sends the compositor, and the
//! viewers, a few rows rather than the whole window. A frame that changed
//! nothing isn't committed at all.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use thiserror::Error;
use tiny_skia::Pixmap;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{BindError, GlobalError, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    ConnectError, Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
    delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::draw::LabelCache;
use crate::damage::Rect;
use crate::file_uri::{self, COPIED_FILES, MAX_LIST_BYTES, URI_LIST};
use crate::shell::TextRenderer;
use crate::wayland::cursor_shape::shape_value;
use crate::wayland::keys::{CAPS_LOCK, CONTROL, KEY_V};

/// The left and right mouse buttons' Linux input codes.
const BUTTON_LEFT: u32 = 0x110;
const BUTTON_RIGHT: u32 = 0x111;
/// The largest window drawn, either way round, so a configure can't ask
/// for a huge buffer; a window whose buffer would be larger at the
/// screen's scale is drawn at 1x.
const MAX_SIDE: u32 = 8192;
/// The largest buffer scale taken from the compositor.
const MAX_SCALE: u32 = 4;
/// How far one notch of a mouse wheel scrolls, in pixels; a touchpad
/// scrolls pixel for pixel.
const WHEEL_NOTCH: f32 = 48.0;
/// The pixels in one unit of a continuous `wl_pointer.axis`: the
/// compositor sends a touchpad's pixels divided by this, the scale web
/// browsers read the axis at.
const AXIS_PIXELS_PER_UNIT: f32 = 12.0;
/// The types text is put on the clipboard as.
const TEXT_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
/// The types text is pasted from, the best first.
const PASTE_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// The most pasted text read; more is refused whole.
const MAX_PASTE_BYTES: usize = 64 * 1024;
/// How long another app has to hand over a paste or a drop, so one that
/// never writes can't freeze the window.
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the pointer did, in window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEvent {
    /// It moved, or entered the window, here.
    Motion { x: i32, y: i32 },
    /// The left button went down here with `modifiers` held (see
    /// [`AppView::on_key`]).
    Press { x: i32, y: i32, modifiers: u32 },
    /// The left button came up here.
    Release { x: i32, y: i32 },
    /// The right button went down here: a context menu's click.
    Menu { x: i32, y: i32 },
    /// It left the window.
    Leave,
}

/// What a view puts on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    /// Text.
    Text(String),
    /// Files: `cut`, to be moved where they are pasted, or copied.
    Files { cut: bool, paths: Vec<PathBuf> },
}

impl Copied {
    /// The types it is offered as.
    const fn mimes(&self) -> &'static [&'static str] {
        match self {
            Self::Text(_) => &TEXT_MIMES,
            Self::Files { .. } => &[COPIED_FILES, URI_LIST],
        }
    }

    /// What it is as `mime`, one of its types.
    fn bytes(&self, mime: &str) -> Vec<u8> {
        match self {
            Self::Text(text) => text.as_bytes().to_vec(),
            Self::Files { cut, paths } if mime == COPIED_FILES => {
                file_uri::copied_files(*cut, paths)
            }
            Self::Files { paths, .. } => file_uri::uri_list(paths),
        }
    }
}

/// How dropped files are to be taken, as the dragging app and the window
/// agreed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropAction {
    /// Copied, the originals left where they are.
    Copy,
    /// Moved: the dragging app deletes its originals once the drop is
    /// finished.
    Move,
}

/// What a view asks of its window, after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Put this on the clipboard.
    Copy(Copied),
    /// Paste the clipboard: its files through [`AppView::on_paste_files`],
    /// or else its text through [`AppView::on_paste`].
    Paste,
    /// Empty the clipboard, as files cut and pasted leave it.
    ClearClipboard,
    /// Drag these files on, out of the window: the desktop or the app
    /// under the pointer takes them where it lets go.
    Drag(Vec<PathBuf>),
    /// Draw the window again, as when a key the view didn't take put its
    /// tooltip away.
    Redraw,
    /// Close the window, ending the app.
    Close,
}

/// A built-in app's contents. Each handler returns whether the window
/// must be drawn again.
pub trait AppView {
    /// The smallest a person can make the window.
    const MIN_SIZE: (i32, i32) = (480, 360);
    /// The largest a person can make the window, when bounded (compact
    /// dialogs and progress sheets).
    const MAX_SIZE: Option<(i32, i32)> = None;
    /// Whether files dropped on it may be moved to it. A view that only
    /// reads what is dropped, as a viewer does, takes copies alone, so the
    /// dragging app never deletes the files it dropped.
    const TAKES_MOVES: bool = true;
    /// The window's title.
    fn title(&self) -> &str;
    /// The app's id, matching its desktop entry.
    fn app_id(&self) -> &str;
    /// A font file path or name for labels, or `None` for the default font.
    fn font(&self) -> Option<&str> {
        None
    }
    /// Draws the whole window, `width` by `height` screen pixels, into
    /// `pixmap`, which has `labels.scale()` pixels to each of them.
    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32);
    /// The pointer moved, pressed or left.
    fn on_pointer(&mut self, event: PointerEvent) -> bool;
    /// The wheel or touchpad scrolled by `delta` pixels, across and down
    /// (right and down are positive), at `x`, `y`: to glide there when
    /// `smooth`, as a wheel's notches do, else to move there at once, as a
    /// touchpad's already smooth scroll does.
    fn on_scroll(&mut self, x: i32, y: i32, delta: (f32, f32), smooth: bool) -> bool;
    /// A key, by its Linux input code, went down or up with `modifiers`
    /// held (`wl_keyboard`'s depressed modifier mask, and Caps Lock while
    /// it is locked). Returns whether the view took it; Ctrl+V left over
    /// pastes the clipboard, as [`Request::Paste`] does.
    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool;
    /// Text pasted. Returns whether the window must be drawn again.
    fn on_paste(&mut self, _text: &str) -> bool {
        false
    }
    /// Files pasted: `cut`, to be moved, or copied.
    fn on_paste_files(&mut self, _cut: bool, _paths: Vec<PathBuf>) -> bool {
        false
    }
    /// The clipboard changed: whether it holds files now, and whether it
    /// still holds what this window put there.
    fn on_clipboard(&mut self, _files: bool, _own: bool) -> bool {
        false
    }
    /// The window is now `width` by `height`.
    fn on_resize(&mut self, width: u32, height: u32);
    /// The keyboard's modifiers changed to `modifiers` (see
    /// [`AppView::on_key`]), as a scroll with Ctrl held needs to know.
    fn on_modifiers(&mut self, _modifiers: u32) {}
    /// The person asked to close the window from its titlebar. Returns
    /// whether it closes now; a view that first asks, as one with unsaved
    /// changes does, keeps it open and closes it later with
    /// [`Request::Close`].
    fn on_close(&mut self) -> bool {
        true
    }
    /// The window gained or lost the keyboard focus.
    fn on_focus(&mut self, _focused: bool) -> bool {
        false
    }
    /// The compositor sent a configure event after the window was shown,
    /// such as when the desktop's theme changed.
    fn on_configure(&mut self) -> bool {
        false
    }
    /// The CSS name of the cursor to show where the pointer last moved,
    /// such as `"pointer"` over something to click or `"text"` over a
    /// field.
    fn cursor(&self) -> &'static str {
        "default"
    }
    /// Whether something is moving, so the window draws again on the
    /// compositor's next frame; when nothing is, it draws only on events.
    fn animating(&self) -> bool {
        false
    }
    /// Ends every animation where it is heading, as a still picture of
    /// the window shows it: settled.
    fn finish_animations(&mut self) {}
    /// When the view next changes by itself, with no event, such as a
    /// tooltip due to show: the window wakes then for
    /// [`AppView::on_deadline`]. With none, it sleeps until an event.
    fn deadline(&self) -> Option<Instant> {
        None
    }
    /// [`AppView::deadline`] came, at `now`. Returns whether the window
    /// must be drawn again.
    fn on_deadline(&mut self, _now: Instant) -> bool {
        false
    }
    /// What else the window waits on besides the compositor, such as
    /// folders watched ([`crate::watch::DirWatch`]), a socket or a
    /// worker's pipe: once any is readable, the window wakes for
    /// [`AppView::on_watch`], which reads what each holds until it no
    /// longer does, never waiting on one that holds nothing.
    fn watch_fds(&self) -> Vec<BorrowedFd<'_>> {
        Vec::new()
    }
    /// One of [`AppView::watch_fds`] is readable. Returns whether the
    /// window must be drawn again.
    fn on_watch(&mut self) -> bool {
        false
    }
    /// What the view asks of the window, asked for after every key and
    /// pointer event, and every wake by itself, until there is nothing
    /// more.
    fn take_request(&mut self) -> Option<Request> {
        None
    }
    /// Files dragged over the window moved to `x`, `y`: `paths` when they
    /// are the window's own, dragged out of it and back, else none, as
    /// another app's files are known only once dropped.
    fn on_drag_motion(&mut self, _x: i32, _y: i32, _paths: &[PathBuf]) -> bool {
        false
    }
    /// Files dragged over the window left it, or a drag out of it ended,
    /// dropped or not.
    fn on_drag_leave(&mut self) -> bool {
        false
    }
    /// Files were dropped at `x`, `y`, to be moved or copied as `action`
    /// says. Returns whether the view took them all: only then is the
    /// drop finished, so a dragging app that moves deletes its originals;
    /// a drop refused or failed is let go, and the dragging app hears it
    /// was cancelled. A view that takes no files refuses every drop.
    fn on_drop(&mut self, _x: i32, _y: i32, _paths: Vec<PathBuf>, _action: DropAction) -> bool {
        false
    }
    /// Files pasted or dropped were refused whole: too many to take
    /// ([`file_uri::too_long`]). Returns whether the window must be drawn
    /// again.
    fn on_too_many_files(&mut self) -> bool {
        false
    }
}

/// Why a window couldn't run.
#[derive(Debug, Error)]
pub enum WindowError {
    /// There is no Wayland compositor to connect to.
    #[error(transparent)]
    Connect(#[from] ConnectError),
    /// The compositor's globals couldn't be listed.
    #[error(transparent)]
    Globals(#[from] GlobalError),
    /// The compositor lacks a global a window needs.
    #[error(transparent)]
    Bind(#[from] BindError),
    /// The connection failed.
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    /// The shared memory couldn't be made or written.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Opens `view` in a window of `size` on the desktop the environment names
/// (`WAYLAND_DISPLAY`) and runs it until the window is closed.
///
/// # Errors
///
/// When the compositor can't be reached, lacks what a window needs, or the
/// connection fails.
pub fn run<V: AppView + 'static>(view: V, size: (u32, u32)) -> Result<(), WindowError> {
    run_on(&Connection::connect_to_env()?, view, size)
}

/// [`run`], on a connection made already.
///
/// # Errors
///
/// When the compositor lacks what a window needs, or the connection fails.
pub fn run_on<V: AppView + 'static>(
    conn: &Connection,
    view: V,
    size: (u32, u32),
) -> Result<(), WindowError> {
    let (globals, mut queue) = registry_queue_init::<State<V>>(conn)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ())?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=3, ())?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=8, ())?;
    let pointer = seat.get_pointer(&qh, ());
    seat.get_keyboard(&qh, ());
    // Standard cursors by name: a compositor without them shows its own.
    let cursor_shape = globals
        .bind::<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, _, _>(&qh, 1..=1, ())
        .ok()
        .map(|manager| manager.get_pointer(&pointer, &qh, ()));
    // The clipboard and drops: a compositor without them still shows the
    // window.
    let data = globals
        .bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(&qh, 3..=3, ())
        .ok()
        .map(|manager| {
            let device = manager.get_data_device(&seat, &qh, ());
            (manager, device)
        });

    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title(view.title().to_owned());
    toplevel.set_app_id(view.app_id().to_owned());
    toplevel.set_min_size(V::MIN_SIZE.0, V::MIN_SIZE.1);
    if let Some((max_w, max_h)) = V::MAX_SIZE {
        toplevel.set_max_size(max_w, max_h);
    }
    // The compositor draws the titlebar; one without decorations to offer
    // still shows the window.
    if let Ok(decorations) =
        globals.bind::<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, _, _>(&qh, 1..=1, ())
    {
        decorations
            .get_toplevel_decoration(&toplevel, &qh, ())
            .set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
    }
    surface.commit();

    let font = view.font().map(str::to_owned);
    let labels = LabelCache::new(TextRenderer::new(font.as_deref()));
    let title = view.title().to_owned();
    let mut state = State {
        view,
        toplevel,
        title,
        font,
        labels,
        surface,
        shm,
        buffers: None,
        generation: 0,
        size,
        scale: 1,
        pending: None,
        configured: false,
        dirty: true,
        frame_callback: None,
        closed: false,
        pointer: Pointer::default(),
        cursor_shape,
        modifiers: 0,
        serial: 0,
        press_serial: 0,
        data,
        selection: None,
        copied: None,
        dragging: None,
        drag: None,
        frame: None,
        shown: None,
        bytes: Vec::new(),
    };
    state.view.on_resize(size.0, size.1);
    while !state.closed {
        let deadline = state.view.deadline();
        if dispatch_until(&mut queue, &mut state, deadline)? && state.view.on_watch() {
            state.dirty = true;
        }
        let now = Instant::now();
        if state.view.deadline().is_some_and(|due| due <= now) && state.view.on_deadline(now) {
            state.dirty = true;
        }
        // What the view asks for by itself, as when its worker ended.
        state.serve(conn, &qh);
        if !state.closed && state.configured && state.dirty {
            state.draw(&qh)?;
        }
    }
    Ok(())
}

/// Reads what a worker's wake pipe holds once it is readable, as an
/// [`AppView::on_watch`] does: returns whether the worker ended, closing it.
pub fn read_wakes(wake: &mut impl Read) -> bool {
    let mut wakes = [0; 64];
    loop {
        match wake.read(&mut wakes) {
            Ok(read) => return read == 0,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return true,
        }
    }
}

/// Dispatches what the compositor sent, waiting for it, or for the view's
/// [`AppView::watch_fds`], no later than `deadline`, or for ever without
/// one. Returns whether any of the view's watches is readable.
fn dispatch_until<V: AppView + 'static>(
    queue: &mut EventQueue<State<V>>,
    state: &mut State<V>,
    deadline: Option<Instant>,
) -> Result<bool, WindowError> {
    if queue.dispatch_pending(state)? > 0 {
        return Ok(false);
    }
    queue.flush().map_err(DispatchError::from)?;
    let mut watched = false;
    if let Some(guard) = queue.prepare_read() {
        let timeout = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(left.subsec_nanos()),
            }
        });
        let readable = {
            let fd = guard.connection_fd();
            let views = state.view.watch_fds();
            let mut fds = vec![PollFd::new(&fd, PollFlags::IN | PollFlags::ERR)];
            fds.extend(views.iter().map(|view| PollFd::new(view, PollFlags::IN)));
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) => {
                    watched = fds.iter().skip(1).any(|fd| !fd.revents().is_empty());
                    fds.first().is_some_and(|fd| !fd.revents().is_empty())
                }
                Err(rustix::io::Errno::INTR) => false,
                Err(error) => return Err(io::Error::from(error).into()),
            }
        };
        // Unread, the guard lets go of the read when dropped.
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(DispatchError::from(error).into()),
            }
        }
    }
    queue.dispatch_pending(state)?;
    Ok(watched)
}

/// A drag of files over the window: its offer, where it is, and the
/// action the compositor agreed for it.
struct DragOver {
    offer: wl_data_offer::WlDataOffer,
    at: (i32, i32),
    action: DndAction,
}

/// Two buffers in one shared-memory pool, drawn into in turn.
struct Buffers {
    file: File,
    pool: wl_shm_pool::WlShmPool,
    handles: [wl_buffer::WlBuffer; 2],
    /// Whether the compositor still holds each.
    busy: [bool; 2],
    /// What each lacks of the frame shown last.
    stale: Stale,
    size: (u32, u32),
    /// The buffer scale they were made for: a new one shows every pixel
    /// anew.
    scale: u32,
}

/// Where each of two buffers drawn into in turn differs from the frame
/// shown last: all of it until it is first written, then what frames
/// shown from the other buffer changed since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stale([Option<Rect>; 2]);

impl Stale {
    /// Two buffers of `whole`, neither written yet.
    const fn new(whole: Rect) -> Self {
        Self([Some(whole); 2])
    }

    /// Shows a frame from buffer `slot`, `changed` being what differs from
    /// the frame shown before it: returns what must be written into that
    /// buffer to hold the new frame, and counts the change against the
    /// other buffer.
    fn show(&mut self, slot: usize, changed: Option<Rect>) -> Option<Rect> {
        let mut write = None;
        for (index, stale) in self.0.iter_mut().enumerate() {
            if index == slot {
                write = union(stale.take(), changed);
            } else {
                *stale = union(*stale, changed);
            }
        }
        write
    }
}

/// Both rectangles' bounds, or either alone.
fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.union(b)),
        (a, b) => a.or(b),
    }
}

/// The smallest rectangle holding every pixel where `after` differs from
/// `before`; all of `after` when their sizes differ, and `None` when no
/// pixel changed. Rows are compared whole first, so an unchanged row costs
/// one comparison of its bytes.
fn changed_rect(before: Option<&Pixmap>, after: &Pixmap) -> Option<Rect> {
    let side = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
    let whole = || Rect::new(0, 0, side(after.width()), side(after.height()));
    let Some(before) = before
        .filter(|before| (before.width(), before.height()) == (after.width(), after.height()))
    else {
        return whole();
    };
    let stride = usize::try_from(after.width())
        .unwrap_or(usize::MAX)
        .saturating_mul(4);
    // Left, right (exclusive), top and bottom (exclusive) in pixels.
    let mut bounds: Option<(usize, usize, usize, usize)> = None;
    let rows = before
        .data()
        .chunks_exact(stride)
        .zip(after.data().chunks_exact(stride));
    for (y, (old, new)) in rows.enumerate() {
        if old == new {
            continue;
        }
        let (old, new) = (old.as_chunks::<4>().0, new.as_chunks::<4>().0);
        let differs = |(a, b): (&[u8; 4], &[u8; 4])| a != b;
        let (Some(left), Some(from_right)) = (
            old.iter().zip(new).position(differs),
            old.iter().rev().zip(new.iter().rev()).position(differs),
        ) else {
            continue;
        };
        let right = old.len() - from_right;
        bounds = Some(match bounds {
            Some((l, r, top, _)) => (l.min(left), r.max(right), top, y + 1),
            None => (left, right, y, y + 1),
        });
    }
    let (left, right, top, bottom) = bounds?;
    let to_side = |pixels: usize| i32::try_from(pixels).unwrap_or(i32::MAX);
    Rect::new(
        to_side(left),
        to_side(top),
        to_side(right - left),
        to_side(bottom - top),
    )
}

/// Writes `rect` of `frame` through `write`, at byte offsets into a
/// buffer of the frame's size, as the little-endian ARGB words `wl_shm`
/// takes: one write for whole rows, else one per row. `bytes` holds the
/// converted pixels, reused from frame to frame.
fn write_rect(
    frame: &Pixmap,
    rect: Rect,
    bytes: &mut Vec<u8>,
    mut write: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let outside = || io::Error::new(io::ErrorKind::InvalidInput, "rectangle outside the frame");
    let pixels = |value: i32| usize::try_from(value).map_err(|_| outside());
    let (x, y, width, height) = (
        pixels(rect.x())?,
        pixels(rect.y())?,
        pixels(rect.width())?,
        pixels(rect.height())?,
    );
    let stride = usize::try_from(frame.width()).map_err(|_| outside())? * 4;
    let row_bytes = width * 4;
    if x * 4 + row_bytes > stride {
        return Err(outside());
    }
    bytes.clear();
    for row in y..y + height {
        let start = row * stride + x * 4;
        let source = frame
            .data()
            .get(start..start + row_bytes)
            .ok_or_else(outside)?;
        // Premultiplied RGBA to the little-endian ARGB words `wl_shm` takes.
        bytes.extend(
            source
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, a]| [b, g, r, a]),
        );
    }
    let offset = |byte: usize| u64::try_from(byte).map_err(|_| outside());
    if row_bytes == stride {
        return write(offset(y * stride)?, bytes);
    }
    for (index, row) in bytes.chunks_exact(row_bytes).enumerate() {
        write(offset((y + index) * stride + x * 4)?, row)?;
    }
    Ok(())
}

impl Drop for Buffers {
    fn drop(&mut self) {
        for buffer in &self.handles {
            buffer.destroy();
        }
        self.pool.destroy();
    }
}

/// Where the pointer is, and how its current frame scrolls.
#[derive(Default)]
struct Pointer {
    at: (i32, i32),
    /// The serial of its entering the window, while it is over it, which
    /// setting the cursor names.
    entered: Option<u32>,
    /// The cursor last set since it entered.
    cursor: Option<&'static str>,
    /// Scroll accumulated in this pointer frame, dispatched once on `Frame`.
    scroll: ScrollFrame,
}

/// Scroll events collected in one Wayland pointer frame before `Frame`.
/// `axis_value120` replaces `axis` independently on each axis, so a notched
/// wheel along one axis never suppresses a continuous scroll along the other.
#[derive(Default)]
struct ScrollFrame {
    axis: (f32, f32),
    notched: (f32, f32),
    has_notched: (bool, bool),
}

impl ScrollFrame {
    fn add_notched(&mut self, axis: wl_pointer::Axis, pixels: f32) {
        match axis {
            wl_pointer::Axis::HorizontalScroll => {
                self.has_notched.0 = true;
                self.notched.0 += pixels;
            }
            wl_pointer::Axis::VerticalScroll => {
                self.has_notched.1 = true;
                self.notched.1 += pixels;
            }
            _ => {}
        }
    }

    fn add_axis(&mut self, axis: wl_pointer::Axis, pixels: f32) {
        match axis {
            wl_pointer::Axis::HorizontalScroll => self.axis.0 += pixels,
            wl_pointer::Axis::VerticalScroll => self.axis.1 += pixels,
            _ => {}
        }
    }

    /// Combines the frame's horizontal and vertical deltas, preferring
    /// `axis_value120` per axis, and reports whether either axis was notched.
    fn finish(self) -> Option<((f32, f32), bool)> {
        let dx = if self.has_notched.0 {
            self.notched.0
        } else {
            self.axis.0
        };
        let dy = if self.has_notched.1 {
            self.notched.1
        } else {
            self.axis.1
        };
        let smooth = self.has_notched.0 || self.has_notched.1;
        (dx != 0.0 || dy != 0.0).then_some(((dx, dy), smooth))
    }
}

struct State<V> {
    view: V,
    toplevel: xdg_toplevel::XdgToplevel,
    /// The title the compositor was last told, told again once the view's
    /// changes, as Quick Look's does when it shows another file in place.
    title: String,
    font: Option<String>,
    labels: LabelCache,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    buffers: Option<Buffers>,
    /// Counts the buffers made, so a release of a replaced one is ignored.
    generation: u32,
    size: (u32, u32),
    /// The buffer scale the compositor prefers for the window.
    scale: u32,
    /// The size the last toplevel configure asked for.
    pending: Option<(i32, i32)>,
    configured: bool,
    dirty: bool,
    /// The frame callback asked for and not yet done, so drawing again
    /// before it is doesn't ask for another.
    frame_callback: Option<wl_callback::WlCallback>,
    closed: bool,
    pointer: Pointer,
    /// Sets the cursor by name, when the compositor offers it.
    cursor_shape: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    modifiers: u32,
    /// The last input event's serial, which a copy must name.
    serial: u32,
    /// The last press of the left button's serial, which a drag out of the
    /// window must name.
    press_serial: u32,
    /// The clipboard and drops, when the compositor offers them.
    data: Option<(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    )>,
    /// What the clipboard holds, as the compositor offers it.
    selection: Option<wl_data_offer::WlDataOffer>,
    /// What this window put on the clipboard last, while it is still
    /// there: pasted as it is, since the compositor may not have read it
    /// yet.
    copied: Option<(wl_data_source::WlDataSource, Arc<Copied>)>,
    /// The files this window drags out of it, while the drag lasts.
    dragging: Option<(wl_data_source::WlDataSource, Arc<Copied>)>,
    /// A drag of files over the window.
    drag: Option<DragOver>,
    /// The frame the view draws into, kept between frames.
    frame: Option<Pixmap>,
    /// The frame shown last, which the next is compared with.
    shown: Option<Pixmap>,
    /// The changed pixels in the compositor's byte order.
    bytes: Vec<u8>,
}

impl<V: AppView + 'static> State<V> {
    /// Draws the view into a free buffer and shows it; with none free,
    /// waits for one to come back.
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<(), WindowError> {
        if self.view.title() != self.title {
            self.view.title().clone_into(&mut self.title);
            self.toplevel.set_title(self.title.clone());
        }
        let (width, height) = self.size;
        let scale = self.buffer_scale();
        let physical = (width * scale, height * scale);
        if self
            .buffers
            .as_ref()
            .is_none_or(|buffers| (buffers.size, buffers.scale) != (physical, scale))
        {
            self.buffers = None;
            self.shown = None;
            self.generation = self.generation.wrapping_add(1);
            self.buffers = Some(self.make_buffers(qh, physical, scale)?);
        }
        let Some(buffers) = &mut self.buffers else {
            return Ok(());
        };
        let Some(free) = buffers.busy.iter().position(|busy| !busy) else {
            return Ok(());
        };
        if self
            .frame
            .as_ref()
            .is_none_or(|frame| (frame.width(), frame.height()) != physical)
        {
            self.frame = Pixmap::new(physical.0, physical.1);
        }
        let Some(frame) = &mut self.frame else {
            return Ok(());
        };
        if self.view.font() != self.font.as_deref() {
            self.font = self.view.font().map(str::to_owned);
            self.labels = LabelCache::new(TextRenderer::new(self.font.as_deref()));
        }
        self.labels.set_scale(i32::try_from(scale).unwrap_or(1));
        frame.fill(tiny_skia::Color::TRANSPARENT);
        self.view.render(frame, &mut self.labels, width, height);
        let changed = changed_rect(self.shown.as_ref(), frame);
        let animating = self.view.animating();
        if let Some(rect) = changed {
            // The buffer gets what changed, and what it missed of frames
            // shown from the other one.
            let mut lacking = buffers.stale;
            if let Some(write) = lacking.show(free, changed) {
                let base = u64::from(physical.0) * u64::from(physical.1) * 4;
                let base = base * u64::try_from(free).unwrap_or(u64::MAX);
                write_rect(frame, write, &mut self.bytes, |offset, bytes| {
                    buffers.file.write_all_at(bytes, base + offset)
                })?;
            }
            buffers.stale = lacking;
            let side = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
            self.surface.attach(Some(&buffers.handles[free]), 0, 0);
            self.surface.set_buffer_scale(side(scale));
            self.surface
                .damage_buffer(rect.x(), rect.y(), rect.width(), rect.height());
            buffers.busy[free] = true;
            // The frame drawn is now the one shown; the one shown before
            // is drawn over next.
            std::mem::swap(&mut self.frame, &mut self.shown);
        }
        // An animation whose frame changed nothing still waits for the
        // next; otherwise, with nothing changed, nothing is committed.
        let wait = animating && self.frame_callback.is_none();
        if wait {
            self.frame_callback = Some(self.surface.frame(qh, ()));
        }
        if changed.is_some() || wait {
            self.surface.commit();
        }
        self.dirty = false;
        // What is under a pointer that stayed put may have changed with
        // the frame, as a key or a scroll changes what shows.
        self.update_cursor();
        Ok(())
    }

    /// Shows the cursor the view asks for, when it changed since it was
    /// last set and the pointer is over the window.
    fn update_cursor(&mut self) {
        let (Some(device), Some(serial)) = (&self.cursor_shape, self.pointer.entered) else {
            return;
        };
        let name = self.view.cursor();
        if self.pointer.cursor == Some(name) {
            return;
        }
        self.pointer.cursor = Some(name);
        let shape = shape_value(name)
            .and_then(|value| wp_cursor_shape_device_v1::Shape::try_from(value).ok())
            .unwrap_or(wp_cursor_shape_device_v1::Shape::Default);
        device.set_shape(serial, shape);
    }

    /// Does what the view asks, until it asks nothing more.
    fn serve(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        while let Some(request) = self.view.take_request() {
            match request {
                Request::Copy(copied) => self.copy(qh, copied),
                Request::Paste => self.paste(conn),
                Request::ClearClipboard => {
                    if let Some((_, device)) = &self.data {
                        device.set_selection(None, self.serial);
                    }
                    self.copied = None;
                }
                Request::Drag(paths) => self.drag_out(qh, paths),
                Request::Redraw => self.dirty = true,
                Request::Close => self.closed = true,
            }
        }
    }

    /// Puts `copied` on the clipboard.
    fn copy(&mut self, qh: &QueueHandle<Self>, copied: Copied) {
        let Some((manager, device)) = &self.data else {
            return;
        };
        let copied = Arc::new(copied);
        let source = manager.create_data_source(qh, Arc::clone(&copied));
        for mime in copied.mimes() {
            source.offer((*mime).to_owned());
        }
        device.set_selection(Some(&source), self.serial);
        self.copied = Some((source, copied));
    }

    /// Drags `paths` out of the window, from the left button's press: the
    /// compositor carries them on to where the pointer lets go.
    fn drag_out(&mut self, qh: &QueueHandle<Self>, paths: Vec<PathBuf>) {
        let Some((manager, device)) = &self.data else {
            return;
        };
        let dragged = Arc::new(Copied::Files { cut: true, paths });
        let source = manager.create_data_source(qh, Arc::clone(&dragged));
        source.offer(URI_LIST.to_owned());
        source.set_actions(DndAction::Move | DndAction::Copy);
        device.start_drag(Some(&source), &self.surface, None, self.press_serial);
        if let Some((old, _)) = self.dragging.replace((source, dragged)) {
            old.destroy();
        }
    }

    /// Pastes the clipboard into the view: its files, cut or copied, or
    /// else its text, if it holds any this window can read in time.
    fn paste(&mut self, conn: &Connection) {
        if let Some((_, copied)) = &self.copied {
            self.dirty |= match &**copied {
                Copied::Text(text) => self.view.on_paste(text),
                Copied::Files { cut, paths } => self.view.on_paste_files(*cut, paths.clone()),
            };
            return;
        }
        let Some(offer) = self.selection.as_ref() else {
            return;
        };
        let offered = offered(offer);
        let read = |mime: &str, limit: usize| {
            receive(offer, mime, conn, limit)
                .inspect_err(|error| tracing::debug!(%error, "a paste couldn't be read"))
        };
        let lists = [COPIED_FILES, URI_LIST];
        if let Some(mime) = lists
            .into_iter()
            .find(|list| offered.iter().any(|mime| mime == list))
        {
            let list = read(mime, MAX_LIST_BYTES);
            if too_long(&list) {
                self.dirty |= self.view.on_too_many_files();
                return;
            }
            let files = list.ok().and_then(|list| {
                if mime == COPIED_FILES {
                    file_uri::read_copied_files(&list)
                } else {
                    Some((false, file_uri::paths(&list))).filter(|(_, paths)| !paths.is_empty())
                }
            });
            if let Some((cut, paths)) = files {
                self.dirty |= self.view.on_paste_files(cut, paths);
            }
        } else if let Some(mime) = PASTE_MIMES
            .into_iter()
            .find(|mime| offered.iter().any(|offered| offered == mime))
            && let Ok(bytes) = read(mime, MAX_PASTE_BYTES)
        {
            self.dirty |= self.view.on_paste(&String::from_utf8_lossy(&bytes));
        }
    }

    /// Tells the view what the clipboard holds now.
    fn clipboard_changed(&mut self) {
        let own = self.copied.as_ref().map(|(_, copied)| &**copied);
        let files = match own {
            Some(copied) => matches!(copied, Copied::Files { .. }),
            None => self.selection.as_ref().is_some_and(|offer| {
                offered(offer)
                    .iter()
                    .any(|mime| mime == COPIED_FILES || mime == URI_LIST)
            }),
        };
        self.dirty |= self.view.on_clipboard(files, own.is_some());
    }

    /// The drag over the window dropped: reads its files, or takes the
    /// window's own, and hands them to the view. Only a drop whose files
    /// were all read is finished; any other is let go unfinished, so the
    /// dragging app hears it was cancelled and a move keeps its files.
    fn drop_files(&mut self, conn: &Connection) {
        let Some(DragOver {
            offer,
            at: (x, y),
            action,
        }) = self.drag.take()
        else {
            return;
        };
        // Its own files are never read through the compositor: that
        // would wait on this very window.
        let mut too_many = false;
        let paths = if let Some(Copied::Files { paths, .. }) =
            self.dragging.as_ref().map(|(_, dragged)| &**dragged)
        {
            paths.clone()
        } else {
            let list = receive(&offer, URI_LIST, conn, MAX_LIST_BYTES);
            too_many = too_long(&list);
            let list = list.unwrap_or_else(|error| {
                tracing::debug!(%error, "a drop couldn't be read");
                Vec::new()
            });
            file_uri::paths(&list)
        };
        // Only a move the dragging app agreed to moves; anything else,
        // as no action agreed, copies.
        let action = if action == DndAction::Move {
            DropAction::Move
        } else {
            DropAction::Copy
        };
        let taken = !too_many && !paths.is_empty() && self.view.on_drop(x, y, paths, action);
        // A move to a view that takes none is never finished, so the
        // dragging app keeps its files whatever was agreed.
        if taken && (action == DropAction::Copy || V::TAKES_MOVES) {
            offer.finish();
        }
        offer.destroy();
        // Taken or not, the drag is over.
        let left = self.view.on_drag_leave();
        self.dirty |= taken | left;
        if too_many {
            self.dirty |= self.view.on_too_many_files();
        }
    }

    /// The files of the window's own drag, if one runs.
    fn dragged(&self) -> &[PathBuf] {
        match self.dragging.as_ref().map(|(_, dragged)| &**dragged) {
            Some(Copied::Files { paths, .. }) => paths,
            _ => &[],
        }
    }

    /// The scale the window is drawn at: the compositor's, unless that
    /// would make its buffer larger than [`MAX_SIDE`].
    fn buffer_scale(&self) -> u32 {
        let (width, height) = self.size;
        if width.max(height).saturating_mul(self.scale) <= MAX_SIDE {
            self.scale
        } else {
            1
        }
    }

    /// Two buffers of `size` pixels, for buffer scale `scale`.
    fn make_buffers(
        &self,
        qh: &QueueHandle<Self>,
        (width, height): (u32, u32),
        scale: u32,
    ) -> Result<Buffers, WindowError> {
        if width == 0 || height == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "window has no size").into());
        }
        let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "window too large");
        let stride = i32::try_from(width)
            .map_err(|_| too_large())?
            .checked_mul(4)
            .ok_or_else(too_large)?;
        let rows = i32::try_from(height).map_err(|_| too_large())?;
        let frame = stride.checked_mul(rows).ok_or_else(too_large)?;
        let file = shm_file()?;
        file.set_len(u64::try_from(frame).map_err(|_| too_large())? * 2)?;
        let pool = self.shm.create_pool(
            file.as_fd(),
            frame.checked_mul(2).ok_or_else(too_large)?,
            qh,
            (),
        );
        let buffer = |index: usize, offset: i32| {
            pool.create_buffer(
                offset,
                stride / 4,
                rows,
                stride,
                wl_shm::Format::Argb8888,
                qh,
                (self.generation, index),
            )
        };
        let handles = [buffer(0, 0), buffer(1, frame)];
        Ok(Buffers {
            file,
            pool,
            handles,
            busy: [false; 2],
            stale: Stale::new(Rect::new_clamped(0, 0, stride / 4, rows)),
            size: (width, height),
            scale,
        })
    }
}

/// A new, already unlinked file for shared memory, in the runtime
/// directory.
fn shm_file() -> io::Result<File> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let path = dir.join(format!(
        "hotseat-app-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

/// What `offer` holds as `mime`, read through a pipe the other app writes
/// into, as [`read_within`] reads it.
fn receive(
    offer: &wl_data_offer::WlDataOffer,
    mime: &str,
    conn: &Connection,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let (reader, writer) = io::pipe()?;
    offer.receive(mime.to_owned(), writer.as_fd());
    drop(writer);
    conn.flush().map_err(io::Error::other)?;
    read_within(reader, limit, RECEIVE_TIMEOUT)
}

/// Reads `reader` to its end: refused whole past `limit` bytes, or once
/// that takes longer than `timeout`.
pub(crate) fn read_within(
    mut reader: impl Read + AsFd,
    limit: usize,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        let timeout = Timespec {
            tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&reader, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(errno) => return Err(errno.into()),
        }
        if fds[0].revents().is_empty() {
            continue;
        }
        let read = match reader.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            return Ok(bytes);
        }
        if bytes.len() + read > limit {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("more than {limit} bytes"),
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

/// Whether a list of files, as `read`, was refused as too long to take:
/// past [`MAX_LIST_BYTES`] as it was read, or [`file_uri::too_long`].
fn too_long(read: &io::Result<Vec<u8>>) -> bool {
    match read {
        Ok(list) => file_uri::too_long(list),
        Err(error) => error.kind() == io::ErrorKind::FileTooLarge,
    }
}

/// The types `offer` is offered as.
fn offered(offer: &wl_data_offer::WlDataOffer) -> Vec<String> {
    offer
        .data::<Mutex<Vec<String>>>()
        .map(|mimes| mimes.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .unwrap_or_default()
}

/// A configured side, or the current one when the compositor leaves it
/// to the app.
fn configured_side(side: i32, current: u32) -> u32 {
    u32::try_from(side)
        .ok()
        .filter(|&side| side > 0)
        .unwrap_or(current)
        .min(MAX_SIDE)
}

impl<V: AppView + 'static> Dispatch<wl_registry::WlRegistry, GlobalListContents> for State<V> {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl<V: AppView + 'static> Dispatch<wl_surface::WlSurface, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event
            && let Ok(factor) = u32::try_from(factor)
        {
            let scale = factor.clamp(1, MAX_SCALE);
            if scale != state.scale {
                state.scale = scale;
                state.dirty = true;
            }
        }
    }
}

impl<V: AppView + 'static> Dispatch<xdg_wm_base::XdgWmBase, ()> for State<V> {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl<V: AppView + 'static> Dispatch<xdg_surface::XdgSurface, ()> for State<V> {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            let mut resized = false;
            if let Some((width, height)) = state.pending.take() {
                let size = (
                    configured_side(width, state.size.0),
                    configured_side(height, state.size.1),
                );
                if size != state.size {
                    state.size = size;
                    state.view.on_resize(size.0, size.1);
                    resized = true;
                }
            }
            let was_configured = state.configured;
            state.configured = true;
            let refreshed = was_configured && state.view.on_configure();
            if !was_configured || resized || refreshed {
                state.dirty = true;
            }
        }
    }
}

impl<V: AppView + 'static> Dispatch<xdg_toplevel::XdgToplevel, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                state.pending = Some((width, height));
            }
            xdg_toplevel::Event::Close => {
                if state.view.on_close() {
                    state.closed = true;
                } else {
                    state.dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_buffer::WlBuffer, (u32, usize)> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &(generation, index): &(u32, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && generation == state.generation
            && let Some(busy) = state
                .buffers
                .as_mut()
                .and_then(|buffers| buffers.busy.get_mut(index))
        {
            *busy = false;
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_callback::WlCallback, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_callback = None;
            state.dirty = true;
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_pointer::WlPointer, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let (x, y) = state.pointer.at;
        if let wl_pointer::Event::Enter { serial, .. } = event {
            state.pointer.entered = Some(serial);
            state.pointer.cursor = None;
        }
        let redraw = match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let (x, y) = at(surface_x, surface_y);
                state.pointer.at = (x, y);
                state.view.on_pointer(PointerEvent::Motion { x, y })
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer.entered = None;
                state.view.on_pointer(PointerEvent::Leave)
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: button_state,
                ..
            } => {
                let pressed = button_state == WEnum::Value(wl_pointer::ButtonState::Pressed);
                if pressed {
                    state.serial = serial;
                }
                if pressed && button == BUTTON_LEFT {
                    state.press_serial = serial;
                }
                let event = match (button, pressed) {
                    (BUTTON_LEFT, true) => Some(PointerEvent::Press {
                        x,
                        y,
                        modifiers: state.modifiers,
                    }),
                    (BUTTON_LEFT, false) => Some(PointerEvent::Release { x, y }),
                    (BUTTON_RIGHT, true) => Some(PointerEvent::Menu { x, y }),
                    _ => None,
                };
                event.is_some_and(|event| state.view.on_pointer(event))
            }
            wl_pointer::Event::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => {
                #[expect(clippy::cast_precision_loss, reason = "a wheel turn is a few notches")]
                let notches = value120 as f32 / 120.0;
                state
                    .pointer
                    .scroll
                    .add_notched(axis, notches * WHEEL_NOTCH);
                false
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a wheel step is a few pixels"
                )]
                let delta = value as f32 * AXIS_PIXELS_PER_UNIT;
                state.pointer.scroll.add_axis(axis, delta);
                false
            }
            wl_pointer::Event::Frame => std::mem::take(&mut state.pointer.scroll)
                .finish()
                .is_some_and(|(delta, smooth)| state.view.on_scroll(x, y, delta, smooth)),
            _ => false,
        };
        state.dirty |= redraw;
        state.update_cursor();
        state.serve(conn, qh);
    }
}

/// A surface position in whole pixels.
#[expect(
    clippy::cast_possible_truncation,
    reason = "float to int casts saturate, and window coordinates are small"
)]
fn at(x: f64, y: f64) -> (i32, i32) {
    (x as i32, y as i32)
}

impl<V: AppView + 'static> Dispatch<wl_keyboard::WlKeyboard, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                serial,
                key,
                state: key_state,
                ..
            } => {
                state.serial = serial;
                let pressed = key_state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                let took = state.view.on_key(key, pressed, state.modifiers);
                let paste = pressed && key == KEY_V && state.modifiers & CONTROL != 0;
                state.dirty |= took;
                if paste && !took {
                    state.paste(conn);
                }
                state.serve(conn, qh);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_locked,
                ..
            } => {
                state.modifiers = mods_depressed | (mods_locked & CAPS_LOCK);
                state.view.on_modifiers(state.modifiers);
            }
            wl_keyboard::Event::Enter { .. } => state.dirty |= state.view.on_focus(true),
            wl_keyboard::Event::Leave { .. } => state.dirty |= state.view.on_focus(false),
            _ => {}
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_data_device::WlDataDevice, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                x,
                y,
                id: Some(offer),
                ..
            } => {
                if !offered(&offer).iter().any(|mime| mime == URI_LIST) {
                    offer.accept(serial, None);
                    offer.destroy();
                    return;
                }
                offer.accept(serial, Some(URI_LIST.to_owned()));
                if V::TAKES_MOVES {
                    offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Move);
                } else {
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                }
                let (x, y) = at(x, y);
                let drag = DragOver {
                    offer,
                    at: (x, y),
                    action: DndAction::empty(),
                };
                if let Some(old) = state.drag.replace(drag) {
                    old.offer.destroy();
                }
                let paths = state.dragged().to_vec();
                state.dirty |= state.view.on_drag_motion(x, y, &paths);
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                let (x, y) = at(x, y);
                if let Some(drag) = &mut state.drag {
                    drag.at = (x, y);
                    let paths = state.dragged().to_vec();
                    state.dirty |= state.view.on_drag_motion(x, y, &paths);
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(drag) = state.drag.take() {
                    drag.offer.destroy();
                    state.dirty |= state.view.on_drag_leave();
                }
            }
            wl_data_device::Event::Drop => state.drop_files(conn),
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                    old.destroy();
                }
                state.clipboard_changed();
            }
            _ => {}
        }
    }

    event_created_child!(State<V>, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, Mutex::new(Vec::new())),
    ]);
}

impl<V: AppView + 'static> Dispatch<wl_data_offer::WlDataOffer, Mutex<Vec<String>>> for State<V> {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                mimes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(mime_type);
            }
            // The action the compositor agreed for the drag over the
            // window, which the drop is done as.
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => {
                if let Some(drag) = state.drag.as_mut().filter(|drag| drag.offer == *offer) {
                    drag.action = action;
                }
            }
            _ => {}
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_data_source::WlDataSource, Arc<Copied>> for State<V> {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        copied: &Arc<Copied>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let ours = |held: &Option<(wl_data_source::WlDataSource, Arc<Copied>)>| {
            held.as_ref().is_some_and(|(held, _)| held == source)
        };
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                if let Err(error) = File::from(fd).write_all(&copied.bytes(&mime_type)) {
                    tracing::debug!(%error, "a copy couldn't be handed over");
                }
            }
            // Another copy took the clipboard, or the drag ended.
            wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished => {
                if ours(&state.copied) {
                    state.copied = None;
                    state.clipboard_changed();
                }
                if ours(&state.dragging) {
                    state.dragging = None;
                    state.dirty |= state.view.on_drag_leave();
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_compositor::WlCompositor);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_shm::WlShm);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_shm_pool::WlShmPool);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_seat::WlSeat);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);

#[cfg(test)]
mod tests {
    use super::*;

    /// A `width` by `height` frame of one opaque gray.
    fn frame(width: u32, height: u32, gray: u8) -> Pixmap {
        let mut frame = Pixmap::new(width, height).expect("frame");
        frame.fill(tiny_skia::Color::from_rgba8(gray, gray, gray, 255));
        frame
    }

    /// Sets the pixel at `x`, `y` to an opaque color.
    fn paint(frame: &mut Pixmap, x: usize, y: usize, rgb: [u8; 3]) {
        let at = (y * usize::try_from(frame.width()).expect("width") + x) * 4;
        frame.data_mut()[at..at + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }

    /// `frame` as the compositor reads it: little-endian ARGB words.
    fn shm_bytes(frame: &Pixmap) -> Vec<u8> {
        let mut bytes = Vec::new();
        let whole = changed_rect(None, frame).expect("whole");
        let mut shm = vec![0; frame.data().len()];
        write_rect(frame, whole, &mut bytes, |offset, data| {
            let offset = usize::try_from(offset).expect("offset");
            shm[offset..offset + data.len()].copy_from_slice(data);
            Ok(())
        })
        .expect("written");
        shm
    }

    #[test]
    fn a_repaint_that_changes_nothing_damages_nothing() {
        let shown = frame(64, 48, 200);
        assert_eq!(changed_rect(Some(&shown), &shown.clone()), None);
    }

    #[test]
    fn a_small_change_damages_only_the_pixels_it_changed() {
        let shown = frame(64, 48, 200);
        let mut next = shown.clone();
        paint(&mut next, 5, 3, [0, 0, 0]);
        paint(&mut next, 9, 3, [255, 0, 0]);
        assert_eq!(changed_rect(Some(&shown), &next), Rect::new(5, 3, 5, 1));

        paint(&mut next, 2, 10, [0, 0, 255]);
        assert_eq!(changed_rect(Some(&shown), &next), Rect::new(2, 3, 8, 8));
    }

    #[test]
    fn a_first_frame_or_a_new_size_damages_the_whole_buffer() {
        let small = frame(64, 48, 200);
        let large = frame(80, 48, 200);
        assert_eq!(changed_rect(None, &small), Rect::new(0, 0, 64, 48));
        assert_eq!(changed_rect(Some(&small), &large), Rect::new(0, 0, 80, 48));
    }

    #[test]
    fn each_buffer_holds_every_frame_shown_from_it() {
        let (width, height) = (32, 24);
        let mut slots = [vec![0xAB; 32 * 24 * 4], vec![0xCD; 32 * 24 * 4]];
        let mut stale = Stale::new(Rect::new_clamped(0, 0, width, height));
        let mut shown: Option<Pixmap> = None;
        let mut next = frame(32, 24, 120);
        let mut bytes = Vec::new();
        // Alternating buffers, and the same one twice as when the other is
        // still held, each frame changing a different corner.
        for (step, slot) in [0, 1, 1, 0, 1, 0, 0, 1].into_iter().enumerate() {
            let step_u8 = u8::try_from(step).expect("step");
            paint(&mut next, step * 3, step * 2, [step_u8 * 30, 10, 90]);
            paint(&mut next, 31 - step, 23 - step, [10, step_u8 * 20, 40]);
            let changed = changed_rect(shown.as_ref(), &next);
            if let Some(write) = stale.show(slot, changed) {
                let target = &mut slots[slot];
                write_rect(&next, write, &mut bytes, |offset, data| {
                    let offset = usize::try_from(offset).expect("offset");
                    target[offset..offset + data.len()].copy_from_slice(data);
                    Ok(())
                })
                .expect("written");
            }
            assert_eq!(
                slots[slot],
                shm_bytes(&next),
                "buffer {slot} at step {step}"
            );
            shown = Some(next.clone());
        }
    }

    #[test]
    fn what_another_app_hands_over_is_read_whole_or_not_at_all() {
        let (reader, mut writer) = io::pipe().expect("pipe");
        writer.write_all(&[b'a'; 100]).expect("written");
        drop(writer);
        assert_eq!(
            read_within(reader, 100, RECEIVE_TIMEOUT).expect("read"),
            [b'a'; 100]
        );

        let (reader, mut writer) = io::pipe().expect("pipe");
        writer.write_all(&[b'a'; 101]).expect("written");
        drop(writer);
        let error = read_within(reader, 100, RECEIVE_TIMEOUT).expect_err("too long");
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);

        // An app that never finishes writing doesn't hold the window.
        let (reader, mut writer) = io::pipe().expect("pipe");
        writer.write_all(b"half").expect("written");
        let started = Instant::now();
        let error = read_within(reader, 100, Duration::from_millis(50)).expect_err("too slow");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(writer);
    }

    #[test]
    fn a_scroll_frame_combines_axes_and_keeps_notches_per_axis() {
        let mut frame = ScrollFrame::default();
        frame.add_notched(wl_pointer::Axis::VerticalScroll, 48.0);
        frame.add_axis(wl_pointer::Axis::VerticalScroll, 10.0);
        frame.add_axis(wl_pointer::Axis::HorizontalScroll, -12.0);
        assert_eq!(frame.finish(), Some(((-12.0, 48.0), true)));

        let mut diagonal = ScrollFrame::default();
        diagonal.add_axis(wl_pointer::Axis::HorizontalScroll, 15.0);
        diagonal.add_axis(wl_pointer::Axis::VerticalScroll, -20.0);
        assert_eq!(diagonal.finish(), Some(((15.0, -20.0), false)));

        assert_eq!(ScrollFrame::default().finish(), None);
    }
}
