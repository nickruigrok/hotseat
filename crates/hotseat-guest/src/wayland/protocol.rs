//! The core protocol: globals, surfaces and subsurfaces, shared-memory
//! buffers, the output, and the pointer and keyboard seat.

use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex, PoisonError};

use hotseat_proto::Viewport;
use tiny_skia::Pixmap;
use wayland_server::backend::protocol::ProtocolError;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::wl_buffer::{self, WlBuffer};
use wayland_server::protocol::wl_callback::WlCallback;
use wayland_server::protocol::wl_compositor::{self, WlCompositor};
use wayland_server::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_server::protocol::wl_output::{self, WlOutput};
use wayland_server::protocol::wl_pointer::{self, WlPointer};
use wayland_server::protocol::wl_region::{self, WlRegion};
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::protocol::wl_shm::{self, WlShm};
use wayland_server::protocol::wl_shm_pool::{self, WlShmPool};
use wayland_server::protocol::wl_subcompositor::{self, WlSubcompositor};
use wayland_server::protocol::wl_subsurface::{self, WlSubsurface};
use wayland_server::protocol::wl_surface::{self, WlSurface};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use super::mapping::Mapping;
use super::shm::{BufferSpec, PixelFormat, Pool};
use super::{
    AppCursor, BufferChange, Change, MAX_FRAME_CALLBACKS, MAX_PENDING_DAMAGE, MAX_PENDING_FRAMES,
    MAX_SURFACE_BYTES, MAX_SURFACES, MAX_SURFACES_PER_CLIENT, Pending, Role, State, Subsurface,
    Surface, Xdg, keys,
};
use crate::damage::Rect;

/// Every client's data: nothing beyond what the protocol objects hold.
#[derive(Debug)]
pub(super) struct ClientState;

impl ClientData for ClientState {
    fn disconnected(&self, _client: ClientId, _reason: DisconnectReason) {}
}

/// `wl_display.error`'s `no_memory` code.
const NO_MEMORY: u32 = 2;

/// The most rectangles one `wl_region` adds and subtracts: past them, its
/// app is disconnected, so none can fill the compositor's memory.
const MAX_REGION_RECTS: usize = 256;

/// A `wl_region`: rectangles added to it and subtracted from it, in order,
/// in surface coordinates. Empty until one is added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Region {
    /// Each rectangle, and whether it was added rather than subtracted.
    rects: Vec<(bool, Rect)>,
}

impl Region {
    /// Whether the point `x`, `y` is in it: the last rectangle holding it
    /// says, added or subtracted.
    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        self.rects
            .iter()
            .rev()
            .find(|(_, rect)| rect.contains(x, y))
            .is_some_and(|&(added, _)| added)
    }
}

/// Disconnects the app that owns `resource` for `wl_display`'s
/// `no_memory`, as libwayland's `wl_client_post_no_memory` does: it asked
/// for more than the Seat holds for its apps.
pub(super) fn post_no_memory(dh: &DisplayHandle, resource: &impl Resource, what: &str) {
    let Some(client) = resource.client() else {
        return;
    };
    tracing::warn!(
        what,
        "an app went over the Seat's limits and was disconnected"
    );
    client.kill(
        dh,
        ProtocolError {
            code: NO_MEMORY,
            object_id: 1,
            object_interface: "wl_display".to_owned(),
            message: what.to_owned(),
        },
    );
}

/// Advertises every global the compositor implements.
pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, WlCompositor, ()>(6, ());
    dh.create_global::<State, WlSubcompositor, ()>(1, ());
    dh.create_global::<State, WlShm, ()>(1, ());
    dh.create_global::<State, WlOutput, ()>(4, ());
    // 8 for `wl_pointer.axis_value120`: wheel notches apart from pixels.
    dh.create_global::<State, WlSeat, ()>(8, ());
    super::cursor_shape::create_globals(dh);
    super::data::create_globals(dh);
    super::toplevel_icon::create_globals(dh);
    super::xdg::create_globals(dh);
}

