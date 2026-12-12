//! `xdg_toplevel_icon_v1`: an app gives a window its own icon, named in the
//! icon themes or as pixels, shown on its titlebar and taskbar button in
//! place of its app's.

use std::sync::{Arc, Mutex, PoisonError};

use tiny_skia::Pixmap;
use wayland_protocols::xdg::toplevel_icon::v1::server::xdg_toplevel_icon_manager_v1::{
    self, XdgToplevelIconManagerV1,
};
use wayland_protocols::xdg::toplevel_icon::v1::server::xdg_toplevel_icon_v1::{
    self, XdgToplevelIconV1,
};
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::shm::BufferSpec;
use super::{Change, State};
use crate::ui::icons;

/// The sides, in surface pixels, the shell asks icons at: those it draws
/// a window's icon at, and the side it is best at.
const ICON_SIZES: [i32; 4] = [24, 32, 48, 64];
/// The most buffers one icon holds: an app gives one a size and scale.
const MAX_ICON_BUFFERS: usize = 8;

/// An icon as its app builds it, until it is given to a window.
#[derive(Debug, Default)]
pub(super) struct Icon {
    name: Option<String>,
    /// Its buffers by side in pixels and scale, each square and `wl_shm`.
    buffers: Vec<(u32, i32, WlBuffer)>,
    /// Given to a window, after which it doesn't change.
    assigned: bool,
}

pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, XdgToplevelIconManagerV1, ()>(1, ());
}

impl GlobalDispatch<XdgToplevelIconManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<XdgToplevelIconManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        for size in ICON_SIZES {
            manager.icon_size(size);
        }
        manager.done();
    }
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &XdgToplevelIconManagerV1,
        request: xdg_toplevel_icon_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_toplevel_icon_manager_v1::Request::CreateIcon { id } => {
                data_init.init(id, Mutex::new(Icon::default()));
            }
            xdg_toplevel_icon_manager_v1::Request::SetIcon { toplevel, icon } => {
                let pixels = icon.and_then(|icon| state.assign_icon(&icon));
                let Some(surface) = toplevel.data::<WlSurface>() else {
                    return;
                };
                if let Some(ours) = state.toplevel_mut(surface)
                    && ours.resource == toplevel
                {
                    ours.pending_icon = Some(Change(pixels));
                }
            }
            // `destroy`: icons given stay with their windows.
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevelIconV1, Mutex<Icon>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgToplevelIconV1,
        request: xdg_toplevel_icon_v1::Request,
        data: &Mutex<Icon>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut icon = data.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(request, xdg_toplevel_icon_v1::Request::Destroy) && icon.assigned {
            resource.post_error(
                xdg_toplevel_icon_v1::Error::Immutable,
                "the icon was already given to a window",
            );
            return;
        }
        match request {
            xdg_toplevel_icon_v1::Request::SetName { icon_name } => icon.name = Some(icon_name),
            xdg_toplevel_icon_v1::Request::AddBuffer { buffer, scale } => {
                let side = u32::try_from(scale)
                    .ok()
                    .filter(|&scale| scale >= 1)
                    .and_then(|scale| {
                        let spec = buffer.data::<BufferSpec>()?;
                        let (width, height) = (spec.width(), spec.height());
                        (width == height && width % scale == 0).then_some(width)
                    });
                let Some(side) = side else {
                    resource.post_error(
                        xdg_toplevel_icon_v1::Error::InvalidBuffer,
                        "an icon's buffer must be a square wl_shm buffer divisible by its scale",
                    );
                    return;
                };
                icon.buffers
                    .retain(|(other, other_scale, _)| (*other, *other_scale) != (side, scale));
                if icon.buffers.len() >= MAX_ICON_BUFFERS {
                    super::protocol::post_no_memory(&state.dh, resource, "too many icon buffers");
                    return;
                }
                icon.buffers.push((side, scale, buffer));
            }
            // `destroy`: a window given the icon keeps its pixels.
            _ => {}
        }
    }
}

impl State {
    /// Gives `icon` to a window, after which it doesn't change: its pixels,
    /// by its name in the icon themes, else from the buffer closest to
    /// the side the shell draws it best at, made no larger than an app's
    /// icon is kept. `None` for an icon with neither, or a name not found
    /// and no buffer.
    fn assign_icon(&mut self, resource: &XdgToplevelIconV1) -> Option<Arc<Pixmap>> {
        let data = resource.data::<Mutex<Icon>>()?;
        let mut icon = data.lock().unwrap_or_else(PoisonError::into_inner);
        icon.assigned = true;
        if icon.buffers.iter().any(|(_, _, buffer)| !buffer.is_alive()) {
            resource.post_error(
                xdg_toplevel_icon_v1::Error::NoBuffer,
                "an icon's buffer was destroyed before the icon",
            );
            return None;
        }
        let named = icon.name.as_deref().and_then(|name| {
            self.app_sources
                .as_ref()
                .and_then(|sources| sources.icon_named(name))
        });
        if named.is_some() {
            return named;
        }
        let spec = icons::best_window_icon(
            icon.buffers
                .iter()
                .filter_map(|(side, _, buffer)| Some((*side, buffer.data::<BufferSpec>()?))),
        )?;
        let mut pixels = Pixmap::new(spec.width(), spec.height())?;
        let mut scratch = std::mem::take(&mut self.scratch);
        let read = spec.read_rows(0..spec.height(), &mut pixels, &mut scratch);
        self.scratch = scratch;
        if let Err(error) = read {
            tracing::debug!(%error, "couldn't read a window's icon");
            return None;
        }
        icons::shrink(pixels).map(Arc::new)
    }
}
