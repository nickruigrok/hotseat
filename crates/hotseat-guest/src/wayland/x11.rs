//! X11 windows on the desktop: Xwayland draws each one into a surface of
//! its own Wayland connection, and the [window manager](crate::xwayland)
//! names the surface with a `WL_SURFACE_ID` message. A managed window is
//! framed like any app's; one that places itself (a menu, a tooltip) is an
//! unframed [overlay](crate::shell::Overlay) above them.
//!
//! A framed window keeps its frame, place and state from map to unmap,
//! whatever happens to its surface: Xwayland may take its buffer away or
//! name a new surface, and the window shows its next pixels in the same
//! frame. An overlay hides as soon as it has nothing to show, so nothing
//! invisible stays in the pointer's way.
//!
//! This side keeps the shell and the X server agreeing: what the X server
//! says arrives through the `x11_*` methods, and what the shell decided
//! (sizes, focus, closing) goes back as [`X11Request`]s.

use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tiny_skia::Pixmap;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason, ObjectId};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{Client, Resource};

use super::{MAX_SCREEN_SIDE, MAX_WINDOWS, Role, State};
use crate::damage::Rect;
use crate::shell::{Placement, WindowId};

/// The most X11 windows tracked at once; the X server's further windows
/// never show, so no X11 app can fill the compositor's memory.
pub(crate) const MAX_X11_WINDOWS: usize = 256;

/// What the shell asks of the X server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum X11Request {
    /// Move and size a window to `rect`, in screen coordinates.
    Configure { window: u32, rect: Rect },
    /// Tell a window it stays at `rect`: its request changed nothing.
    Notify { window: u32, rect: Rect },
    /// Give a window the keyboard and raise it, or none.
    Focus(Option<u32>),
    /// Ask a window to close: politely when it takes `WM_DELETE_WINDOW`,
    /// otherwise by destroying it.
    Close { window: u32, delete: bool },
    /// Record a window's `_NET_WM_STATE`.
    NetState {
        window: u32,
        maximized: bool,
        fullscreen: bool,
        hidden: bool,
    },
}

/// A window's properties, as read when it asks to be shown.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct X11Properties {
    /// `_NET_WM_NAME`, or `WM_NAME`.
    pub(crate) title: String,
    /// `WM_CLASS`'s class.
    pub(crate) app_id: String,
    /// Whether `WM_PROTOCOLS` lists `WM_DELETE_WINDOW`.
    pub(crate) delete: bool,
    /// What `_NET_WM_WINDOW_TYPE` makes it.
    pub(crate) window_type: X11WindowType,
    /// Whether `_NET_WM_STATE` asks for it full screen.
    pub(crate) fullscreen: bool,
    /// Whether the shell frames it: not when `_MOTIF_WM_HINTS` says its
    /// app draws its own frame.
    pub(crate) decorated: bool,
    /// Its own icon, from `_NET_WM_ICON`.
    pub(crate) icon: Option<Arc<Pixmap>>,
}

impl Default for X11Properties {
    fn default() -> Self {
        Self {
            title: String::new(),
            app_id: String::new(),
            delete: false,
            window_type: X11WindowType::Normal,
            fullscreen: false,
            decorated: true,
            icon: None,
        }
    }
}

/// What an X11 window's `_NET_WM_WINDOW_TYPE` makes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum X11WindowType {
    Normal,
    /// A menu or a tooltip.
    Popup,
}

/// How an X11 window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum X11Kind {
    /// Framed, placed by the shell.
    Managed,
    /// A menu or tooltip by its `_NET_WM_WINDOW_TYPE` when last asked to
    /// be shown: unframed, but read again at the next map.
    Menu,
    /// Placed by its app, as its creation said, for good: unframed.
    OverrideRedirect,
}

impl X11Kind {
    /// Shown as an unframed overlay.
    fn unframed(self) -> bool {
        self != Self::Managed
    }
}

