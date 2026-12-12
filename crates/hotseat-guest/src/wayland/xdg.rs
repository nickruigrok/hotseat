//! `xdg_wm_base`: app windows (toplevels), menus and dropdowns (popups),
//! and decorations. As `xdg-decoration` says, an app that never asks draws
//! its own frame, which the shell moves and resizes when the app asks; the
//! shell draws the titlebar of one that asks for a decoration, unless it
//! asks for its own frame.

use std::sync::{Arc, Mutex, PoisonError};

use wayland_protocols::xdg::decoration::zv1::server::zxdg_decoration_manager_v1::{
    self, ZxdgDecorationManagerV1,
};
use wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::{
    self, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::server::xdg_popup::{self, XdgPopup};
use wayland_protocols::xdg::shell::server::xdg_positioner::{self, Anchor, Gravity, XdgPositioner};
use wayland_protocols::xdg::shell::server::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::server::xdg_toplevel::{self, ResizeEdge, XdgToplevel};
use wayland_protocols::xdg::shell::server::xdg_wm_base::{self, XdgWmBase};
use wayland_server::backend::{ClientId, ObjectId};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use super::{Change, Popup, Role, State, Surface, Toplevel, Xdg, XdgKind};
use crate::damage::Rect;
use crate::shell::{Horizontal, Placement, ResizeEdges, Vertical, WindowManager};

pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, XdgWmBase, ()>(6, ());
    dh.create_global::<State, ZxdgDecorationManagerV1, ()>(1, ());
}

/// The toplevel states for a window, as the `configure` array carries
/// them: native-endian `u32`s. A minimized window is suspended, for an
/// app that knows the state (version 6), so it stops drawing.
pub(super) fn toplevel_states(
    placement: Placement,
    activated: bool,
    resizing: bool,
    minimized: bool,
    version: u32,
) -> Vec<u8> {
    let mut states = Vec::new();
    if activated {
        states.push(xdg_toplevel::State::Activated);
    }
    if resizing {
        states.push(xdg_toplevel::State::Resizing);
    }
    if minimized && version >= 6 {
        states.push(xdg_toplevel::State::Suspended);
    }
    match placement {
        Placement::Maximized => states.push(xdg_toplevel::State::Maximized),
        Placement::Fullscreen => states.push(xdg_toplevel::State::Fullscreen),
        Placement::SnappedLeft | Placement::SnappedRight if version >= 2 => {
            states.push(xdg_toplevel::State::TiledTop);
            states.push(xdg_toplevel::State::TiledBottom);
            states.push(if placement == Placement::SnappedLeft {
                xdg_toplevel::State::TiledLeft
            } else {
                xdg_toplevel::State::TiledRight
            });
        }
        _ => {}
    }
    states
        .into_iter()
        .flat_map(|state| (state as u32).to_ne_bytes())
        .collect()
}

/// What the shell does with a toplevel's requests, as `wm_capabilities`
/// carries them (version 5): maximizing, full screen and minimizing; it
/// has no window menu.
pub(super) fn wm_capabilities() -> Vec<u8> {
    [
        xdg_toplevel::WmCapabilities::Maximize,
        xdg_toplevel::WmCapabilities::Fullscreen,
        xdg_toplevel::WmCapabilities::Minimize,
    ]
    .into_iter()
    .flat_map(|capability| (capability as u32).to_ne_bytes())
    .collect()
}

