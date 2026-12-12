//! A Wayland app, with what it saw of the compositor.

use std::fs::File;
use std::io::{Cursor, Read, Seek, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use image_webp::WebPDecoder;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_protocols::xdg::toplevel_icon::v1::client::{
    xdg_toplevel_icon_manager_v1, xdg_toplevel_icon_v1,
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PointerEvent {
    Enter(f64, f64),
    Leave,
    Motion(f64, f64),
    Button(u32, bool),
    Axis(f64),
    /// Where the scroll comes from: a wheel, or a continuous source.
    Source(wl_pointer::AxisSource),
    Value120(i32),
    AxisStop,
}

/// What an app saw of a drag over it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DragEvent {
    Enter(f64, f64),
    /// The actions the source offers.
    SourceActions(u32),
    /// The action the compositor chose.
    Action(u32),
    Drop,
    Leave,
}

/// What a dragging app's source heard of where its drag went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceEvent {
    /// The action chosen for it.
    Action(u32),
    /// It was let go where it is taken.
    DropPerformed,
}

#[derive(Default)]
pub(crate) struct App {
    /// The serial of the last pointer enter, for `set_cursor`.
    pub(crate) enter_serial: u32,
    /// The surface the pointer last entered.
    pub(crate) entered: Option<wl_surface::WlSurface>,
    /// The serial of the last button, for copying.
    pub(crate) button_serial: u32,
    /// The serial of the last keyboard focus or key, for copying.
    pub(crate) keyboard_serial: u32,
    pub(crate) configured: Option<(i32, i32)>,
    pub(crate) states: Vec<u32>,
    /// What the compositor said its window management does.
    pub(crate) capabilities: Vec<u32>,
    pub(crate) closed: bool,
    pub(crate) decoration: Option<zxdg_toplevel_decoration_v1::Mode>,
    pub(crate) pointer: Vec<PointerEvent>,
    /// How many of `pointer` had come at each `wl_pointer.frame`.
    pub(crate) pointer_frame_ends: Vec<usize>,
    pub(crate) keymap: Option<String>,
    pub(crate) keyboard_focus: bool,
    pub(crate) keys: Vec<(u32, bool)>,
    pub(crate) modifiers: u32,
    pub(crate) output: Option<(i32, i32)>,
    /// The output's scale, and the buffer scale a surface was told to use.
    pub(crate) output_scale: Option<i32>,
    pub(crate) preferred_scale: Option<i32>,
    pub(crate) selection: Option<wl_data_offer::WlDataOffer>,
    pub(crate) offered: Vec<String>,
    /// The drag over the app: what it saw, its offer and its enter serial.
    pub(crate) drag: Vec<DragEvent>,
    pub(crate) drag_offer: Option<wl_data_offer::WlDataOffer>,
    pub(crate) drag_serial: u32,
    pub(crate) released: usize,
    pub(crate) frames: usize,
    /// Data sources the compositor cancelled.
    pub(crate) cancelled: usize,
    /// Hold copies open instead of writing them, in `held_copies`.
    pub(crate) hold_copies: bool,
    pub(crate) held_copies: Vec<OwnedFd>,
    /// What its sources hand over: "from the app" unless set.
    pub(crate) copy_body: Option<Vec<u8>>,
    /// Drags of its sources that landed.
    pub(crate) finished: usize,
    /// What its sources heard of their drags, in order.
    pub(crate) source_events: Vec<SourceEvent>,
    /// The types the apps its drags are over took, in order, as its
    /// sources heard: `None` when nothing takes it.
    pub(crate) source_targets: Vec<Option<String>>,
    /// The icon sizes the compositor is asking for, and those it asked
    /// for once it said that was all.
    pub(crate) icon_sizes: Vec<i32>,
    pub(crate) asked_icon_sizes: Option<Vec<i32>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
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

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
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

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                app.configured = Some((width, height));
                app.states = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| u32::from_ne_bytes(*bytes))
                    .collect();
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                app.capabilities = capabilities
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| u32::from_ne_bytes(*bytes))
                    .collect();
            }
            xdg_toplevel::Event::Close => app.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure {
            mode: WEnum::Value(mode),
        } = event
        {
            app.decoration = Some(mode);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                app.enter_serial = serial;
                app.entered = Some(surface);
                PointerEvent::Enter(surface_x, surface_y)
            }
            wl_pointer::Event::Leave { .. } => PointerEvent::Leave,
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => PointerEvent::Motion(surface_x, surface_y),
            wl_pointer::Event::Button {
                serial,
                button,
                state,
                ..
            } => {
                app.button_serial = serial;
                PointerEvent::Button(
                    button,
                    state == WEnum::Value(wl_pointer::ButtonState::Pressed),
                )
            }
            wl_pointer::Event::Axis { value, .. } => PointerEvent::Axis(value),
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(source),
            } => PointerEvent::Source(source),
            wl_pointer::Event::AxisValue120 { value120, .. } => PointerEvent::Value120(value120),
            wl_pointer::Event::AxisStop { .. } => PointerEvent::AxisStop,
            wl_pointer::Event::Frame => {
                app.pointer_frame_ends.push(app.pointer.len());
                return;
            }
            _ => return,
        };
        app.pointer.push(event);
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                assert_eq!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1));
                let mut file = File::from(fd);
                file.rewind().expect("rewind");
                let mut keymap = String::new();
                file.read_to_string(&mut keymap).expect("keymap");
                assert_eq!(keymap.len(), usize::try_from(size).expect("size"));
                app.keymap = Some(keymap);
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                app.keyboard_focus = true;
                app.keyboard_serial = serial;
            }
            wl_keyboard::Event::Leave { .. } => app.keyboard_focus = false,
            wl_keyboard::Event::Key {
                serial, key, state, ..
            } => {
                app.keyboard_serial = serial;
                app.keys
                    .push((key, state == WEnum::Value(wl_keyboard::KeyState::Pressed)));
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => app.modifiers = mods_depressed,
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Mode { width, height, .. } => app.output = Some((width, height)),
            wl_output::Event::Scale { factor } => app.output_scale = Some(factor),
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            app.preferred_scale = Some(factor);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            app.released += 1;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        app.frames += 1;
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { .. } => app.offered.clear(),
            wl_data_device::Event::Selection { id } => app.selection = id,
            wl_data_device::Event::Enter {
                serial, x, y, id, ..
            } => {
                app.drag_serial = serial;
                app.drag_offer = id;
                app.drag.push(DragEvent::Enter(x, y));
            }
            wl_data_device::Event::Drop => app.drag.push(DragEvent::Drop),
            wl_data_device::Event::Leave => app.drag.push(DragEvent::Leave),
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => app.offered.push(mime_type),
            wl_data_offer::Event::SourceActions {
                source_actions: WEnum::Value(actions),
            } => app.drag.push(DragEvent::SourceActions(actions.bits())),
            wl_data_offer::Event::Action {
                dnd_action: WEnum::Value(action),
            } => app.drag.push(DragEvent::Action(action.bits())),
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } if app.hold_copies => app.held_copies.push(fd),
            wl_data_source::Event::Send { fd, .. } => {
                let body = app.copy_body.as_deref().unwrap_or(b"from the app");
                File::from(fd).write_all(body).expect("copy");
            }
            wl_data_source::Event::Cancelled => app.cancelled += 1,
            wl_data_source::Event::DndFinished => app.finished += 1,
            wl_data_source::Event::Target { mime_type } => app.source_targets.push(mime_type),
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } => app.source_events.push(SourceEvent::Action(action.bits())),
            wl_data_source::Event::DndDropPerformed => {
                app.source_events.push(SourceEvent::DropPerformed);
            }
            _ => {}
        }
    }
}

delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_region::WlRegion);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(App: ignore wl_subsurface::WlSubsurface);
delegate_noop!(App: ignore xdg_positioner::XdgPositioner);
delegate_noop!(App: ignore xdg_popup::XdgPopup);
delegate_noop!(App: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(App: ignore xdg_toplevel_icon_v1::XdgToplevelIconV1);

impl Dispatch<xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1,
        event: xdg_toplevel_icon_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel_icon_manager_v1::Event::IconSize { size } => app.icon_sizes.push(size),
            xdg_toplevel_icon_manager_v1::Event::Done => {
                app.asked_icon_sizes = Some(std::mem::take(&mut app.icon_sizes));
            }
            _ => {}
        }
    }
}

/// A connected app with every global bound.
pub(crate) struct Client {
    pub(crate) conn: Connection,
    pub(crate) queue: EventQueue<App>,
    pub(crate) app: App,
    pub(crate) compositor: wl_compositor::WlCompositor,
    pub(crate) shm: wl_shm::WlShm,
    pub(crate) wm_base: xdg_wm_base::XdgWmBase,
    pub(crate) decorations: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    pub(crate) globals: GlobalList,
    pub(crate) seat: wl_seat::WlSeat,
}

impl Client {
    pub(crate) fn connect(socket: &Path) -> Self {
        Self::from_stream(UnixStream::connect(socket).expect("connect"))
    }