#[derive(Debug)]
struct X11Window {
    kind: X11Kind,
    mapped: bool,
    /// Where the X server has it, in screen coordinates.
    rect: Rect,
    /// As read when it asked to be shown, and kept up to date since.
    properties: X11Properties,
    /// The Xwayland client's surface id, from `WL_SURFACE_ID`.
    surface_id: Option<u32>,
    surface: Option<ObjectId>,
    /// Its shell window or overlay, once it has pixels to show: a window
    /// stays until the X server unmaps it, an overlay until it has nothing
    /// to show.
    shown: Option<WindowId>,
    /// The frame's client area last sent to the X server.
    configured: Option<Rect>,
    /// `_NET_WM_STATE` last sent: maximized, full screen, hidden.
    net_state: Option<(bool, bool, bool)>,
}

/// Every X11 window of the running Xwayland.
#[derive(Debug, Default)]
pub(super) struct X11 {
    /// Xwayland's own Wayland connection: the only client whose surfaces
    /// X11 windows may take.
    client: Option<Client>,
    windows: HashMap<u32, X11Window>,
    requests: Vec<X11Request>,
    /// The X11 window last given the keyboard.
    focus: Option<u32>,
}

/// Xwayland's Wayland connection, which says when it closes.
#[derive(Debug)]
struct XWaylandClient {
    gone: Arc<AtomicBool>,
}

impl ClientData for XWaylandClient {
    fn disconnected(&self, _client: ClientId, _reason: DisconnectReason) {
        self.gone.store(true, Ordering::Relaxed);
    }
}

/// An X11 window's rectangle, its sides at least 1 and at most the
/// largest screen.
fn bounded(rect: Rect) -> Rect {
    let side = |value: i32| value.clamp(1, i32::from(MAX_SCREEN_SIDE));
    Rect::new_clamped(rect.x(), rect.y(), side(rect.width()), side(rect.height()))
}

impl State {
    /// Adds Xwayland's Wayland connection, the one client trusted with X11
    /// windows' surfaces; `gone` is set when it closes.
    pub(crate) fn x11_connect(
        &mut self,
        stream: UnixStream,
        gone: Arc<AtomicBool>,
    ) -> io::Result<()> {
        let client = self
            .dh
            .insert_client(stream, Arc::new(XWaylandClient { gone }))?;
        if let Some(old) = self.x11.client.replace(client) {
            self.dh
                .backend_handle()
                .kill_client(old.id(), DisconnectReason::ConnectionClosed);
        }
        Ok(())
    }

    /// Forgets every X11 window and disconnects Xwayland's Wayland client,
    /// after Xwayland stopped.
    pub(crate) fn x11_reset(&mut self) {
        let windows: Vec<u32> = self.x11.windows.keys().copied().collect();
        for window in windows {
            self.x11_destroyed(window);
        }
        self.x11.requests.clear();
        self.x11.focus = None;
        if let Some(client) = self.x11.client.take() {
            self.dh
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
        }
        self.wm_has_damage = true;
    }

    /// What the shell asked of the X server since the last call.
    pub(crate) fn take_x11_requests(&mut self) -> Vec<X11Request> {
        std::mem::take(&mut self.x11.requests)
    }

    /// Whether `window` is tracked.
    pub(crate) fn x11_tracks(&self, window: u32) -> bool {
        self.x11.windows.contains_key(&window)
    }

    /// A new top-level X11 window; `false` when there are too many to
    /// track it.
    pub(crate) fn x11_created(&mut self, window: u32, override_redirect: bool, rect: Rect) -> bool {
        if self.x11.windows.contains_key(&window) {
            return true;
        }
        if self.x11.windows.len() >= MAX_X11_WINDOWS {
            tracing::warn!("an X11 app opened more windows than the Seat shows");
            return false;
        }
        self.x11.windows.insert(
            window,
            X11Window {
                kind: if override_redirect {
                    X11Kind::OverrideRedirect
                } else {
                    X11Kind::Managed
                },
                mapped: false,
                rect: bounded(rect),
                properties: X11Properties::default(),
                surface_id: None,
                surface: None,
                shown: None,
                configured: None,
                net_state: None,
            },
        );
        true
    }

    /// An X11 window is gone.
    pub(crate) fn x11_destroyed(&mut self, window: u32) {
        self.x11_hide(window);
        let Some(gone) = self.x11.windows.remove(&window) else {
            return;
        };
        if let Some(surface) = gone.surface.and_then(|id| self.surfaces.get_mut(&id))
            && matches!(surface.role, Role::X11(owner) if owner == window)
        {
            surface.role = Role::None;
        }
    }