/// After an `xdg_surface` commit: maps a new toplevel as a window, or
/// sends a new popup its place. `detached` says the commit removed the
/// buffer, which unmaps the window until the app starts over.
pub(super) fn commit(state: &mut State, id: &ObjectId, detached: bool) {
    let serial = state.next_serial();
    let Some(Surface {
        role: Role::Xdg(xdg),
        resource: surface,
        ..
    }) = state.surfaces.get_mut(id)
    else {
        return;
    };
    let first = !xdg.initial_commit;
    xdg.initial_commit = true;
    match &mut xdg.kind {
        XdgKind::Unassigned => {
            xdg.resource.post_error(
                xdg_surface::Error::NotConstructed,
                "commit before the surface got a toplevel or popup role",
            );
        }
        XdgKind::Toplevel(toplevel) => {
            let surface = surface.clone();
            let latched_clear = toplevel.latch_icon(&mut state.wm);
            if latched_clear.0 {
                state.wm_has_damage = true;
            }
            if let Some((window, app_id)) = latched_clear.1 {
                let fallback = state.resolve_window_fallback_icon(Some(&surface), &app_id);
                if let Some(toplevel) = state.toplevel_mut(&surface) {
                    toplevel.fallback_icon.clone_from(&fallback);
                }
                state.wm.set_window_icon(window, fallback);
            }
            let Some(Surface {
                role: Role::Xdg(xdg),
                ..
            }) = state.surfaces.get_mut(id)
            else {
                return;
            };
            let XdgKind::Toplevel(toplevel) = &mut xdg.kind else {
                return;
            };
            if detached {
                toplevel.pending_min_size = (0, 0);
                toplevel.pending_max_size = (0, 0);
                toplevel.pending_fullscreen = false;
                if let Some(window) = toplevel.window.take() {
                    toplevel.configured = None;
                    xdg.initial_commit = false;
                    xdg.acked = false;
                    state.unmap_window(window);
                }
                return;
            }
            let (min_size, max_size) = (toplevel.pending_min_size, toplevel.pending_max_size);
            if (max_size.0 > 0 && min_size.0 > max_size.0)
                || (max_size.1 > 0 && min_size.1 > max_size.1)
            {
                toplevel.resource.post_error(
                    xdg_toplevel::Error::InvalidSize,
                    "min size exceeds max size",
                );
                return;
            }
            if let Some(window) = toplevel.window {
                if state.wm.set_size_limits(window, min_size, max_size) {
                    state.wm_has_damage = true;
                }
                return;
            }
            map_toplevel(state, id, &surface, (min_size, max_size));
        }
        XdgKind::Popup(popup) => {
            if first {
                let rect = popup.rect;
                popup
                    .resource
                    .configure(rect.x(), rect.y(), rect.width(), rect.height());
                xdg.resource.configure(serial);
                super::protocol::enter_outputs(&state.outputs, surface);
            }
            if detached {
                xdg.initial_commit = false;
                xdg.acked = false;
            }
        }
    }
}

/// Maps a freshly committed `xdg_toplevel` as a window in the shell.
fn map_toplevel(
    state: &mut State,
    id: &ObjectId,
    surface: &WlSurface,
    (min_size, max_size): ((i32, i32), (i32, i32)),
) {
    let Some(toplevel) = state.toplevel_mut(surface) else {
        return;
    };
    let title = toplevel.title.clone();
    let app_id = toplevel.app_id.clone();
    let explicit_icon = toplevel.icon.clone();
    let pending_fullscreen = toplevel.pending_fullscreen;
    let decorated = toplevel.decoration_mode == zxdg_toplevel_decoration_v1::Mode::ServerSide;
    if state.window_count() >= super::MAX_WINDOWS {
        super::protocol::post_no_memory(&state.dh, surface, "too many windows");
        return;
    }
    let fallback_icon = explicit_icon
        .is_none()
        .then(|| state.resolve_window_fallback_icon(Some(surface), &app_id))
        .flatten();
    let window = state.wm.add_window(title);
    state.wm.set_app_id(window, &app_id);
    state.wm.set_decorated(window, decorated);
    state
        .wm
        .set_window_icon(window, explicit_icon.or_else(|| fallback_icon.clone()));
    if min_size != (0, 0) || max_size != (0, 0) {
        state.wm.set_size_limits(window, min_size, max_size);
    }
    if pending_fullscreen {
        state.wm.set_fullscreen(window, true);
    }
    state.wm_has_damage = true;
    state.windows.insert(window, id.clone());
    if let Some(toplevel) = state.toplevel_mut(surface) {
        toplevel.window = Some(window);
        toplevel.fallback_icon = fallback_icon;
    }
    super::protocol::enter_outputs(&state.outputs, surface);
    super::protocol::send_preferred_scale(surface, state.scale());
}