/// The keymap as a file apps map read-only: sealed on Linux, so no app
/// can change what the others read.
pub(super) fn keymap_file() -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
        let fd = memfd_create(
            "hotseat-keymap",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut file = File::from(fd);
        file.write_all(keys::KEYMAP.as_bytes())?;
        // Apps that read rather than map the file start at its beginning.
        file.rewind()?;
        fcntl_add_seals(
            &file,
            SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
        )?;
        Ok(file)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "hotseat-keymap-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        std::fs::remove_file(&path)?;
        file.write_all(keys::KEYMAP.as_bytes())?;
        file.rewind()?;
        Ok(file)
    }
}

fn keymap_size() -> u32 {
    u32::try_from(keys::KEYMAP.len()).unwrap_or(u32::MAX)
}

// ---- wl_compositor, wl_surface, wl_region, wl_callback ----------------------

impl GlobalDispatch<WlCompositor, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlCompositor>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlCompositor, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WlCompositor,
        request: wl_compositor::Request,
        _data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let surface = data_init.init(id, ());
                let own = state
                    .surfaces
                    .keys()
                    .filter(|other| other.same_client_as(&surface.id()))
                    .count();
                if own >= MAX_SURFACES_PER_CLIENT || state.surfaces.len() >= MAX_SURFACES {
                    post_no_memory(dh, &surface, "too many surfaces");
                    return;
                }
                let xwayland = state.is_xwayland(&surface);
                send_preferred_scale(&surface, state.scale());
                state.surfaces.insert(
                    surface.id(),
                    Surface {
                        resource: surface,
                        pending: Pending::default(),
                        pixels: None,
                        opaque: false,
                        mapping: Mapping::default(),
                        input_region: None,
                        role: Role::None,
                        children: Vec::new(),
                    },
                );
                // Xwayland may name a window's surface before the
                // compositor reads its creation.
                if xwayland {
                    state.x11_pair_pending();
                }
            }
            wl_compositor::Request::CreateRegion { id } => {
                data_init.init(id, Mutex::new(Region::default()));
            }
            _ => {}
        }
    }
}