    /// A managed window asked to be shown, with its properties then; the
    /// window manager maps it.
    pub(crate) fn x11_map_request(&mut self, window: u32, properties: X11Properties) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        // The window type is read again at each map: one that was a menu
        // may come back as a normal window.
        if entry.kind != X11Kind::OverrideRedirect {
            entry.kind = if properties.window_type == X11WindowType::Popup {
                X11Kind::Menu
            } else {
                X11Kind::Managed
            };
        }
        entry.properties = properties;
        entry.mapped = true;
        self.x11_try_show(window);
    }

    /// The X server mapped a window: an override-redirect one maps itself.
    pub(crate) fn x11_mapped(&mut self, window: u32) {
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.mapped = true;
            self.x11_try_show(window);
        }
    }

    /// The X server unmapped a window.
    pub(crate) fn x11_unmapped(&mut self, window: u32) {
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.mapped = false;
        }
        self.x11_hide(window);
    }

    pub(crate) fn x11_set_title(&mut self, window: u32, title: String) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        entry.properties.title.clone_from(&title);
        if let Some(id) = entry.shown.filter(|_| !entry.kind.unframed()) {
            self.wm.set_title(id, title);
            self.wm_has_damage = true;
        }
    }

    pub(crate) fn x11_set_app_id(&mut self, window: u32, app_id: String) {
        let (shown, has_explicit) = {
            let Some(entry) = self.x11.windows.get_mut(&window) else {
                return;
            };
            if entry.properties.app_id == app_id {
                return;
            }
            entry.properties.app_id = app_id;
            (
                entry.shown.filter(|_| !entry.kind.unframed()),
                entry.properties.icon.is_some(),
            )
        };
        if let Some(id) = shown {
            let app_id = self
                .x11
                .windows
                .get(&window)
                .map(|entry| entry.properties.app_id.clone())
                .unwrap_or_default();
            self.wm.set_app_id(id, &app_id);
            if !has_explicit {
                let fallback = self.resolve_window_fallback_icon(None, &app_id);
                self.wm.set_window_icon(id, fallback);
            }
            self.wm_has_damage = true;
        }
    }

    /// Whether the shell frames a window, as its `_MOTIF_WM_HINTS` say.
    pub(crate) fn x11_set_decorated(&mut self, window: u32, decorated: bool) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        entry.properties.decorated = decorated;
        if let Some(id) = entry.shown.filter(|_| !entry.kind.unframed()) {
            self.wm.set_decorated(id, decorated);
            self.wm_has_damage = true;
        }
    }

    /// A window's own icon, from its `_NET_WM_ICON`.
    pub(crate) fn x11_set_icon(&mut self, window: u32, icon: Option<Arc<Pixmap>>) {
        let (shown, app_id) = {
            let Some(entry) = self.x11.windows.get_mut(&window) else {
                return;
            };
            entry.properties.icon.clone_from(&icon);
            (
                entry.shown.filter(|_| !entry.kind.unframed()),
                entry.properties.app_id.clone(),
            )
        };
        if let Some(id) = shown {
            let effective = icon.or_else(|| self.resolve_window_fallback_icon(None, &app_id));
            self.wm.set_window_icon(id, effective);
            self.wm_has_damage = true;
        }
    }

    /// Re-evaluates fallback icons for mapped X11 windows without an
    /// explicit `_NET_WM_ICON` after apps reload.
    pub(super) fn x11_refresh_fallback_icons(&mut self) {
        let windows: Vec<(WindowId, String)> = self
            .x11
            .windows
            .values()
            .filter(|entry| !entry.kind.unframed() && entry.properties.icon.is_none())
            .filter_map(|entry| Some((entry.shown?, entry.properties.app_id.clone())))
            .collect();
        for (window, app_id) in windows {
            let fallback = self.resolve_window_fallback_icon(None, &app_id);
            self.wm.set_window_icon(window, fallback);
            self.wm_has_damage = true;
        }
    }

    pub(crate) fn x11_set_delete(&mut self, window: u32, delete: bool) {
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.properties.delete = delete;
        }
    }

    /// A managed window asks for a new place or size: framed, the shell
    /// keeps the place and gives it the size it can; before that, and
    /// unframed, it gets what it asked within the largest screen.
    pub(crate) fn x11_configure_request(
        &mut self,
        window: u32,
        position: (Option<i32>, Option<i32>),
        size: (Option<i32>, Option<i32>),
    ) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        match entry.shown {
            Some(id) if !entry.kind.unframed() => {
                if size.0.is_some() || size.1.is_some() {
                    let current = entry.configured.unwrap_or(entry.rect);
                    self.wm.request_client_size(
                        id,
                        size.0.unwrap_or(current.width()),
                        size.1.unwrap_or(current.height()),
                    );
                    self.wm_has_damage = true;
                }
                let client = self.wm.client_area(id);
                if let Some(rect) = entry.configured.filter(|rect| Some(*rect) == client) {
                    // Nothing changes, so no real `ConfigureNotify` comes:
                    // ICCCM's synthetic one says so.
                    self.x11.requests.push(X11Request::Notify { window, rect });
                }
            }
            shown => {
                let rect = bounded(Rect::new_clamped(
                    position.0.unwrap_or(entry.rect.x()),
                    position.1.unwrap_or(entry.rect.y()),
                    size.0.unwrap_or(entry.rect.width()),
                    size.1.unwrap_or(entry.rect.height()),
                ));
                entry.rect = rect;
                self.x11
                    .requests
                    .push(X11Request::Configure { window, rect });
                if let Some(id) = shown {
                    self.wm.move_overlay(id, rect);
                    self.present(id, &[]);
                }
            }
        }
    }

    /// The X server moved or sized a window; only an unframed one follows,
    /// as the shell places the framed ones.
    pub(crate) fn x11_moved(&mut self, window: u32, rect: Rect) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        if !entry.kind.unframed() {
            return;
        }
        let rect = bounded(rect);
        let resized = (entry.rect.width(), entry.rect.height()) != (rect.width(), rect.height());
        entry.rect = rect;
        if let Some(id) = entry.shown {
            self.wm.move_overlay(id, rect);
            if resized {
                self.present(id, &[]);
            }
            self.wm_has_damage = true;
        }
    }

    /// A window's maximized state, as its app asked: `None` toggles it.
    pub(crate) fn x11_maximize(&mut self, window: u32, maximized: Option<bool>) {
        let Some(id) = self
            .x11
            .windows
            .get(&window)
            .filter(|entry| !entry.kind.unframed())
            .and_then(|entry| entry.shown)
        else {
            return;
        };
        let Some(placement) = self.wm.window(id).map(crate::shell::Window::placement) else {
            return;
        };
        let maximized = maximized.unwrap_or(placement != Placement::Maximized);
        self.wm.set_maximized(id, maximized);
        self.wm_has_damage = true;
    }

    /// A window's full-screen state, as its app asked: `None` toggles it.
    /// Asked before it is shown, it is shown full screen.
    pub(crate) fn x11_fullscreen(&mut self, window: u32, fullscreen: Option<bool>) {
        let Some(entry) = self
            .x11
            .windows
            .get_mut(&window)
            .filter(|entry| !entry.kind.unframed())
        else {
            return;
        };
        let Some(id) = entry.shown else {
            entry.properties.fullscreen = fullscreen.unwrap_or(!entry.properties.fullscreen);
            return;
        };
        let Some(placement) = self.wm.window(id).map(crate::shell::Window::placement) else {
            return;
        };
        let fullscreen = fullscreen.unwrap_or(placement != Placement::Fullscreen);
        self.wm.set_fullscreen(id, fullscreen);
        self.wm_has_damage = true;
    }

    /// `WL_SURFACE_ID`: Xwayland draws `window` into its surface `id`.
    pub(crate) fn x11_surface_id(&mut self, window: u32, id: u32) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        if entry.surface_id == Some(id) {
            return;
        }
        let old = entry.surface.take();
        entry.surface_id = Some(id);
        if let Some(old) = old {
            self.x11_release_surface(window, &old);
            if let Some(surface) = self.surfaces.get_mut(&old)
                && matches!(surface.role, Role::X11(owner) if owner == window)
            {
                surface.role = Role::None;
            }
        }
        self.x11_pair(window);
    }

    /// Pairs the windows whose surface Xwayland named before the
    /// compositor saw it created.
    pub(super) fn x11_pair_pending(&mut self) {
        let pending: Vec<u32> = self
            .x11
            .windows
            .iter()
            .filter(|(_, entry)| entry.surface_id.is_some() && entry.surface.is_none())
            .map(|(window, _)| *window)
            .collect();
        for window in pending {
            self.x11_pair(window);
        }
    }

    /// Whether `surface` is Xwayland's.
    pub(super) fn is_xwayland(&self, surface: &WlSurface) -> bool {
        self.x11
            .client
            .as_ref()
            .is_some_and(|client| surface.client().is_some_and(|owner| owner == *client))
    }

    /// Gives `window` the surface its `WL_SURFACE_ID` named: only one of
    /// Xwayland's own, and only one without a role, so no app's surface
    /// can be taken over.
    fn x11_pair(&mut self, window: u32) {
        let (Some(client), Some(entry)) = (&self.x11.client, self.x11.windows.get(&window)) else {
            return;
        };
        let (Some(protocol_id), None) = (entry.surface_id, &entry.surface) else {
            return;
        };
        let Ok(surface) = client.object_from_protocol_id::<WlSurface>(&self.dh, protocol_id) else {
            // Not created yet, as far as the compositor read: paired when
            // it is.
            return;
        };
        let id = surface.id();
        let Some(slot) = self.surfaces.get_mut(&id) else {
            return;
        };
        if !matches!(slot.role, Role::None) {
            return;
        }
        slot.role = Role::X11(window);
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.surface = Some(id);
        }
        super::protocol::enter_outputs(&self.outputs, &surface);
        super::protocol::send_preferred_scale(&surface, self.scale());
        self.x11_try_show(window);
    }

    /// Shows a window once it is mapped, paired and has pixels: in its
    /// frame when it has one already, from an earlier surface.
    fn x11_try_show(&mut self, window: u32) {
        let Some(entry) = self.x11.windows.get(&window) else {
            return;
        };
        let Some(surface) = entry.surface.clone() else {
            return;
        };
        let drawn = self
            .surfaces
            .get(&surface)
            .is_some_and(|surface| surface.pixels.is_some());
        if !entry.mapped || !drawn {
            return;
        }
        if let Some(id) = entry.shown {
            if self.windows.get(&id) != Some(&surface) {
                self.windows.insert(id, surface);
                self.sync_keyboard_focus();
                self.present(id, &[]);
            }
            return;
        }
        if self.window_count() >= MAX_WINDOWS {
            tracing::warn!("an X11 app opened more windows than the Seat shows");
            return;
        }
        let id = if entry.kind.unframed() {
            self.wm.add_overlay(entry.rect)
        } else {
            let title = entry.properties.title.clone();
            let app_id = entry.properties.app_id.clone();
            let decorated = entry.properties.decorated;
            let explicit_icon = entry.properties.icon.clone();
            let rect = entry.rect;
            let fullscreen = entry.properties.fullscreen;
            let icon = explicit_icon.or_else(|| self.resolve_window_fallback_icon(None, &app_id));
            let id = self.wm.add_window(title);
            self.wm.set_app_id(id, &app_id);
            self.wm.set_decorated(id, decorated);
            self.wm.set_window_icon(id, icon);
            self.wm.request_client_size(id, rect.width(), rect.height());
            if fullscreen {
                self.wm.set_fullscreen(id, true);
            }
            id
        };
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.shown = Some(id);
        }
        self.windows.insert(id, surface);
        self.wm_has_damage = true;
        self.present(id, &[]);
    }

    /// Takes a window off the desktop, keeping what is known of it: when
    /// the X server unmaps or destroys it, or an overlay has nothing to
    /// show.
    fn x11_hide(&mut self, window: u32) {
        let Some(id) = self.x11.windows.get(&window).and_then(|entry| entry.shown) else {
            return;
        };
        self.unmap_window(id);
        if let Some(entry) = self.x11.windows.get_mut(&window) {
            entry.shown = None;
            entry.configured = None;
            entry.net_state = None;
        }
    }

    /// A paired surface committed: the window shows once it has pixels.
    /// When its buffer was taken away, an overlay hides; a framed window
    /// stays, its frame empty until it draws again (the commit's
    /// [`present`](State::present) drops the old pixels).
    pub(super) fn x11_committed(&mut self, window: u32, detached: bool) {
        if !detached {
            self.x11_try_show(window);
            return;
        }
        if self
            .x11
            .windows
            .get(&window)
            .is_some_and(|entry| entry.kind.unframed())
        {
            self.x11_hide(window);
        }
    }

    /// A paired surface was destroyed: the window shows again once
    /// Xwayland names a new one and draws into it.
    pub(super) fn x11_surface_destroyed(&mut self, window: u32) {
        let Some(entry) = self.x11.windows.get_mut(&window) else {
            return;
        };
        entry.surface_id = None;
        if let Some(old) = entry.surface.take() {
            self.x11_release_surface(window, &old);
        }
    }

    /// `window` no longer draws into `old`: an overlay hides, and a framed
    /// window keeps its frame, empty, without the surface, which no longer
    /// gets the pointer or the keyboard.
    fn x11_release_surface(&mut self, window: u32, old: &ObjectId) {
        let Some(entry) = self.x11.windows.get(&window) else {
            return;
        };
        let Some(id) = entry.shown.filter(|_| !entry.kind.unframed()) else {
            self.x11_hide(window);
            return;
        };
        self.release_pointer_surface(old);
        if self.windows.get(&id) == Some(old) {
            self.windows.remove(&id);
        }
        self.sync_keyboard_focus();
        if self.wm.clear_client_buffer(id) {
            self.wm_has_damage = true;
        }
    }

    /// The X11 window shown as shell window or overlay `id`.
    pub(super) fn x11_window_of(&self, id: WindowId) -> Option<u32> {
        self.x11
            .windows
            .iter()
            .find(|(_, entry)| entry.shown == Some(id))
            .map(|(window, _)| *window)
    }

    /// The shell's close button or `Alt+F4` on an X11 window.
    pub(super) fn x11_close(&mut self, window: u32) {
        if let Some(entry) = self.x11.windows.get(&window) {
            self.x11.requests.push(X11Request::Close {
                window,
                delete: entry.properties.delete,
            });
        }
    }

    pub(super) fn x11_app_id(&self, window: u32) -> Option<String> {
        self.x11
            .windows
            .get(&window)
            .map(|entry| entry.properties.app_id.clone())
    }

    /// Tells the X server where the shell put its framed windows, which
    /// has the keyboard, and which are maximized or minimized.
    pub(super) fn sync_x11(&mut self) {
        if self.x11.client.is_none() {
            return;
        }
        let focused = self.wm.focused().and_then(|id| self.x11_window_of(id));
        if focused != self.x11.focus {
            self.x11.focus = focused;
            self.x11.requests.push(X11Request::Focus(focused));
        }
        let mut resized = Vec::new();
        for (&window, entry) in &mut self.x11.windows {
            let Some(frame) = entry
                .shown
                .filter(|_| !entry.kind.unframed())
                .and_then(|id| self.wm.window(id))
            else {
                continue;
            };
            let client = self.wm.client_rect(frame);
            if entry.configured != Some(client) {
                if entry.configured.is_some_and(|old| {
                    (old.width(), old.height()) != (client.width(), client.height())
                }) {
                    resized.push(frame.id());
                }
                entry.configured = Some(client);
                entry.rect = client;
                self.x11.requests.push(X11Request::Configure {
                    window,
                    rect: client,
                });
            }
            let state = (
                frame.placement() == Placement::Maximized,
                frame.placement() == Placement::Fullscreen,
                frame.is_minimized(),
            );
            entry.properties.fullscreen = state.1;
            if entry.net_state != Some(state) {
                entry.net_state = Some(state);
                self.x11.requests.push(X11Request::NetState {
                    window,
                    maximized: state.0,
                    fullscreen: state.1,
                    hidden: state.2,
                });
            }
        }
        // The last frame shows at the new size until the app draws one.
        for id in resized {
            self.present(id, &[]);
        }
    }
}