impl Toplevel {
    fn new(resource: XdgToplevel) -> Self {
        Self {
            resource,
            window: None,
            title: String::new(),
            app_id: String::new(),
            configured: None,
            decoration: None,
            // Its own frame until it asks for a decoration.
            decoration_mode: zxdg_toplevel_decoration_v1::Mode::ClientSide,
            pending_min_size: (0, 0),
            pending_max_size: (0, 0),
            pending_icon: None,
            icon: None,
            fallback_icon: None,
            pending_fullscreen: false,
        }
    }

    /// Latches a new icon of its own, and shows it on its window. Returns
    /// `(changed_on_window, cleared_fallback_target)`: when an explicit
    /// icon is cleared (`None`) on a mapped window, the caller re-resolves
    /// the window's fallback icon for its current `app_id`.
    fn latch_icon(
        &mut self,
        wm: &mut WindowManager,
    ) -> (bool, Option<(crate::shell::WindowId, String)>) {
        let Some(Change(icon)) = self.pending_icon.take() else {
            return (false, None);
        };
        self.icon = icon;
        let Some(window) = self.window else {
            return (false, None);
        };
        if let Some(explicit) = &self.icon {
            wm.set_window_icon(window, Some(Arc::clone(explicit)));
            (true, None)
        } else {
            (true, Some((window, self.app_id.clone())))
        }
    }
}

/// Where a popup goes, relative to its parent's window geometry: placed
/// by its positioner, then slid to stay inside its window.
fn place_popup(state: &State, parent: &ObjectId, positioner: &Positioner) -> Option<Rect> {
    let (width, height) = positioner.size?;
    let (ax, ay, aw, ah) = positioner.anchor_rect?;
    let anchor_x = match positioner.anchor {
        Anchor::Left | Anchor::TopLeft | Anchor::BottomLeft => ax,
        Anchor::Right | Anchor::TopRight | Anchor::BottomRight => ax.saturating_add(aw),
        _ => ax.saturating_add(aw / 2),
    };
    let anchor_y = match positioner.anchor {
        Anchor::Top | Anchor::TopLeft | Anchor::TopRight => ay,
        Anchor::Bottom | Anchor::BottomLeft | Anchor::BottomRight => ay.saturating_add(ah),
        _ => ay.saturating_add(ah / 2),
    };
    let x = match positioner.gravity {
        Gravity::Left | Gravity::TopLeft | Gravity::BottomLeft => anchor_x.saturating_sub(width),
        Gravity::Right | Gravity::TopRight | Gravity::BottomRight => anchor_x,
        _ => anchor_x.saturating_sub(width / 2),
    }
    .saturating_add(positioner.offset.0);
    let y = match positioner.gravity {
        Gravity::Top | Gravity::TopLeft | Gravity::TopRight => anchor_y.saturating_sub(height),
        Gravity::Bottom | Gravity::BottomLeft | Gravity::BottomRight => anchor_y,
        _ => anchor_y.saturating_sub(height / 2),
    }
    .saturating_add(positioner.offset.1);

    // The window's client area, in the parent's geometry coordinates.
    let bounds = state.window_of(parent).and_then(|window| {
        let frame = state.wm.window(window)?;
        let client = state.wm.client_rect(frame);
        let (sx, sy) = state.surface_origin(parent, 0)?;
        let (gx, gy) = state.geometry_offset(parent);
        Some(Rect::new_clamped(
            sx.saturating_add(gx).saturating_neg(),
            sy.saturating_add(gy).saturating_neg(),
            client.width(),
            client.height(),
        ))
    });
    let slide = |at: i32, size: i32, low: i32, high: i32| {
        let last = high.saturating_sub(size);
        if last <= low {
            low
        } else {
            at.clamp(low, last)
        }
    };
    let (x, y) = bounds.map_or((x, y), |bounds| {
        (
            slide(x, width, bounds.x(), bounds.right()),
            slide(y, height, bounds.y(), bounds.bottom()),
        )
    });
    Rect::new(x, y, width, height)
}

