//! A Wayland window for the built-in apps: one decorated toplevel that an
//! [`AppView`] draws with `tiny-skia`, double-buffered in shared memory,
//! which can put text on the clipboard, paste text from it, and take files
//! dropped on it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hotseat_proto::{MAX_DROP_PATHS, MAX_FILE_PATH_LEN};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use thiserror::Error;
use tiny_skia::Pixmap;
use wayland_client::globals::{BindError, GlobalError, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    ConnectError, Connection, Dispatch, DispatchError, Proxy, QueueHandle, WEnum, delegate_noop,
    event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::draw::LabelCache;
use crate::file_uri;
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
/// The types text is put on the clipboard as.
const TEXT_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
/// The types text is pasted from, the best first.
const PASTE_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// The type of a list of dropped files.
const URI_LIST: &str = "text/uri-list";
/// The longest list of dropped files read: as many as a drop carries, each
/// of the longest path, every byte percent-encoded. A longer one is refused
/// whole, never cut short.
const MAX_DROP_BYTES: usize = 1024 * 1024;
// Linux's longest path is `MAX_FILE_PATH_LEN` bytes, the whole of it.
const _: () = assert!(
    MAX_DROP_BYTES >= MAX_DROP_PATHS * ("file://".len() + 3 * MAX_FILE_PATH_LEN + "\r\n".len())
);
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

/// A built-in app's contents. Each handler returns whether the window
/// must be drawn again.
pub trait AppView {
    /// The smallest a person can make the window.
    const MIN_SIZE: (i32, i32) = (480, 360);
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
    /// The wheel turned by `delta` pixels (down is positive) at `x`, `y`.
    fn on_scroll(&mut self, x: i32, y: i32, delta: f32) -> bool;
    /// A key, by its Linux input code, went down or up with `modifiers`
    /// held (`wl_keyboard`'s depressed modifier mask, and Caps Lock while
    /// it is locked). Returns whether the view took it; Ctrl+V left over
    /// pastes the clipboard's text through [`AppView::on_paste`].
    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool;
    /// Text pasted with Ctrl+V. Returns whether the window must be drawn
    /// again.
    fn on_paste(&mut self, _text: &str) -> bool {
        false
    }
    /// The window is now `width` by `height`.
    fn on_resize(&mut self, width: u32, height: u32);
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
    /// Text to put on the clipboard, asked for after every key and pointer
    /// event.
    fn take_clipboard(&mut self) -> Option<String> {
        None
    }
    /// Files were dropped at `x`, `y`.
    fn on_drop(&mut self, _x: i32, _y: i32, _paths: Vec<PathBuf>) -> bool {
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
    let mut state = State {
        view,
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
        data,
        selection: None,
        copied: None,
        drag: None,
        frame: None,
        bytes: Vec::new(),
    };
    state.view.on_resize(size.0, size.1);
    while !state.closed {
        queue.blocking_dispatch(&mut state)?;
        if state.configured && state.dirty {
            state.draw(&qh)?;
        }
    }
    Ok(())
}

/// Two buffers in one shared-memory pool, drawn into in turn.
struct Buffers {
    file: File,
    pool: wl_shm_pool::WlShmPool,
    handles: [wl_buffer::WlBuffer; 2],
    /// Whether the compositor still holds each.
    busy: [bool; 2],
    size: (u32, u32),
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
    /// Whether this frame scrolled by wheel notches, which set how far it
    /// scrolls in place of its axis event.
    notched: bool,
}

struct State<V> {
    view: V,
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
    /// The clipboard and drops, when the compositor offers them.
    data: Option<(
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_device::WlDataDevice,
    )>,
    /// What another app put on the clipboard last.
    selection: Option<wl_data_offer::WlDataOffer>,
    /// What this window put on the clipboard last, while it is still
    /// there: pasted as it is, since reading it through the compositor
    /// would wait on this very window.
    copied: Option<(wl_data_source::WlDataSource, Arc<str>)>,
    /// A drag of files over the window, and where it is.
    drag: Option<(wl_data_offer::WlDataOffer, i32, i32)>,
    /// The frame the view draws into, kept between frames.
    frame: Option<Pixmap>,
    /// The frame in the compositor's byte order.
    bytes: Vec<u8>,
}

impl<V: AppView + 'static> State<V> {
    /// Draws the view into a free buffer and shows it; with none free,
    /// waits for one to come back.
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<(), WindowError> {
        let (width, height) = self.size;
        let scale = self.buffer_scale();
        let physical = (width * scale, height * scale);
        if self
            .buffers
            .as_ref()
            .is_none_or(|buffers| buffers.size != physical)
        {
            self.buffers = None;
            self.generation = self.generation.wrapping_add(1);
            self.buffers = Some(self.make_buffers(qh, physical)?);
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
        // Premultiplied RGBA to the little-endian ARGB words `wl_shm` takes.
        self.bytes.clear();
        self.bytes.extend(
            frame
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, a]| [b, g, r, a]),
        );
        let offset = u64::try_from(free * self.bytes.len()).unwrap_or(u64::MAX);
        buffers.file.write_all_at(&self.bytes, offset)?;
        let side = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);
        self.surface.attach(Some(&buffers.handles[free]), 0, 0);
        self.surface.set_buffer_scale(side(scale));
        self.surface
            .damage_buffer(0, 0, side(physical.0), side(physical.1));
        if self.view.animating() && self.frame_callback.is_none() {
            self.frame_callback = Some(self.surface.frame(qh, ()));
        }
        self.surface.commit();
        buffers.busy[free] = true;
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

    /// Puts what the view copied, if anything, on the clipboard.
    fn copy(&mut self, qh: &QueueHandle<Self>) {
        let (Some(text), Some((manager, device))) = (self.view.take_clipboard(), &self.data) else {
            return;
        };
        let text = Arc::<str>::from(text);
        let source = manager.create_data_source(qh, Arc::clone(&text));
        for mime in TEXT_MIMES {
            source.offer(mime.to_owned());
        }
        device.set_selection(Some(&source), self.serial);
        self.copied = Some((source, text));
    }

    /// The clipboard's text, if it holds any this window can read in time.
    fn clipboard_text(&self, conn: &Connection) -> Option<String> {
        if let Some((_, text)) = &self.copied {
            return Some(text.to_string());
        }
        let offer = self.selection.as_ref()?;
        let mime = {
            let offered = offer.data::<Mutex<Vec<String>>>()?;
            let offered = offered.lock().unwrap_or_else(PoisonError::into_inner);
            PASTE_MIMES
                .into_iter()
                .find(|mime| offered.iter().any(|offered| offered == mime))?
        };
        match receive(offer, mime, conn, MAX_PASTE_BYTES) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) => {
                tracing::debug!(%error, "a paste couldn't be read");
                None
            }
        }
    }

    /// The drag over the window dropped: reads its files and hands them to
    /// the view.
    fn drop_files(&mut self, conn: &Connection) {
        let Some((offer, x, y)) = self.drag.take() else {
            return;
        };
        let list = receive(&offer, URI_LIST, conn, MAX_DROP_BYTES).unwrap_or_else(|error| {
            tracing::debug!(%error, "a drop couldn't be read");
            Vec::new()
        });
        offer.finish();
        offer.destroy();
        let paths = file_uri::paths(&list);
        if !paths.is_empty() {
            self.dirty |= self.view.on_drop(x, y, paths);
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

    /// Two buffers of `size` pixels.
    fn make_buffers(
        &self,
        qh: &QueueHandle<Self>,
        (width, height): (u32, u32),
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
            size: (width, height),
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
fn read_within(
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
            xdg_toplevel::Event::Close => state.closed = true,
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
        _: &Connection,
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
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value120,
            } => {
                state.pointer.notched = true;
                #[expect(clippy::cast_precision_loss, reason = "a wheel turn is a few notches")]
                let notches = value120 as f32 / 120.0;
                state.view.on_scroll(x, y, notches * WHEEL_NOTCH)
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if !state.pointer.notched => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a wheel step is a few pixels"
                )]
                let delta = value as f32;
                state.view.on_scroll(x, y, delta)
            }
            wl_pointer::Event::Frame => {
                state.pointer.notched = false;
                false
            }
            _ => false,
        };
        state.dirty |= redraw;
        state.update_cursor();
        state.copy(qh);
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
                if paste
                    && !took
                    && let Some(text) = state.clipboard_text(conn)
                {
                    state.dirty |= state.view.on_paste(&text);
                }
                state.copy(qh);
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_locked,
                ..
            } => {
                state.modifiers = mods_depressed | (mods_locked & CAPS_LOCK);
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
                let files = offer.data::<Mutex<Vec<String>>>().is_some_and(|mimes| {
                    mimes
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter()
                        .any(|mime| mime == URI_LIST)
                });
                if !files {
                    offer.accept(serial, None);
                    offer.destroy();
                    return;
                }
                offer.accept(serial, Some(URI_LIST.to_owned()));
                offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Move);
                let (x, y) = at(x, y);
                if let Some((old, _, _)) = state.drag.replace((offer, x, y)) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                if let Some(drag) = &mut state.drag {
                    (drag.1, drag.2) = at(x, y);
                }
            }
            wl_data_device::Event::Leave => {
                if let Some((offer, _, _)) = state.drag.take() {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Drop => state.drop_files(conn),
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                    old.destroy();
                }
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
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        mimes: &Mutex<Vec<String>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            mimes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(mime_type);
        }
    }
}

impl<V: AppView + 'static> Dispatch<wl_data_source::WlDataSource, Arc<str>> for State<V> {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                if let Err(error) = write_text(fd, text) {
                    tracing::debug!(%error, "a copy couldn't be handed over");
                }
            }
            wl_data_source::Event::Cancelled => {
                // Another copy took the clipboard.
                if state
                    .copied
                    .as_ref()
                    .is_some_and(|(copied, _)| copied == source)
                {
                    state.copied = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

/// Writes a copy's `text` to the compositor's `fd`, then closes it.
fn write_text(fd: OwnedFd, text: &str) -> io::Result<()> {
    File::from(fd).write_all(text.as_bytes())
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
}