/// Regions shape where a surface takes the pointer
/// (`wl_surface.set_input_region`); an opaque region, a hint for
/// compositors that skip what is hidden, is never read.
impl Dispatch<WlRegion, Mutex<Region>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WlRegion,
        request: wl_region::Request,
        region: &Mutex<Region>,
        dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let (added, x, y, width, height) = match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => (true, x, y, width, height),
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => (false, x, y, width, height),
            _ => return,
        };
        // An empty rectangle changes nothing.
        let Some(rect) = Rect::new(x, y, width, height) else {
            return;
        };
        let mut region = region.lock().unwrap_or_else(PoisonError::into_inner);
        if region.rects.len() >= MAX_REGION_RECTS {
            post_no_memory(dh, resource, "too many region rectangles");
            return;
        }
        region.rects.push((added, rect));
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlCallback,
        _request: <WlCallback as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WlSurface,
        request: wl_surface::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let id = resource.id();
        match request {
            wl_surface::Request::Attach { buffer, x, y } => {
                if (x, y) != (0, 0) && resource.version() >= 5 {
                    resource
                        .post_error(wl_surface::Error::InvalidOffset, "attach offsets must be 0");
                    return;
                }
                if let Some(surface) = state.surfaces.get_mut(&id) {
                    surface.pending.buffer =
                        Some(buffer.map_or(BufferChange::Detach, BufferChange::Attach));
                }
            }
            wl_surface::Request::Damage {
                x,
                y,
                width,
                height,
            } => {
                if let Some(surface) = state.surfaces.get_mut(&id) {
                    add_damage(&mut surface.pending.damage, x, y, width, height);
                }
            }
            wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if let Some(surface) = state.surfaces.get_mut(&id) {
                    add_damage(&mut surface.pending.buffer_damage, x, y, width, height);
                }
            }
            wl_surface::Request::Frame { callback } => {
                let callback = data_init.init(callback, ());
                match state.surfaces.get_mut(&id) {
                    Some(surface) if surface.pending.frame.len() < MAX_PENDING_FRAMES => {
                        surface.pending.frame.push(callback);
                    }
                    // Past the limit, a frame callback fires at once:
                    // early, but never lost or held.
                    _ => callback.done(state.time()),
                }
            }
            wl_surface::Request::Commit => state.commit(resource),
            wl_surface::Request::SetBufferScale { scale } => {
                if scale < 1 {
                    resource.post_error(wl_surface::Error::InvalidScale, "scale must be positive");
                } else if let Some(surface) = state.surfaces.get_mut(&id) {
                    surface.pending.scale = Some(scale);
                }
            }
            wl_surface::Request::SetBufferTransform { transform } => match transform {
                WEnum::Value(transform) => {
                    if let Some(surface) = state.surfaces.get_mut(&id) {
                        surface.pending.transform = Some(transform);
                    }
                }
                WEnum::Unknown(_) => {
                    resource.post_error(wl_surface::Error::InvalidTransform, "unknown transform");
                }
            },
            // The region as it is now: changing it later changes no
            // surface it was set on.
            wl_surface::Request::SetInputRegion { region } => {
                let region = region.as_ref().map(|region| {
                    region
                        .data::<Mutex<Region>>()
                        .map(|region| {
                            region
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .clone()
                        })
                        .unwrap_or_default()
                });
                if let Some(surface) = state.surfaces.get_mut(&id) {
                    surface.pending.input_region = Some(Change(region));
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlSurface, _data: &()) {
        state.destroy_surface(resource);
    }
}

/// Applies a commit's buffer scale and transform to `surface`. Returns
/// whether they changed, and the commit's damage both ways round: in
/// buffer pixels to copy, in surface coordinates to redraw. `None`, after
/// `invalid_size`, when the buffer's sides aren't multiples of its scale.
fn map_commit(surface: &mut Surface, pending: &Pending) -> Option<(bool, Vec<Rect>, Vec<Rect>)> {
    // The buffer's size, and the surface's it makes, which must be
    // whole: `wl_surface`'s `invalid_size`.
    let old_mapping = surface.mapping;
    let mapping = Mapping {
        scale: pending.scale.unwrap_or(old_mapping.scale),
        transform: pending.transform.unwrap_or(old_mapping.transform),
    };
    let buffer_size = match &pending.buffer {
        Some(BufferChange::Attach(buffer)) => buffer
            .data::<BufferSpec>()
            .map(|spec| (spec.width(), spec.height())),
        Some(BufferChange::Detach) => None,
        None => surface
            .pixels
            .as_ref()
            .map(|pixels| (pixels.width(), pixels.height())),
    };
    let sizes = match buffer_size {
        Some((width, height)) => {
            let Some(surface_size) = mapping.surface_size(width, height) else {
                surface.resource.post_error(
                    wl_surface::Error::InvalidSize,
                    "the buffer's sides must be multiples of its scale",
                );
                return None;
            };
            let buffer = (
                i32::try_from(width).unwrap_or(i32::MAX),
                i32::try_from(height).unwrap_or(i32::MAX),
            );
            Some((buffer, surface_size))
        }
        None => None,
    };
    surface.mapping = mapping;

    // Damage either way round: buffer pixels to copy, surface
    // coordinates to redraw.
    let (buffer_damage, damage) = match sizes {
        Some((buffer, surface_size)) => {
            let whole = |size: (i32, i32)| Rect::new(0, 0, size.0, size.1);
            let in_buffer: Vec<Rect> = pending
                .buffer_damage
                .iter()
                .filter_map(|rect| rect.intersect(whole(buffer)?))
                .chain(
                    pending
                        .damage
                        .iter()
                        .filter_map(|rect| mapping.to_buffer(*rect, surface_size)),
                )
                .collect();
            let on_surface: Vec<Rect> = pending
                .damage
                .iter()
                .filter_map(|rect| rect.intersect(whole(surface_size)?))
                .chain(
                    pending
                        .buffer_damage
                        .iter()
                        .filter_map(|rect| mapping.to_surface(*rect, buffer)),
                )
                .collect();
            (in_buffer, on_surface)
        }
        None => (Vec::new(), Vec::new()),
    };
    Some((mapping != old_mapping, buffer_damage, damage))
}