/// The frame edges an app asks to resize by.
fn resize_edges(edge: ResizeEdge) -> Option<ResizeEdges> {
    let (horizontal, vertical) = match edge {
        ResizeEdge::Top => (None, Some(Vertical::Top)),
        ResizeEdge::Bottom => (None, Some(Vertical::Bottom)),
        ResizeEdge::Left => (Some(Horizontal::Left), None),
        ResizeEdge::Right => (Some(Horizontal::Right), None),
        ResizeEdge::TopLeft => (Some(Horizontal::Left), Some(Vertical::Top)),
        ResizeEdge::TopRight => (Some(Horizontal::Right), Some(Vertical::Top)),
        ResizeEdge::BottomLeft => (Some(Horizontal::Left), Some(Vertical::Bottom)),
        ResizeEdge::BottomRight => (Some(Horizontal::Right), Some(Vertical::Bottom)),
        _ => (None, None),
    };
    ResizeEdges::new(horizontal, vertical)
}

/// A popup's placement rules.
#[derive(Debug, Clone, Copy)]
pub(super) struct Positioner {
    size: Option<(i32, i32)>,
    anchor_rect: Option<(i32, i32, i32, i32)>,
    anchor: Anchor,
    gravity: Gravity,
    offset: (i32, i32),
}

impl Default for Positioner {
    fn default() -> Self {
        Self {
            size: None,
            anchor_rect: None,
            anchor: Anchor::None,
            gravity: Gravity::None,
            offset: (0, 0),
        }
    }
}

/// What an `xdg_surface` belongs to.
#[derive(Debug)]
pub(super) struct XdgSurfaceData {
    surface: WlSurface,
    wm_base: XdgWmBase,
}

impl State {
    /// Closes grabbing popups when the pointer presses outside every
    /// popup, as clicking away from a menu does.
    pub(super) fn dismiss_popups_outside(&mut self, target: Option<&WlSurface>) {
        let in_popup = target.is_some_and(|target| {
            let mut id = target.id();
            for _ in 0..super::MAX_TREE_DEPTH {
                match self.surfaces.get(&id).map(|surface| &surface.role) {
                    Some(Role::Subsurface(sub)) => id = sub.parent.clone(),
                    Some(Role::Xdg(Xdg {
                        kind: XdgKind::Popup(_),
                        ..
                    })) => return true,
                    _ => return false,
                }
            }
            false
        });
        if in_popup {
            return;
        }
        for id in self.popups.clone().iter().rev() {
            if let Some(Surface {
                role:
                    Role::Xdg(Xdg {
                        kind: XdgKind::Popup(popup),
                        ..
                    }),
                ..
            }) = self.surfaces.get_mut(id)
                && popup.grabbed
            {
                popup.grabbed = false;
                popup.resource.popup_done();
            }
        }
    }

    fn xdg_mut(&mut self, surface: &WlSurface) -> Option<&mut Xdg> {
        match self
            .surfaces
            .get_mut(&surface.id())
            .map(|surface| &mut surface.role)
        {
            Some(Role::Xdg(xdg)) => Some(xdg),
            _ => None,
        }
    }

    pub(super) fn toplevel_mut(&mut self, surface: &WlSurface) -> Option<&mut Toplevel> {
        match self.xdg_mut(surface).map(|xdg| &mut xdg.kind) {
            Some(XdgKind::Toplevel(toplevel)) => Some(toplevel),
            _ => None,
        }
    }
}

// ---- xdg_wm_base, xdg_positioner -----------------------------------------