    /// An app on a connection the compositor already has, as Xwayland's.
    pub(crate) fn from_stream(stream: UnixStream) -> Self {
        let conn = Connection::from_socket(stream).expect("connection");
        let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
        let qh = queue.handle();
        let compositor = globals.bind(&qh, 4..=6, ()).expect("wl_compositor");
        let shm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let wm_base = globals.bind(&qh, 1..=6, ()).expect("xdg_wm_base");
        let decorations = globals.bind(&qh, 1..=1, ()).expect("decorations");
        let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=8, ()).expect("wl_seat");
        let _output: wl_output::WlOutput = globals.bind(&qh, 2..=4, ()).expect("wl_output");
        seat.get_pointer(&qh, ());
        seat.get_keyboard(&qh, ());
        let mut app = App::default();
        queue.roundtrip(&mut app).expect("roundtrip");
        Self {
            conn,
            queue,
            app,
            compositor,
            shm,
            wm_base,
            decorations,
            globals,
            seat,
        }
    }

    pub(crate) fn roundtrip(&mut self) {
        self.queue.roundtrip(&mut self.app).expect("roundtrip");
    }

    /// A shared-memory buffer filled with one BGRA color.
    pub(crate) fn buffer(&mut self, width: i32, height: i32, bgra: [u8; 4]) -> wl_buffer::WlBuffer {
        let len = usize::try_from(width * height).expect("size");
        self.buffer_of(width, height, &bgra.repeat(len))
    }

    /// A shared-memory buffer of `width` by `height` BGRA pixels.
    pub(crate) fn buffer_of(
        &mut self,
        width: i32,
        height: i32,
        bgra: &[u8],
    ) -> wl_buffer::WlBuffer {
        let len = usize::try_from(width * height * 4).expect("size");
        assert_eq!(bgra.len(), len);
        let file = shm_file(bgra);
        let qh = self.queue.handle();
        let pool = self
            .shm
            .create_pool(file.as_fd(), i32::try_from(len).expect("size"), &qh, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        pool.destroy();
        buffer
    }
}

pub(crate) fn shm_file(bytes: &[u8]) -> File {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "hotseat-wl-shm-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("shm file");
    std::fs::remove_file(&path).expect("unlink");
    file.write_all(bytes).expect("fill");
    file
}

pub(crate) fn decode_webp(webp: &[u8]) -> (u32, u32, Vec<u8>) {
    let mut decoder = WebPDecoder::new(Cursor::new(webp)).expect("WebP");
    let (width, height) = decoder.dimensions();
    let mut rgba = vec![0; decoder.output_buffer_size().expect("size")];
    decoder.read_image(&mut rgba).expect("decodes");
    if !decoder.has_alpha() {
        rgba = rgba
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[r, g, b]| [r, g, b, 255])
            .collect();
    }
    (width, height, rgba)
}

pub(crate) fn pixel(rgba: &[u8], width: u32, x: i32, y: i32) -> [u8; 4] {
    let index = (usize::try_from(y).expect("y") * usize::try_from(width).expect("w")
        + usize::try_from(x).expect("x"))
        * 4;
    rgba[index..index + 4].try_into().expect("pixel")
}

/// Opens a decorated toplevel and draws it red.
pub(crate) fn open_red_window(client: &mut Client) -> wl_surface::WlSurface {
    open_red_toplevel(client).0
}

/// Opens a decorated toplevel and draws it red, returning its objects.
pub(crate) fn open_red_toplevel(
    client: &mut Client,
) -> (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_toplevel::XdgToplevel,
) {
    open_red_toplevel_framed_by(client, None)
}

/// Opens a toplevel whose frame is drawn as `mode` asks, or as the
/// compositor chooses, and draws it red, returning its objects.
pub(crate) fn open_red_toplevel_framed_by(
    client: &mut Client,
    mode: Option<zxdg_toplevel_decoration_v1::Mode>,
) -> (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_toplevel::XdgToplevel,
) {
    let qh = client.queue.handle();
    let surface = client.compositor.create_surface(&qh, ());
    let xdg = client.wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("Inbox".to_owned());
    toplevel.set_app_id("test.mail".to_owned());
    let decoration = client
        .decorations
        .get_toplevel_decoration(&toplevel, &qh, ());
    if let Some(mode) = mode {
        decoration.set_mode(mode);
    }
    surface.commit();
    client.roundtrip();
    let (width, height) = client.app.configured.expect("initial configure");
    assert!(width > 0 && height > 0);
    let buffer = client.buffer(width, height, [0, 0, 255, 255]);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, width, height);
    surface.frame(&qh, ());
    surface.commit();
    client.roundtrip();
    (surface, xdg, toplevel)
}