/// Adds a damage rectangle a surface collects before its commit.
fn add_damage(damage: &mut Vec<Rect>, x: i32, y: i32, width: i32, height: i32) {
    let Some(rect) = Rect::new(x, y, width, height) else {
        return;
    };
    if damage.len() < MAX_PENDING_DAMAGE {
        damage.push(rect);
    } else if let Some(all) = Rect::new(0, 0, i32::MAX, i32::MAX) {
        // Too many pieces: the whole surface changed.
        damage.clear();
        damage.push(all);
    }
}

impl State {
    /// Applies a surface's pending state: copies its new buffer, records
    /// damage and frame callbacks, and updates its window.
    fn commit(&mut self, resource: &WlSurface) {
        let id = resource.id();
        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        let mut pending = std::mem::take(&mut surface.pending);
        if let Some(Change(region)) = pending.input_region.take() {
            surface.input_region = region;
        }
        let children = surface.children.clone();
        if matches!(surface.role, Role::Cursor) {
            self.cursor_dirty = true;
        }
        let time = self.time();
        let hidden = self.hidden_window_of(&id);
        for callback in std::mem::take(&mut pending.frame) {
            if self.frame_callbacks.len() + self.held_callbacks.len() >= MAX_FRAME_CALLBACKS {
                callback.done(time);
            } else if let Some(window) = hidden {
                self.held_callbacks.push((window, callback));
            } else {
                self.frame_callbacks.push(callback);
            }
        }

        // Children's positions apply with their parent's commit.
        let mut moved = false;
        for child in children {
            if let Some(Surface {
                role: Role::Subsurface(sub),
                ..
            }) = self.surfaces.get_mut(&child)
                && let Some(position) = sub.pending_position.take()
            {
                moved |= sub.position != position;
                sub.position = position;
            }
        }

        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        if let Role::Xdg(xdg) = &mut surface.role {
            if let Some(geometry) = xdg.pending_geometry.take() {
                moved |= xdg.geometry != Some(geometry);
                xdg.geometry = Some(geometry);
            }
            let attaching = matches!(pending.buffer, Some(BufferChange::Attach(_)));
            if attaching && !xdg.acked {
                xdg.resource.post_error(
                    wayland_protocols::xdg::shell::server::xdg_surface::Error::UnconfiguredBuffer,
                    "a buffer was attached before the first configure was acked",
                );
                return;
            }
        }

        let Some((remapped, buffer_damage, mut damage)) = map_commit(surface, &pending) else {
            return;
        };
        let mut resized = remapped;
        let detached = matches!(pending.buffer, Some(BufferChange::Detach));
        match pending.buffer {
            Some(BufferChange::Attach(buffer)) => {
                match self.copy_buffer(&id, &buffer, &buffer_damage) {
                    Ok(new_size) => {
                        resized |= new_size;
                        buffer.release();
                    }
                    Err(()) => return,
                }
            }
            Some(BufferChange::Detach) => {
                if let Some(surface) = self.surfaces.get_mut(&id) {
                    resized = surface.pixels.take().is_some();
                }
            }
            None => damage.clear(),
        }

        match self.surfaces.get(&id).map(|surface| &surface.role) {
            Some(Role::Xdg(_)) => super::xdg::commit(self, &id, detached),
            Some(Role::X11(window)) => {
                let window = *window;
                self.x11_committed(window, detached);
            }
            _ => {}
        }

        // Where the change lands in its window's client area.
        let Some(window) = self.window_of(&id) else {
            return;
        };
        let full = resized || moved;
        let origin = self.surface_origin(&id, 0).unwrap_or((0, 0));
        let window_damage: Vec<Rect> = if full {
            Vec::new()
        } else {
            damage
                .iter()
                .map(|rect| rect.translate(origin.0, origin.1))
                .collect()
        };
        if full || !window_damage.is_empty() {
            self.present_later(window, window_damage);
        }
    }