impl GlobalDispatch<XdgWmBase, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<XdgWmBase>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgWmBase,
        request: xdg_wm_base::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_wm_base::Request::CreatePositioner { id } => {
                data_init.init(id, Mutex::new(Positioner::default()));
            }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                // Every early return posts an error: the new object gets no
                // data then, which only a disconnected client may leave.
                let Some(entry) = state.surfaces.get_mut(&surface.id()) else {
                    resource.post_error(
                        xdg_wm_base::Error::InvalidSurfaceState,
                        "the wl_surface is gone",
                    );
                    return;
                };
                if !matches!(entry.role, Role::None) || entry.pixels.is_some() {
                    resource.post_error(
                        xdg_wm_base::Error::Role,
                        "the surface already has a role or a buffer",
                    );
                    return;
                }
                let xdg_surface = data_init.init(
                    id,
                    XdgSurfaceData {
                        surface,
                        wm_base: resource.clone(),
                    },
                );
                entry.role = Role::Xdg(Xdg {
                    resource: xdg_surface,
                    acked: false,
                    initial_commit: false,
                    geometry: None,
                    pending_geometry: None,
                    kind: XdgKind::Unassigned,
                });
            }
            // A pong needs no answer: the compositor never waits on apps.
            _ => {}
        }
    }
}

impl Dispatch<XdgPositioner, Mutex<Positioner>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &XdgPositioner,
        request: xdg_positioner::Request,
        data: &Mutex<Positioner>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut positioner = data.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            xdg_positioner::Request::SetSize { width, height } => {
                if width < 1 || height < 1 {
                    resource
                        .post_error(xdg_positioner::Error::InvalidInput, "size must be positive");
                    return;
                }
                positioner.size = Some((width, height));
            }
            xdg_positioner::Request::SetAnchorRect {
                x,
                y,
                width,
                height,
            } => {
                if width < 0 || height < 0 {
                    resource.post_error(
                        xdg_positioner::Error::InvalidInput,
                        "anchor rectangle size must not be negative",
                    );
                    return;
                }
                positioner.anchor_rect = Some((x, y, width, height));
            }
            xdg_positioner::Request::SetAnchor {
                anchor: WEnum::Value(anchor),
            } => positioner.anchor = anchor,
            xdg_positioner::Request::SetGravity {
                gravity: WEnum::Value(gravity),
            } => positioner.gravity = gravity,
            xdg_positioner::Request::SetOffset { x, y } => positioner.offset = (x, y),
            // Popups always slide to stay in their window; flipping and
            // resizing are not needed for that.
            _ => {}
        }
    }
}

// ---- xdg_surface, xdg_toplevel, xdg_popup ----------------------------------

