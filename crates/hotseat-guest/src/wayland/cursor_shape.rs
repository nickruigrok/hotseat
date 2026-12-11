//! `wp_cursor_shape_v1`: apps name a standard cursor, which goes to viewers
//! as its CSS name, with no image to convert or send.

use wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_device_v1::{
    self, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_manager_v1::{
    self, WpCursorShapeManagerV1,
};
use wayland_server::protocol::wl_pointer::WlPointer;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{AppCursor, State};

/// Each shape's CSS cursor name, in the protocol's order from shape 1.
/// Version 1's shapes are all CSS cursors, so it is the version offered.
pub(crate) const CSS_NAMES: [&str; 34] = [
    "default",
    "context-menu",
    "help",
    "pointer",
    "progress",
    "wait",
    "cell",
    "crosshair",
    "text",
    "vertical-text",
    "alias",
    "copy",
    "move",
    "no-drop",
    "not-allowed",
    "grab",
    "grabbing",
    "e-resize",
    "n-resize",
    "ne-resize",
    "nw-resize",
    "s-resize",
    "se-resize",
    "sw-resize",
    "w-resize",
    "ew-resize",
    "ns-resize",
    "nesw-resize",
    "nwse-resize",
    "col-resize",
    "row-resize",
    "all-scroll",
    "zoom-in",
    "zoom-out",
];

/// The CSS name of the protocol's shape `value`, or `None` past version 1's.
pub(crate) fn css_name(value: u32) -> Option<&'static str> {
    let index = usize::try_from(value.checked_sub(1)?).ok()?;
    CSS_NAMES.get(index).copied()
}

/// The protocol's shape value for the CSS cursor `name`, if it has one.
pub(crate) fn shape_value(name: &str) -> Option<u32> {
    let index = CSS_NAMES.iter().position(|&known| known == name)?;
    u32::try_from(index + 1).ok()
}

pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, WpCursorShapeManagerV1, ()>(1, ());
}

impl GlobalDispatch<WpCursorShapeManagerV1, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpCursorShapeManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WpCursorShapeManagerV1, ()> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpCursorShapeManagerV1,
        request: wp_cursor_shape_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_cursor_shape_manager_v1::Request::GetPointer {
                cursor_shape_device,
                pointer,
            } => {
                data_init.init(cursor_shape_device, Some(pointer));
            }
            // No tablets are offered: its device stays inert.
            wp_cursor_shape_manager_v1::Request::GetTabletToolV2 {
                cursor_shape_device,
                ..
            } => {
                data_init.init(cursor_shape_device, None);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpCursorShapeDeviceV1, Option<WlPointer>> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WpCursorShapeDeviceV1,
        request: wp_cursor_shape_device_v1::Request,
        pointer: &Option<WlPointer>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let wp_cursor_shape_device_v1::Request::SetShape { serial, shape } = request else {
            return;
        };
        let Some(name) = shape
            .into_result()
            .ok()
            .and_then(|shape| css_name(shape.into()))
        else {
            resource.post_error(
                wp_cursor_shape_device_v1::Error::InvalidShape,
                "not a shape of this version",
            );
            return;
        };
        // As with `wl_pointer.set_cursor`: only through a live pointer, by
        // the app under it, naming its latest enter. A tablet's device, or
        // one whose pointer is released, stays inert.
        let allowed = pointer.as_ref().is_some_and(Resource::is_alive)
            && state.may_set_cursor(client, serial);
        if allowed && state.pointer.cursor != Some(AppCursor::Shape(name)) {
            state.pointer.cursor = Some(AppCursor::Shape(name));
            state.cursor_dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shape_maps_to_its_css_name_and_back() {
        assert_eq!(css_name(1), Some("default"));
        assert_eq!(css_name(4), Some("pointer"));
        assert_eq!(css_name(9), Some("text"));
        assert_eq!(css_name(17), Some("grabbing"));
        assert_eq!(css_name(29), Some("nwse-resize"));
        assert_eq!(css_name(34), Some("zoom-out"));
        assert_eq!(css_name(0), None);
        assert_eq!(css_name(35), None, "version 2's are not CSS cursors");
        for value in 1..=34 {
            let name = css_name(value).expect("a v1 shape");
            assert_eq!(shape_value(name), Some(value));
        }
        assert_eq!(shape_value("none"), None);
    }
}