    /// Copies a committed buffer's damaged rows, `damage` being in buffer
    /// pixels, into the surface's pixels. Returns whether the buffer changed
    /// size or opacity; `Err` when the app was disconnected for a bad buffer.
    fn copy_buffer(
        &mut self,
        id: &wayland_server::backend::ObjectId,
        buffer: &WlBuffer,
        damage: &[Rect],
    ) -> Result<bool, ()> {
        let Some(spec) = buffer.data::<BufferSpec>() else {
            buffer.post_error(
                wl_shm::Error::InvalidFd,
                "only wl_shm buffers are supported",
            );
            return Err(());
        };
        let (width, height) = (spec.width(), spec.height());
        let resized = self.surfaces.get(id).is_some_and(|surface| {
            surface
                .pixels
                .as_ref()
                .is_none_or(|pixels| (pixels.width(), pixels.height()) != (width, height))
        });
        if resized {
            // Every surface's pixels count against one budget, so many
            // large buffers can't exhaust the Seat's memory.
            let held: usize = self
                .surfaces
                .iter()
                .filter(|(other, _)| *other != id)
                .filter_map(|(_, surface)| surface.pixels.as_ref())
                .map(|pixels| pixels.data().len())
                .sum();
            let wanted =
                usize::try_from(u64::from(width) * u64::from(height) * 4).unwrap_or(usize::MAX);
            if held.saturating_add(wanted) > MAX_SURFACE_BYTES {
                post_no_memory(&self.dh, buffer, "too many pixels on the Seat");
                return Err(());
            }
        }
        let Some(surface) = self.surfaces.get_mut(id) else {
            return Err(());
        };
        if resized {
            surface.pixels = Pixmap::new(width, height);
        }
        // Opaque or not holds for all of its pixels, so a buffer that
        // changes opacity is read and presented whole.
        let opaque = spec.is_opaque();
        let turned = surface.opaque != opaque;
        let Some(pixels) = surface.pixels.as_mut() else {
            return Err(());
        };
        // Only the damaged rows change; a new size, no damage or another
        // format reads all.
        let rows = if resized || damage.is_empty() || turned {
            0..height
        } else {
            let top = damage.iter().map(|rect| rect.y()).min().unwrap_or(0).max(0);
            let bottom = damage
                .iter()
                .map(|rect| rect.bottom())
                .max()
                .unwrap_or(0)
                .max(0);
            u32::try_from(top).unwrap_or(0)..u32::try_from(bottom).unwrap_or(0)
        };
        if let Err(error) = spec.read_rows(rows, pixels, &mut self.scratch) {
            buffer.post_error(
                wl_shm::Error::InvalidFd,
                format!("the buffer's pool is shorter than declared: {error}"),
            );
            return Err(());
        }
        surface.opaque = opaque;
        Ok(resized || turned)
    }