impl Dispatch<XdgSurface, XdgSurfaceData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let surface = &data.surface;
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let Some(xdg) = state.xdg_mut(surface) else {
                    resource.post_error(
                        xdg_surface::Error::DefunctRoleObject,
                        "the wl_surface is gone",
                    );
                    return;
                };
                if !matches!(xdg.kind, XdgKind::Unassigned) {
                    resource
                        .post_error(xdg_surface::Error::AlreadyConstructed, "already has a role");
                    return;
                }
                let toplevel = data_init.init(id, surface.clone());
                xdg.kind = XdgKind::Toplevel(Box::new(Toplevel::new(toplevel)));
            }
            xdg_surface::Request::GetPopup {
                id,
                parent,
                positioner,
            } => {
                let Some(parent) = parent
                    .as_ref()
                    .and_then(|parent| parent.data::<XdgSurfaceData>())
                    .map(|parent| parent.surface.id())
                else {
                    data.wm_base.post_error(
                        xdg_wm_base::Error::InvalidPopupParent,
                        "popups need an xdg_surface parent",
                    );
                    return;
                };
                let rules = positioner
                    .data::<Mutex<Positioner>>()
                    .map(|rules| *rules.lock().unwrap_or_else(PoisonError::into_inner))
                    .unwrap_or_default();
                let Some(rect) = place_popup(state, &parent, &rules) else {
                    data.wm_base.post_error(
                        xdg_wm_base::Error::InvalidPositioner,
                        "the positioner needs a size and an anchor rectangle",
                    );
                    return;
                };
                let Some(xdg) = state.xdg_mut(surface) else {
                    resource.post_error(
                        xdg_surface::Error::DefunctRoleObject,
                        "the wl_surface is gone",
                    );
                    return;
                };
                if !matches!(xdg.kind, XdgKind::Unassigned) {
                    resource
                        .post_error(xdg_surface::Error::AlreadyConstructed, "already has a role");
                    return;
                }
                let popup = data_init.init(id, surface.clone());
                xdg.kind = XdgKind::Popup(Box::new(Popup {
                    resource: popup,
                    parent,
                    rect,
                    grabbed: false,
                }));
                state.popups.push(surface.id());
            }
            xdg_surface::Request::SetWindowGeometry {
                x,
                y,
                width,
                height,
            } => {
                let Some(rect) = Rect::new(x, y, width, height) else {
                    resource.post_error(
                        xdg_surface::Error::InvalidSize,
                        "geometry must not be empty",
                    );
                    return;
                };
                if let Some(xdg) = state.xdg_mut(surface) {
                    xdg.pending_geometry = Some(rect);
                }
            }
            xdg_surface::Request::AckConfigure { .. } => {
                if let Some(xdg) = state.xdg_mut(surface) {
                    xdg.acked = true;
                }
            }
            _ => {}
        }
    }

    /// The app should destroy the toplevel or popup first; when it
    /// doesn't, they go with the `xdg_surface`, as they can't show without
    /// it.
    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &XdgSurface,
        data: &XdgSurfaceData,
    ) {
        let id = data.surface.id();
        let Some(entry) = state.surfaces.get_mut(&id) else {
            return;
        };
        if !matches!(entry.role, Role::Xdg(_)) {
            return;
        }
        let Role::Xdg(xdg) = std::mem::replace(&mut entry.role, Role::None) else {
            return;
        };
        // Shown again only under a new role, from a buffer it commits then.
        entry.pixels = None;
        match xdg.kind {
            XdgKind::Toplevel(toplevel) => {
                if let Some(window) = toplevel.window {
                    state.unmap_window(window);
                }
            }
            XdgKind::Popup(popup) => {
                state.release_pointer_surface(&id);
                state.popups.retain(|other| *other != id);
                if let Some(window) = state.window_of(&popup.parent) {
                    state.present(window, &[]);
                }
            }
            XdgKind::Unassigned => {}
        }
    }
}

