//! A Wayland window for the built-in apps: one decorated toplevel that an
//! [`AppView`] draws with `tiny-skia`, double-buffered in shared memory.

use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use thiserror::Error;
use tiny_skia::Pixmap;
use wayland_client::globals::{BindError, GlobalError, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{
    ConnectError, Connection, Dispatch, DispatchError, QueueHandle, WEnum, delegate_noop,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use super::draw::LabelCache;
use crate::shell::TextRenderer;

/// The left mouse button's Linux input code.
const BUTTON_LEFT: u32 = 0x110;
/// The largest window drawn, either way round, so a configure can't ask
/// for a huge buffer.
const MAX_SIDE: u32 = 8192;
/// The smallest window a person can shrink it to.
const MIN_SIZE: (i32, i32) = (480, 360);

/// What the pointer did, in window coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEvent {
    /// It moved, or entered the window, here.
    Motion { x: i32, y: i32 },
    /// The left button went down here.
    Press { x: i32, y: i32 },
    /// The left button came up here.
    Release { x: i32, y: i32 },
    /// It left the window.
    Leave,
}

/// A built-in app's contents. Each handler returns whether the window
/// must be drawn again.
pub trait AppView {
    /// The window's title.
    fn title(&self) -> &str;
    /// The app's id, matching its desktop entry.
    fn app_id(&self) -> &str;
    /// A font file path or name for labels, or `None` for the default font.
    fn font(&self) -> Option<&str> {
        None
    }
    /// Draws the whole window, `width` by `height`, into `pixmap`.
    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32);
    /// The pointer moved, pressed or left.
    fn on_pointer(&mut self, event: PointerEvent) -> bool;
    /// The wheel turned by `delta` pixels (down is positive) at `x`, `y`.
    fn on_scroll(&mut self, x: i32, y: i32, delta: f32) -> bool;
    /// A key, by its Linux input code, went down or up with `modifiers`
    /// held (`wl_keyboard`'s depressed modifier mask).
    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool;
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
    /// Whether something is moving, so the window draws again on the
    /// compositor's next frame; when nothing is, it draws only on events.
    fn animating(&self) -> bool {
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
    let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=7, ())?;
    seat.get_pointer(&qh, ());
    seat.get_keyboard(&qh, ());

    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title(view.title().to_owned());
    toplevel.set_app_id(view.app_id().to_owned());
    toplevel.set_min_size(MIN_SIZE.0, MIN_SIZE.1);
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
        pending: None,
        configured: false,
        dirty: true,
        frame_callback: None,
        closed: false,
        pointer: (0, 0),
        modifiers: 0,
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
    /// The size the last toplevel configure asked for.
    pending: Option<(i32, i32)>,
    configured: bool,
    dirty: bool,
    /// The frame callback asked for and not yet done, so drawing again
    /// before it is doesn't ask for another.
    frame_callback: Option<wl_callback::WlCallback>,
    closed: bool,
    pointer: (i32, i32),
    modifiers: u32,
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
        if self
            .buffers
            .as_ref()
            .is_none_or(|buffers| buffers.size != self.size)
        {
            self.buffers = None;
            self.generation = self.generation.wrapping_add(1);
            self.buffers = Some(self.make_buffers(qh)?);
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
            .is_none_or(|frame| (frame.width(), frame.height()) != (width, height))
        {
            self.frame = Pixmap::new(width, height);
        }
        let Some(frame) = &mut self.frame else {
            return Ok(());
        };
        if self.view.font() != self.font.as_deref() {
            self.font = self.view.font().map(str::to_owned);
            self.labels = LabelCache::new(TextRenderer::new(self.font.as_deref()));
        }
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
        self.surface.damage_buffer(0, 0, side(width), side(height));
        if self.view.animating() && self.frame_callback.is_none() {
            self.frame_callback = Some(self.surface.frame(qh, ()));
        }
        self.surface.commit();
        buffers.busy[free] = true;
        self.dirty = false;
        Ok(())
    }

    fn make_buffers(&self, qh: &QueueHandle<Self>) -> Result<Buffers, WindowError> {
        let (width, height) = self.size;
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
            size: self.size,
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
        _: &QueueHandle<Self>,
    ) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "float to int casts saturate, and window coordinates are small"
        )]
        let at = |x: f64, y: f64| (x as i32, y as i32);
        let (x, y) = state.pointer;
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
                state.pointer = (x, y);
                state.view.on_pointer(PointerEvent::Motion { x, y })
            }
            wl_pointer::Event::Leave { .. } => state.view.on_pointer(PointerEvent::Leave),
            wl_pointer::Event::Button {
                button: BUTTON_LEFT,
                state: button,
                ..
            } => {
                let event = if button == WEnum::Value(wl_pointer::ButtonState::Pressed) {
                    PointerEvent::Press { x, y }
                } else {
                    PointerEvent::Release { x, y }
                };
                state.view.on_pointer(event)
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a wheel step is a few pixels"
                )]
                let delta = value as f32;
                state.view.on_scroll(x, y, delta)
            }
            _ => false,
        };
        state.dirty |= redraw;
    }
}

impl<V: AppView + 'static> Dispatch<wl_keyboard::WlKeyboard, ()> for State<V> {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                key,
                state: key_state,
                ..
            } => {
                let pressed = key_state == WEnum::Value(wl_keyboard::KeyState::Pressed);
                state.dirty |= state.view.on_key(key, pressed, state.modifiers);
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                state.modifiers = mods_depressed;
            }
            wl_keyboard::Event::Enter { .. } => state.dirty |= state.view.on_focus(true),
            wl_keyboard::Event::Leave { .. } => state.dirty |= state.view.on_focus(false),
            _ => {}
        }
    }
}

delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_compositor::WlCompositor);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_surface::WlSurface);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_shm::WlShm);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_shm_pool::WlShmPool);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore wl_seat::WlSeat);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(@<V: AppView + 'static> State<V>: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