    fn destroy_surface(&mut self, resource: &WlSurface) {
        let id = resource.id();
        let Some(surface) = self.surfaces.remove(&id) else {
            return;
        };
        match surface.role {
            Role::Subsurface(sub) => {
                if let Some(parent) = self.surfaces.get_mut(&sub.parent) {
                    parent.children.retain(|child| *child != id);
                }
                if let Some(window) = self.window_of(&sub.parent) {
                    self.present(window, &[]);
                }
            }
            Role::Xdg(Xdg {
                kind: super::XdgKind::Toplevel(toplevel),
                ..
            }) => {
                if let Some(window) = toplevel.window {
                    self.unmap_window(window);
                }
            }
            Role::Xdg(Xdg {
                kind: super::XdgKind::Popup(popup),
                ..
            }) => {
                self.popups.retain(|other| *other != id);
                if let Some(window) = self.window_of(&popup.parent) {
                    self.present(window, &[]);
                }
            }
            Role::Cursor => self.cursor_dirty = true,
            Role::X11(window) => self.x11_surface_destroyed(window),
            Role::Xdg(_) | Role::None => {}
        }
        for child in surface.children {
            if let Some(child) = self.surfaces.get_mut(&child) {
                child.role = Role::None;
            }
        }
        if self.pointer.focus.as_ref() == Some(resource) {
            self.pointer.focus = None;
            // The look the app set goes with it, as on leaving it.
            if self.pointer.cursor.take().is_some() {
                self.cursor_dirty = true;
            }
        }
        if self.pointer.grab.as_ref() == Some(resource) {
            self.pointer.grab = None;
            self.pointer.buttons.clear();
            self.pointer.press_serial = None;
        }
        if self.held_drag_over() == Some(resource) {
            self.drag_leave();
        }
        if self.keyboard.focus.as_ref() == Some(resource) {
            self.keyboard.focus = None;
        }
    }
}

// ---- wl_subcompositor, wl_subsurface --------------------------------------

impl GlobalDispatch<WlSubcompositor, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlSubcompositor>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlSubcompositor, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WlSubcompositor,
        request: wl_subcompositor::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_subcompositor::Request::GetSubsurface {
            id,
            surface,
            parent,
        } = request
        {
            let child = surface.id();
            let has_role = state
                .surfaces
                .get(&child)
                .is_none_or(|surface| !matches!(surface.role, Role::None));
            // A parent may not be the surface itself or one of its children.
            let cycle = surface == parent || state.is_ancestor(&child, &parent.id());
            if has_role || cycle {
                resource.post_error(
                    wl_subcompositor::Error::BadSurface,
                    "the surface already has a role or can't be its parent's child",
                );
                return;
            }
            data_init.init(id, surface);
            if let Some(surface) = state.surfaces.get_mut(&child) {
                surface.role = Role::Subsurface(Subsurface {
                    parent: parent.id(),
                    position: (0, 0),
                    pending_position: None,
                });
            }
            if let Some(parent) = state.surfaces.get_mut(&parent.id()) {
                parent.children.push(child);
            }
        }
    }
}

impl State {
    /// Whether `ancestor` is `id`'s parent, or its parent's, and so on.
    fn is_ancestor(
        &self,
        ancestor: &wayland_server::backend::ObjectId,
        id: &wayland_server::backend::ObjectId,
    ) -> bool {
        let mut current = id.clone();
        for _ in 0..super::MAX_TREE_DEPTH {
            let Some(Surface {
                role: Role::Subsurface(sub),
                ..
            }) = self.surfaces.get(&current)
            else {
                return false;
            };
            if sub.parent == *ancestor {
                return true;
            }
            current = sub.parent.clone();
        }
        true
    }
}