impl Dispatch<XdgToplevel, WlSurface> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &XdgToplevel,
        request: xdg_toplevel::Request,
        surface: &WlSurface,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(toplevel) = state.toplevel_mut(surface) else {
            return;
        };
        if toplevel.resource != *resource {
            return;
        }
        let window = toplevel.window;
        match request {
            xdg_toplevel::Request::SetTitle { title } => {
                toplevel.title.clone_from(&title);
                if let Some(window) = window {
                    state.wm.set_title(window, title);
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::SetAppId { app_id } => {
                if toplevel.app_id == app_id {
                    return;
                }
                toplevel.app_id.clone_from(&app_id);
                let needs_fallback = toplevel.icon.is_none();
                if !needs_fallback {
                    toplevel.fallback_icon = None;
                }
                if let Some(window) = window {
                    state.wm.set_app_id(window, &app_id);
                    if needs_fallback {
                        let fallback = state.resolve_window_fallback_icon(Some(surface), &app_id);
                        if let Some(toplevel) = state.toplevel_mut(surface) {
                            toplevel.fallback_icon.clone_from(&fallback);
                        }
                        state.wm.set_window_icon(window, fallback);
                    }
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::SetMaximized | xdg_toplevel::Request::UnsetMaximized => {
                if let Some(window) = window {
                    let maximized = matches!(request, xdg_toplevel::Request::SetMaximized);
                    state.wm.set_maximized(window, maximized);
                    state.wm_has_damage = true;
                }
            }
            // The one output is the screen, whichever the app names.
            xdg_toplevel::Request::SetFullscreen { .. }
            | xdg_toplevel::Request::UnsetFullscreen => {
                let fullscreen = matches!(request, xdg_toplevel::Request::SetFullscreen { .. });
                toplevel.pending_fullscreen = fullscreen;
                if let Some(window) = window {
                    state.wm.set_fullscreen(window, fullscreen);
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::SetMinimized => {
                if let Some(window) = window {
                    state.wm.minimize_window(window);
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::Move { serial, .. } => {
                if let Some(window) = window
                    && state.may_grab_pointer(client, serial, window)
                    && state.wm.begin_move(window)
                {
                    state.take_pointer_grab();
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::Resize { serial, edges, .. } => {
                if let Some(window) = window
                    && let WEnum::Value(edges) = edges
                    && let Some(edges) = resize_edges(edges)
                    && state.may_grab_pointer(client, serial, window)
                    && state.wm.begin_resize(window, edges)
                {
                    state.take_pointer_grab();
                    state.wm_has_damage = true;
                }
            }
            xdg_toplevel::Request::SetMinSize { width, height } => {
                if width < 0 || height < 0 {
                    resource.post_error(xdg_toplevel::Error::InvalidSize, "negative min size");
                    return;
                }
                // Double-buffered: latched on `wl_surface.commit`.
                toplevel.pending_min_size = (width, height);
            }
            xdg_toplevel::Request::SetMaxSize { width, height } => {
                if width < 0 || height < 0 {
                    resource.post_error(xdg_toplevel::Error::InvalidSize, "negative max size");
                    return;
                }
                // Double-buffered: latched on `wl_surface.commit`.
                toplevel.pending_max_size = (width, height);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &XdgToplevel, surface: &WlSurface) {
        let Some(xdg) = state.xdg_mut(surface) else {
            return;
        };
        if !matches!(&xdg.kind, XdgKind::Toplevel(toplevel) if toplevel.resource == *resource) {
            return;
        }
        if let XdgKind::Toplevel(toplevel) = std::mem::replace(&mut xdg.kind, XdgKind::Unassigned) {
            // Shown again only as a new toplevel, from a buffer it commits
            // once configured.
            if let Some(entry) = state.surfaces.get_mut(&surface.id()) {
                entry.pixels = None;
            }
            if let Some(window) = toplevel.window {
                state.unmap_window(window);
            }
        }
    }
}

impl Dispatch<XdgPopup, WlSurface> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgPopup,
        request: xdg_popup::Request,
        surface: &WlSurface,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_popup::Request::Grab { .. } => {
                if let Some(Xdg {
                    kind: XdgKind::Popup(popup),
                    ..
                }) = state.xdg_mut(surface)
                    && popup.resource == *resource
                {
                    popup.grabbed = true;
                }
            }
            xdg_popup::Request::Reposition { positioner, token } => {
                let rules = positioner
                    .data::<Mutex<Positioner>>()
                    .map(|rules| *rules.lock().unwrap_or_else(PoisonError::into_inner))
                    .unwrap_or_default();
                let Some(parent) = (match state.xdg_mut(surface).map(|xdg| &xdg.kind) {
                    Some(XdgKind::Popup(popup)) if popup.resource == *resource => {
                        Some(popup.parent.clone())
                    }
                    _ => None,
                }) else {
                    return;
                };
                let Some(rect) = place_popup(state, &parent, &rules) else {
                    return;
                };
                let serial = state.next_serial();
                if let Some(Xdg {
                    resource: xdg_surface,
                    kind: XdgKind::Popup(popup),
                    ..
                }) = state.xdg_mut(surface)
                    && popup.resource == *resource
                {
                    popup.rect = rect;
                    popup.resource.repositioned(token);
                    popup
                        .resource
                        .configure(rect.x(), rect.y(), rect.width(), rect.height());
                    xdg_surface.configure(serial);
                }
                if let Some(window) = state.window_of(&surface.id()) {
                    state.present(window, &[]);
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &XdgPopup, surface: &WlSurface) {
        let Some(xdg) = state.xdg_mut(surface) else {
            return;
        };
        if !matches!(&xdg.kind, XdgKind::Popup(popup) if popup.resource == *resource) {
            return;
        }
        let id = surface.id();
        let window = state.window_of(&id);
        state.release_pointer_surface(&id);
        state.popups.retain(|popup| *popup != id);
        if let Some(xdg) = state.xdg_mut(surface)
            && matches!(&xdg.kind, XdgKind::Popup(popup) if popup.resource == *resource)
        {
            xdg.kind = XdgKind::Unassigned;
        }
        if let Some(window) = window {
            state.present(window, &[]);
        }
    }
}

// ---- zxdg_decoration_manager_v1 ------------------------------------------

impl GlobalDispatch<ZxdgDecorationManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZxdgDecorationManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZxdgDecorationManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZxdgDecorationManagerV1,
        request: zxdg_decoration_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } = request
        {
            let Some(surface) = toplevel.data::<WlSurface>().cloned() else {
                // The manager has no errors of its own; the decoration's
                // `orphaned` says what went wrong.
                resource.post_error(
                    zxdg_toplevel_decoration_v1::Error::Orphaned as u32,
                    "the toplevel is gone",
                );
                return;
            };
            let decoration = data_init.init(id, surface.clone());
            let Some(entry) = state.toplevel_mut(&surface) else {
                decoration.post_error(
                    zxdg_toplevel_decoration_v1::Error::Orphaned,
                    "the toplevel is gone",
                );
                return;
            };
            if entry.decoration.is_some() {
                decoration.post_error(
                    zxdg_toplevel_decoration_v1::Error::AlreadyConstructed,
                    "the toplevel already has a decoration",
                );
                return;
            }
            decoration.configure(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            entry.decoration = Some(decoration);
            entry.decoration_mode = zxdg_toplevel_decoration_v1::Mode::ServerSide;
            // The decoration's configure takes effect with the next
            // surface configure.
            entry.configured = None;
            if let Some(window) = entry.window {
                state.wm.set_decorated(window, true);
                state.wm_has_damage = true;
            }
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, WlSurface> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZxdgToplevelDecorationV1,
        request: zxdg_toplevel_decoration_v1::Request,
        surface: &WlSurface,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mode = match request {
            zxdg_toplevel_decoration_v1::Request::SetMode {
                mode: WEnum::Value(mode),
            } => mode,
            // Without a choice, the shell draws the frame.
            zxdg_toplevel_decoration_v1::Request::UnsetMode => {
                zxdg_toplevel_decoration_v1::Mode::ServerSide
            }
            _ => return,
        };
        let Some(toplevel) = state.toplevel_mut(surface) else {
            return;
        };
        resource.configure(mode);
        toplevel.decoration_mode = mode;
        // The decoration's configure takes effect with the next surface
        // configure, at the new client size.
        toplevel.configured = None;
        if let Some(window) = toplevel.window {
            state.wm.set_decorated(
                window,
                mode == zxdg_toplevel_decoration_v1::Mode::ServerSide,
            );
            state.wm_has_damage = true;
        }
    }

    /// Without its decoration, the app draws its own frame again.
    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &ZxdgToplevelDecorationV1,
        surface: &WlSurface,
    ) {
        let Some(toplevel) = state.toplevel_mut(surface) else {
            return;
        };
        if toplevel.decoration.as_ref() != Some(resource) {
            return;
        }
        toplevel.decoration = None;
        toplevel.decoration_mode = zxdg_toplevel_decoration_v1::Mode::ClientSide;
        toplevel.configured = None;
        if let Some(window) = toplevel.window {
            state.wm.set_decorated(window, false);
            state.wm_has_damage = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_states(bytes: &[u8]) -> Vec<u32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| u32::from_ne_bytes(chunk))
            .collect()
    }

    #[test]
    fn toplevel_states_gates_tiled_and_suspended_by_protocol_version() {
        let suspended = xdg_toplevel::State::Suspended as u32;
        let tiled_left = xdg_toplevel::State::TiledLeft as u32;
        for version in [1, 4, 5] {
            let states = decode_states(&toplevel_states(
                Placement::SnappedLeft,
                false,
                false,
                true,
                version,
            ));
            assert!(
                !states.contains(&suspended),
                "v{version} must omit Suspended"
            );
            assert_eq!(states.contains(&tiled_left), version >= 2);
        }
        let v6 = decode_states(&toplevel_states(
            Placement::SnappedLeft,
            false,
            false,
            true,
            6,
        ));
        assert!(v6.contains(&suspended));
        assert!(v6.contains(&tiled_left));
    }
}