impl Dispatch<WlSubsurface, WlSurface> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WlSubsurface,
        request: wl_subsurface::Request,
        surface: &WlSurface,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let id = surface.id();
        let parent = match state.surfaces.get(&id).map(|surface| &surface.role) {
            Some(Role::Subsurface(sub)) => sub.parent.clone(),
            _ => return,
        };
        match request {
            wl_subsurface::Request::SetPosition { x, y } => {
                if let Some(Surface {
                    role: Role::Subsurface(sub),
                    ..
                }) = state.surfaces.get_mut(&id)
                {
                    sub.pending_position = Some((x, y));
                }
            }
            wl_subsurface::Request::PlaceAbove { ref sibling }
            | wl_subsurface::Request::PlaceBelow { ref sibling } => {
                let above = matches!(request, wl_subsurface::Request::PlaceAbove { .. });
                let Some(parent_surface) = state.surfaces.get_mut(&parent) else {
                    return;
                };
                let sibling = sibling.id();
                let is_sibling = sibling == parent || parent_surface.children.contains(&sibling);
                if !is_sibling || sibling == id {
                    resource.post_error(wl_subsurface::Error::BadSurface, "not a sibling");
                    return;
                }
                parent_surface.children.retain(|child| *child != id);
                let index = if sibling == parent {
                    // Children are all above the parent; the lowest is
                    // right above it.
                    0
                } else {
                    let at = parent_surface
                        .children
                        .iter()
                        .position(|child| *child == sibling)
                        .unwrap_or(0);
                    if above { at + 1 } else { at }
                };
                parent_surface.children.insert(index, id);
                // Restacked surfaces show where no damage says they changed.
                if let Some(window) = state.window_of(&parent) {
                    state.present(window, &[]);
                }
            }
            // Synchronized subsurfaces show each commit as it comes, which
            // is the desynchronized behavior; apps see no difference but
            // timing.
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &WlSubsurface,
        surface: &WlSurface,
    ) {
        let id = surface.id();
        let Some(Surface { role, .. }) = state.surfaces.get_mut(&id) else {
            return;
        };
        let Role::Subsurface(sub) = std::mem::replace(role, Role::None) else {
            return;
        };
        if let Some(parent) = state.surfaces.get_mut(&sub.parent) {
            parent.children.retain(|child| *child != id);
        }
        if let Some(window) = state.window_of(&sub.parent) {
            state.present(window, &[]);
        }
    }
}

// ---- wl_shm, wl_shm_pool, wl_buffer ---------------------------------------

impl GlobalDispatch<WlShm, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlShm>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shm = data_init.init(resource, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
    }
}

impl Dispatch<WlShm, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WlShm,
        request: wl_shm::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            match Pool::new(fd, size) {
                Ok(pool) => {
                    data_init.init(id, Arc::new(pool));
                }
                Err(error) => resource.post_error(error.code, error.message),
            }
        }
    }
}

impl Dispatch<WlShmPool, Arc<Pool>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &WlShmPool,
        request: wl_shm_pool::Request,
        pool: &Arc<Pool>,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let format = match format {
                    WEnum::Value(format) => PixelFormat::from_wire(format),
                    WEnum::Unknown(_) => None,
                };
                let Some(format) = format else {
                    resource.post_error(wl_shm::Error::InvalidFormat, "only ARGB8888 and XRGB8888");
                    return;
                };
                match BufferSpec::new(Arc::clone(pool), offset, width, height, stride, format) {
                    Ok(spec) => {
                        data_init.init(id, spec);
                    }
                    Err(error) => resource.post_error(error.code, error.message),
                }
            }
            wl_shm_pool::Request::Resize { size } => {
                if let Err(error) = pool.resize(size) {
                    resource.post_error(error.code, error.message);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, BufferSpec> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlBuffer,
        _request: wl_buffer::Request,
        _data: &BufferSpec,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

// ---- wl_output ------------------------------------------------------------

impl GlobalDispatch<WlOutput, ()> for State {
    fn bind(
        state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlOutput>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let output = data_init.init(resource, ());
        // About 96 DPI.
        let millimeters = |pixels: u16| i32::from(pixels) * 254 / 960;
        output.geometry(
            0,
            0,
            millimeters(state.viewport.width),
            millimeters(state.viewport.height),
            wl_output::Subpixel::Unknown,
            "Hotseat".to_owned(),
            "Virtual screen".to_owned(),
            wl_output::Transform::Normal,
        );
        if output.version() >= 4 {
            output.name("HOTSEAT-1".to_owned());
            output.description("Hotseat virtual screen".to_owned());
        }
        send_output_mode(&output, state.viewport, state.scale());
        state.outputs.push(output);
    }
}

/// Sends the output's mode, the screen in hardware pixels as `wl_output`
/// counts them: the screen's pixels times `scale`, the buffer pixels apps
/// draw to each of its pixels.
pub(super) fn send_output_mode(output: &WlOutput, viewport: Viewport, scale: i32) {
    output.mode(
        wl_output::Mode::Current | wl_output::Mode::Preferred,
        i32::from(viewport.width) * scale,
        i32::from(viewport.height) * scale,
        60_000,
    );
    if output.version() >= 2 {
        output.scale(scale);
        output.done();
    }
}

/// Shows `surface` on the outputs its app bound.
pub(super) fn enter_outputs(outputs: &[WlOutput], surface: &WlSurface) {
    for output in outputs {
        if output.id().same_client_as(&surface.id()) {
            surface.enter(output);
        }
    }
}

/// Tells `surface`'s app to draw its buffers at `scale`, where its
/// `wl_surface` is new enough to hear it.
pub(super) fn send_preferred_scale(surface: &WlSurface, scale: i32) {
    if surface.version() >= 6 {
        surface.preferred_buffer_scale(scale);
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlOutput,
        _request: wl_output::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlOutput, _data: &()) {
        state.outputs.retain(|output| output != resource);
    }
}

// ---- wl_seat, wl_pointer, wl_keyboard -------------------------------------

impl GlobalDispatch<WlSeat, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlSeat>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let seat = data_init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
        if seat.version() >= 2 {
            seat.name("seat0".to_owned());
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WlSeat,
        request: wl_seat::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_seat::Request::GetPointer { id } => {
                let pointer = data_init.init(id, ());
                state.pointers.push(pointer);
            }
            wl_seat::Request::GetKeyboard { id } => {
                let keyboard = data_init.init(id, ());
                keyboard.keymap(
                    wl_keyboard::KeymapFormat::XkbV1,
                    state.keymap.as_fd(),
                    keymap_size(),
                );
                if keyboard.version() >= 4 {
                    keyboard.repeat_info(25, 600);
                }
                if let Some(focus) = state.keyboard.focus.clone()
                    && focus.id().same_client_as(&keyboard.id())
                {
                    let serial = state.input_serial(&focus);
                    keyboard.enter(serial, &focus, Vec::new());
                }
                state.keyboards.push(keyboard);
            }
            wl_seat::Request::GetTouch { id } => {
                // No touch capability is advertised; the object stays inert.
                data_init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &WlPointer,
        request: wl_pointer::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_pointer::Request::SetCursor {
            serial,
            surface,
            hotspot_x,
            hotspot_y,
        } = request
        {
            if !state.may_set_cursor(client, serial) {
                return;
            }
            if let Some(surface) = &surface
                && let Some(entry) = state.surfaces.get_mut(&surface.id())
            {
                match entry.role {
                    Role::None | Role::Cursor => entry.role = Role::Cursor,
                    _ => {
                        surface.post_error(wl_pointer::Error::Role, "the surface has another role");
                        return;
                    }
                }
            }
            state.pointer.cursor = Some(AppCursor::Surface(
                surface.map(|surface| surface.id()),
                hotspot_x,
                hotspot_y,
            ));
            state.cursor_dirty = true;
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlPointer, _data: &()) {
        state.pointers.retain(|pointer| pointer != resource);
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlKeyboard,
        _request: wl_keyboard::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlKeyboard, _data: &()) {
        state.keyboards.retain(|keyboard| keyboard != resource);
    }
}

impl Dispatch<wayland_server::protocol::wl_touch::WlTouch, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wayland_server::protocol::wl_touch::WlTouch,
        _request: wayland_server::protocol::wl_touch::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}
