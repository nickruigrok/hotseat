//! The clipboard and drops: `wl_data_device_manager` and its devices,
//! sources and offers, for text, PNG images and file lists
//! (`text/uri-list`).
//!
//! The compositor holds the clipboard itself. When an app copies, it reads
//! the copy out right away and sends it to the host; when the focused app
//! pastes, it writes its copy. So the clipboard outlives the app that
//! copied, and the host and every app see the same content.
//!
//! Files a viewer drops on the screen reach the app under the point as a
//! drag that enters and drops at once: the app is offered the files'
//! `text/uri-list` to move or copy, and the drop follows its answer, the
//! action it prefers, or a short wait for apps that take drops without
//! one, which copy. The files are staged for the drop, so an app that moves
//! them takes them out whole, and one that copies reads them where they
//! wait. Only one such drag runs at a time; a new one ends the last.
//!
//! An app may drag from its own press of the primary button
//! (`wl_data_device.start_drag`): the compositor then holds the pointer,
//! offers the drag to the app under it, relaying that app's answers and
//! reads to the dragging app, and drops it there when the button comes up.
//! Over the desktop, it reads the files' `text/uri-list` itself and hands
//! them to the desktop to move there.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hotseat_proto::{
    GuestMessage, InputEvent, MAX_FILE_BYTES, MAX_PAYLOAD_LEN, MouseButton, StreamFrame,
};
use wayland_server::backend::ClientId;
use wayland_server::protocol::wl_data_device::{self, WlDataDevice};
use wayland_server::protocol::wl_data_device_manager::{self, DndAction, WlDataDeviceManager};
use wayland_server::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_server::protocol::wl_data_source::{self, WlDataSource};
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use crate::file_uri::{self, COPIED_FILES, MAX_LIST_BYTES, URI_LIST};
use crate::shell::wm::{DesktopDrop, ToastKind};

use super::{
    CLIPBOARD_WRITE_TIMEOUT, ClipboardRead, ClipboardWrite, MAX_CLIPBOARD_WRITES, State, write_some,
};

/// The text types the clipboard offers and reads, most preferred first.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// The types an app's copy is read as, the most preferred first: a list
/// of files cut or copied before text, which an app may offer beside it,
/// and a plain list of links after text and images, as a browser offers
/// with a link's text.
const READ_MIMES: [&str; 6] = [
    COPIED_FILES,
    TEXT_MIMES[0],
    TEXT_MIMES[1],
    TEXT_MIMES[2],
    "image/png",
    URI_LIST,
];
/// The longest clipboard text: what fits a stream frame with its type.
const MAX_CLIPBOARD_BYTES: usize = MAX_PAYLOAD_LEN - 256;
/// The most types one source may offer.
const MAX_SOURCE_MIMES: usize = 64;
/// How long a drop waits for the app to accept it before dropping anyway.
const DROP_ACCEPT_TIMEOUT: Duration = Duration::from_millis(100);
/// How long a dropped offer waits for the app to finish reading it before
/// the drag leaves.
const DROP_FINISH_TIMEOUT: Duration = CLIPBOARD_WRITE_TIMEOUT;

/// What the clipboard holds, by the types it is offered as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClipKind {
    Text,
    Png,
    /// Files, as a `text/uri-list`: cut, to be moved where pasted, or
    /// copied.
    Files {
        cut: bool,
    },
}

impl ClipKind {
    /// The types it is offered as, the stream's first.
    const fn mimes(self) -> &'static [&'static str] {
        match self {
            Self::Text => &TEXT_MIMES,
            Self::Png => &["image/png"],
            Self::Files { .. } => &[URI_LIST, COPIED_FILES],
        }
    }
}

/// Whether `mime` names text: any `text/plain`, whatever its case and
/// parameters.
fn is_text(mime: &str) -> bool {
    mime.get(.."text/plain".len()).is_some_and(|start| {
        start.eq_ignore_ascii_case("text/plain")
            && mime["text/plain".len()..]
                .chars()
                .next()
                .is_none_or(|ch| ch == ';' || ch.is_ascii_whitespace())
    }) || mime == TEXT_MIMES[2]
}

/// The most bytes of `mime` read: an image is a file, a list of files a
/// list, and the rest a frame.
fn limit(mime: &str) -> usize {
    if mime.eq_ignore_ascii_case("image/png") {
        MAX_FILE_BYTES
    } else if is_list(mime) {
        MAX_LIST_BYTES
    } else {
        MAX_CLIPBOARD_BYTES
    }
}

/// Whether `mime` names a list of files, of either type.
fn is_list(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(URI_LIST) || mime == COPIED_FILES
}

/// The clipboard's content, or a drop's.
#[derive(Debug, Clone)]
pub(super) struct Clip {
    pub(super) kind: ClipKind,
    pub(super) data: Arc<[u8]>,
}

impl Clip {
    /// `data` as `mime` names it: `None` for a type the clipboard doesn't
    /// hold, more than it holds of it, a list of files
    /// [`file_uri::too_long`], or a list of files cut or copied that
    /// [`file_uri::read_copied_files`] refuses.
    pub(super) fn new(mime: &str, data: &[u8]) -> Option<Self> {
        if data.len() > limit(mime) || (is_list(mime) && file_uri::too_long(data)) {
            return None;
        }
        let (kind, data) = if is_text(mime) {
            (ClipKind::Text, Arc::from(data))
        } else if mime.eq_ignore_ascii_case("image/png") {
            (ClipKind::Png, Arc::from(data))
        } else if mime.eq_ignore_ascii_case(URI_LIST) {
            (ClipKind::Files { cut: false }, Arc::from(data))
        } else if mime == COPIED_FILES {
            let (cut, paths) = file_uri::read_copied_files(data)?;
            (
                ClipKind::Files { cut },
                Arc::from(file_uri::uri_list(paths)),
            )
        } else {
            return None;
        };
        Some(Self { kind, data })
    }

    /// `text`, as the clipboard holds it.
    pub(super) fn text(text: &[u8]) -> Self {
        Self {
            kind: ClipKind::Text,
            data: Arc::from(text),
        }
    }

    /// Files, `cut` or copied, as the clipboard holds them.
    pub(super) fn files<P: AsRef<Path>>(cut: bool, paths: impl IntoIterator<Item = P>) -> Self {
        Self {
            kind: ClipKind::Files { cut },
            data: Arc::from(file_uri::uri_list(paths)),
        }
    }

    /// The files it holds, and whether they were cut; `None` when it holds
    /// no files.
    pub(super) fn paths(&self) -> Option<(bool, Vec<PathBuf>)> {
        match self.kind {
            ClipKind::Files { cut } => Some((cut, file_uri::paths(&self.data))),
            ClipKind::Text | ClipKind::Png => None,
        }
    }

    /// What an app pasting it as `mime`, one of its types, is handed.
    fn bytes(&self, mime: &str) -> Arc<[u8]> {
        match self.kind {
            ClipKind::Files { cut } if mime == COPIED_FILES => {
                Arc::from(file_uri::copied_files(cut, file_uri::paths(&self.data)))
            }
            _ => Arc::clone(&self.data),
        }
    }
}

/// What an app's data source offers: the types it can be read as and,
/// dragged, the actions it allows.
#[derive(Debug)]
pub(super) struct SourceOffer {
    mimes: Vec<String>,
    actions: DndAction,
}

/// The types and actions `source` offers.
fn source_offer(source: &WlDataSource) -> (Vec<String>, DndAction) {
    source.data::<Mutex<SourceOffer>>().map_or_else(
        || (Vec::new(), DndAction::empty()),
        |offer| {
            let offer = offer.lock().unwrap_or_else(PoisonError::into_inner);
            (offer.mimes.clone(), offer.actions)
        },
    )
}

/// An app's drag of files, from the press it started on until it is let
/// go and, once dropped, until it lands.
#[derive(Debug)]
pub(super) struct AppDrag {
    source: WlDataSource,
    /// The app it is offered to, under the pointer.
    over: Option<DragOver>,
    phase: DragPhase,
}

/// Where an app's drag is.
#[derive(Debug)]
enum DragPhase {
    /// The button is held: the drag follows the pointer.
    Held,
    /// Dropped on the app it is offered to, which has until `by` to finish
    /// reading it.
    Dropped { by: Instant },
    /// Dropped on the desktop at `at`, onto `target`, to be moved when
    /// `moved`, else copied: its files are read until `by`.
    Reading {
        stream: UnixStream,
        data: Vec<u8>,
        at: (i32, i32),
        target: DesktopDrop,
        moved: bool,
        by: Instant,
    },
}

/// An app's drag offered to the app under the pointer.
#[derive(Debug)]
struct DragOver {
    device: WlDataDevice,
    offer: WlDataOffer,
    surface: WlSurface,
    /// Whether it took one of the drag's types.
    accepted: bool,
    /// The action both apps agreed on, none until they do.
    action: DndAction,
}

/// Files an app dragged onto the desktop: where they were let go, what
/// was there, the files, whether they move or are copied, and the
/// dragging app's source, which hears how the drop went once it is done
/// ([`DesktopFiles::answer`]).
#[derive(Debug)]
pub(super) struct DesktopFiles {
    pub(super) at: (i32, i32),
    pub(super) target: DesktopDrop,
    pub(super) paths: Vec<PathBuf>,
    pub(super) moved: bool,
    source: WlDataSource,
}

impl DesktopFiles {
    /// Tells the dragging app, if it is still there, how its drop went:
    /// finished when all of it `landed`, else cancelled, so that a source
    /// told to move never deletes what didn't land.
    pub(super) fn answer(&self, landed: bool) {
        if !self.source.is_alive() {
            return;
        }
        if !landed {
            self.source.cancelled();
        } else if self.source.version() >= 3 {
            self.source.dnd_finished();
        }
    }
}

/// The action a drag takes, from what its source allows and what the app
/// it is over takes and prefers: the preferred if both allow it, else a
/// move, else a copy; none when they share neither.
fn agree(source: DndAction, target: DndAction, preferred: DndAction) -> DndAction {
    let shared = source & target;
    [preferred, DndAction::Move, DndAction::Copy]
        .into_iter()
        .find(|action| action.bits().is_power_of_two() && shared.contains(*action))
        .unwrap_or(DndAction::empty())
}

/// Asks `source` for its files, as a `text/uri-list`: the stream they come
/// on, `None` when it has no such list or no stream opens.
fn desktop_read(source: &WlDataSource) -> Option<UnixStream> {
    let (mimes, _) = source_offer(source);
    if !mimes.iter().any(|mime| mime == URI_LIST) {
        return None;
    }
    let (ours, theirs) = UnixStream::pair().ok()?;
    ours.set_nonblocking(true).ok()?;
    source.send(URI_LIST.to_owned(), theirs.as_fd());
    Some(ours)
}

/// A viewer's drop on its way into an app.
#[derive(Debug)]
pub(super) struct DropOffer {
    device: WlDataDevice,
    offer: WlDataOffer,
    /// Whether the app was told it dropped.
    dropped: bool,
    /// When it drops without the app's answer or, once dropped, when the
    /// drag leaves without the app finishing.
    deadline: Instant,
}

impl DropOffer {
    /// Drops the offer on the app, to `action`, and waits for it to finish.
    fn release(&mut self, action: DndAction) {
        if self.offer.version() >= 3 {
            self.offer.action(action);
        }
        self.device.drop();
        self.dropped = true;
        self.deadline = Instant::now() + DROP_FINISH_TIMEOUT;
    }
}

pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, WlDataDeviceManager, ()>(3, ());
}

impl State {
    /// Makes `clip` the clipboard and offers it to the focused app. What an
    /// app copied also goes to the host.
    pub(super) fn set_clipboard(&mut self, clip: Clip, from_app: bool) {
        if !from_app {
            // Newer than any app's copy: one still being read never lands.
            self.clipboard_reads.clear();
            if let Some(source) = self.selection.take() {
                source.cancelled();
            }
        }
        if from_app {
            self.send_clipboard(&clip);
        }
        self.clipboard = Some(clip);
        self.clipboard_changed();
    }

    /// Puts what the shell copied on the clipboard: newer than any app's
    /// copy, offered to the focused app and sent to the host, as an app's
    /// copy is.
    pub(super) fn copy(&mut self, clip: Clip) {
        self.send_clipboard(&clip);
        self.set_clipboard(clip, false);
    }

    /// Empties the clipboard, as files cut and pasted leave it: the app
    /// that copied hears its copy is gone, and the focused app is offered
    /// nothing.
    pub(super) fn clear_clipboard(&mut self) {
        self.clipboard_reads.clear();
        if let Some(source) = self.selection.take() {
            source.cancelled();
        }
        self.clipboard = None;
        self.clipboard_changed();
    }

    /// Offers the clipboard as it is now to the focused app, and tells the
    /// desktop what files it holds.
    fn clipboard_changed(&mut self) {
        match self.clipboard.as_ref().and_then(Clip::paths) {
            Some((cut, paths)) => self.wm.set_clipboard_files(&paths, cut),
            None => self.wm.set_clipboard_files(&[], false),
        }
        self.wm_has_damage = true;
        self.offer_selection();
    }

    /// Sends the host what the clipboard holds now.
    fn send_clipboard(&mut self, clip: &Clip) {
        self.outbox
            .push(GuestMessage::Stream(StreamFrame::Clipboard {
                mime: clip.kind.mimes()[0].to_owned(),
                data: clip.data.to_vec(),
            }));
    }

    /// Offers the clipboard, or nothing when it is empty, to the focused
    /// app's data devices.
    pub(super) fn offer_selection(&mut self) {
        let Some(focus) = self.keyboard.focus.clone() else {
            return;
        };
        let Some(client) = focus.client() else {
            return;
        };
        for device in &self.data_devices {
            if !device.id().same_client_as(&focus.id()) {
                continue;
            }
            let Some(clip) = self.clipboard.clone() else {
                device.selection(None);
                continue;
            };
            let Ok(offer) = client.create_resource::<WlDataOffer, _, Self>(
                &self.dh,
                device.version(),
                clip.clone(),
            ) else {
                continue;
            };
            device.data_offer(&offer);
            for mime in clip.kind.mimes() {
                offer.offer((*mime).to_owned());
            }
            device.selection(Some(&offer));
        }
    }

    /// Reads copies from apps and writes them to pasting ones, as far as
    /// their sockets take it without blocking.
    pub(super) fn pump_clipboard(&mut self) {
        let mut finished = None;
        let mut too_many = false;
        self.clipboard_reads.retain_mut(|read| {
            let mut chunk = [0; 16 * 1024];
            loop {
                match read.stream.read(&mut chunk) {
                    Ok(0) => {
                        finished = Clip::new(read.mime, &read.data);
                        if finished.is_none() {
                            too_many = is_list(read.mime) && file_uri::too_long(&read.data);
                            tracing::warn!("a copy the clipboard can't hold; ignored");
                        }
                        return false;
                    }
                    Ok(count) => {
                        if read.data.len() + count > limit(read.mime) {
                            too_many = is_list(read.mime);
                            tracing::warn!("a copy is over the clipboard's limit; ignored");
                            return false;
                        }
                        read.data.extend_from_slice(&chunk[..count]);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return false,
                }
            }
        });
        if let Some(clip) = finished {
            self.set_clipboard(clip, true);
        }
        // Files too many to take are copied nowhere, and the clipboard
        // holds nothing older to paste in their place.
        if too_many {
            self.clear_clipboard();
            let text = format!("Couldn't copy: {}", file_uri::TOO_MANY);
            self.wm.show_toast(ToastKind::Failed, text, Instant::now());
        }
        // A paste the app stopped reading is given up on at its deadline.
        let now = Instant::now();
        self.clipboard_writes.retain_mut(|write| {
            now < write.deadline && !write_some(&mut write.file, &write.data, &mut write.written)
        });
    }

    /// When the next waiting paste is given up on, if any waits.
    pub(super) fn clipboard_deadline(&self) -> Option<Instant> {
        self.clipboard_writes
            .iter()
            .map(|write| write.deadline)
            .min()
    }

    fn read_selection(&mut self, source: &WlDataSource) {
        // Only the newest copy counts, even one the clipboard can't hold.
        self.clipboard_reads.clear();
        let (mimes, _) = source_offer(source);
        let Some(mime) = READ_MIMES
            .into_iter()
            .find(|wanted| mimes.iter().any(|offered| offered == wanted))
        else {
            return;
        };
        let Ok((ours, theirs)) = UnixStream::pair() else {
            return;
        };
        if ours.set_nonblocking(true).is_err() {
            return;
        }
        source.send(mime.to_owned(), theirs.as_fd());
        self.clipboard_reads.push(ClipboardRead {
            stream: ours,
            mime,
            data: Vec::new(),
        });
    }

    /// Drags `uri_list` onto the app under screen point `x`, `y` and drops
    /// it there once the app answers, or after [`DROP_ACCEPT_TIMEOUT`].
    /// Ends the drag before. `false` when no app that takes drops is there.
    pub(super) fn drop_uris(&mut self, x: i32, y: i32, uri_list: Arc<[u8]>) -> bool {
        self.end_drop();
        let view = self.surface_view();
        let Some((window, cx, cy)) = self
            .wm
            .client_at_with(x, y, &|w, cx, cy| view.accepts_window_input(w, cx, cy))
        else {
            return false;
        };
        let Some((surface, sx, sy)) = self.surface_at(window, cx, cy) else {
            return false;
        };
        let (Some(client), Some(device)) = (
            surface.client(),
            self.data_devices
                .iter()
                .find(|device| device.id().same_client_as(&surface.id()))
                .cloned(),
        ) else {
            return false;
        };
        let clip = Clip {
            kind: ClipKind::Files { cut: false },
            data: uri_list,
        };
        let Ok(offer) =
            client.create_resource::<WlDataOffer, _, Self>(&self.dh, device.version(), clip)
        else {
            return false;
        };
        device.data_offer(&offer);
        offer.offer(URI_LIST.to_owned());
        if offer.version() >= 3 {
            offer.source_actions(DndAction::Copy | DndAction::Move);
        }
        let serial = self.next_serial();
        device.enter(serial, &surface, sx, sy, Some(&offer));
        self.drop = Some(DropOffer {
            device,
            offer,
            dropped: false,
            deadline: Instant::now() + DROP_ACCEPT_TIMEOUT,
        });
        true
    }

    /// When the drag waits on its app no longer, if one runs.
    pub(super) fn drop_deadline(&self) -> Option<Instant> {
        self.drop.as_ref().map(|drop| drop.deadline)
    }

    /// Drops, or ends, a drag whose app took longer than it may to answer.
    pub(super) fn pump_drop(&mut self, now: Instant) {
        match &mut self.drop {
            Some(drop) if drop.deadline <= now && !drop.dropped => drop.release(DndAction::Copy),
            Some(drop) if drop.deadline <= now => self.end_drop(),
            _ => {}
        }
    }

    /// Ends the drag, if one runs: its app sees it leave.
    fn end_drop(&mut self) {
        if let Some(drop) = self.drop.take()
            && drop.device.is_alive()
        {
            drop.device.leave();
        }
    }

    /// Whether `offer` is the running drag's.
    fn is_drop(&self, offer: &WlDataOffer) -> bool {
        self.drop.as_ref().is_some_and(|drop| drop.offer == *offer)
    }

    /// Starts an app's drag of `source`, which takes the held pointer: the
    /// app it started in hears the pointer leave, no app hears the press
    /// end, and the shell no longer waits on its release for the app.
    fn start_drag(&mut self, source: WlDataSource) {
        self.take_pointer_grab();
        self.wm.release_client_pointer();
        self.app_drag = Some(AppDrag {
            source,
            over: None,
            phase: DragPhase::Held,
        });
        self.drag_motion();
    }

    /// Takes `event` for the app's drag while its button is held, before
    /// the shell sees it: the pointer moves it, the button let go drops
    /// it and `Escape` cancels it; no other pointer input reaches the
    /// shell or the apps meanwhile. Other keys go on as ever, so a
    /// modifier let go mid-drag is let go in the app too. Whether it took
    /// it.
    pub(super) fn drag_input(&mut self, event: &InputEvent) -> bool {
        if !self
            .app_drag
            .as_ref()
            .is_some_and(|drag| matches!(drag.phase, DragPhase::Held))
        {
            return false;
        }
        match event {
            InputEvent::PointerMove { .. } => self.drag_motion(),
            InputEvent::PointerUp {
                button: MouseButton::Left,
                ..
            } => self.drag_release(),
            InputEvent::PointerDown { .. }
            | InputEvent::PointerUp { .. }
            | InputEvent::Wheel { .. } => {}
            InputEvent::KeyDown { code, .. } if code == "Escape" => self.cancel_drag(),
            InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. } => return false,
        }
        true
    }

    /// Offers the drag to the app under the pointer, which hears it move;
    /// the app it was over before hears it leave.
    fn drag_motion(&mut self) {
        let (x, y) = self.pointer.position;
        let view = self.surface_view();
        let under = self
            .wm
            .client_at_with(x, y, &|w, cx, cy| view.accepts_window_input(w, cx, cy))
            .and_then(|(window, cx, cy)| view.surface_at(window, cx, cy));
        let time = self.time();
        let Some(drag) = &self.app_drag else {
            return;
        };
        if let (Some(over), Some((surface, sx, sy))) = (&drag.over, &under)
            && over.surface == *surface
        {
            over.device.motion(time, *sx, *sy);
            return;
        }
        self.drag_leave();
        if let Some((surface, sx, sy)) = under {
            self.drag_enter(&surface, sx, sy);
        }
    }

    /// Offers the drag to `surface`'s app, at `sx`, `sy` on it, if it
    /// takes drags.
    fn drag_enter(&mut self, surface: &WlSurface, sx: f64, sy: f64) {
        let Some(source) = self.app_drag.as_ref().map(|drag| drag.source.clone()) else {
            return;
        };
        let (Some(client), Some(device)) = (
            surface.client(),
            self.data_devices
                .iter()
                .find(|device| device.id().same_client_as(&surface.id()))
                .cloned(),
        ) else {
            return;
        };
        let Ok(offer) = client.create_resource::<WlDataOffer, _, Self>(
            &self.dh,
            device.version(),
            source.clone(),
        ) else {
            return;
        };
        device.data_offer(&offer);
        let (mimes, actions) = source_offer(&source);
        for mime in mimes {
            offer.offer(mime);
        }
        if offer.version() >= 3 {
            offer.source_actions(actions);
        }
        let serial = self.next_serial();
        device.enter(serial, surface, sx, sy, Some(&offer));
        if let Some(drag) = &mut self.app_drag {
            drag.over = Some(DragOver {
                device,
                offer,
                surface: surface.clone(),
                accepted: false,
                action: DndAction::empty(),
            });
        }
    }

    /// The surface a drag whose button is held is offered to, if it is.
    pub(super) fn held_drag_over(&self) -> Option<&WlSurface> {
        let drag = self.app_drag.as_ref()?;
        if !matches!(drag.phase, DragPhase::Held) {
            return None;
        }
        drag.over.as_ref().map(|over| &over.surface)
    }

    /// Cancels a drag whose button is held, as whoever drives next never
    /// held it.
    pub(super) fn cancel_held_drag(&mut self) {
        if self
            .app_drag
            .as_ref()
            .is_some_and(|drag| matches!(drag.phase, DragPhase::Held))
        {
            self.cancel_drag();
        }
    }

    /// The app the drag was offered to hears it leave, and the dragging
    /// app that nothing takes it now.
    pub(super) fn drag_leave(&mut self) {
        let Some(drag) = &mut self.app_drag else {
            return;
        };
        let Some(over) = drag.over.take() else {
            return;
        };
        if over.device.is_alive() {
            over.device.leave();
        }
        drag.source.target(None);
    }

    /// Lets go of the drag: an app under the pointer that took it gets it,
    /// the desktop reads its files, and anywhere else it is cancelled. The
    /// desktop moves the files when the dragging app allows a move, else
    /// copies them, as a source of version 1 or 2, which names no actions,
    /// is copied from; only a move goes to the Trash.
    fn drag_release(&mut self) {
        let (x, y) = self.pointer.position;
        let target = self.wm.desktop_drop_target(x, y);
        let Some(drag) = &mut self.app_drag else {
            return;
        };
        let by = Instant::now() + DROP_FINISH_TIMEOUT;
        let (_, allowed) = source_offer(&drag.source);
        let moved = drag.source.version() >= 3 && allowed.contains(DndAction::Move);
        let phase = match (&drag.over, target) {
            (Some(over), _)
                if over.accepted && (over.offer.version() < 3 || !over.action.is_empty()) =>
            {
                over.device.drop();
                Some(DragPhase::Dropped { by })
            }
            (None, Some(target)) if moved || target != DesktopDrop::Trash => {
                desktop_read(&drag.source).map(|stream| DragPhase::Reading {
                    stream,
                    data: Vec::new(),
                    at: (x, y),
                    target,
                    moved,
                    by,
                })
            }
            _ => None,
        };
        let Some(phase) = phase else {
            return self.cancel_drag();
        };
        if drag.source.version() >= 3 {
            if matches!(phase, DragPhase::Reading { .. }) {
                drag.source.action(if moved {
                    DndAction::Move
                } else {
                    DndAction::Copy
                });
            }
            drag.source.dnd_drop_performed();
        }
        drag.phase = phase;
    }

    /// Ends the drag undone: the app it was over hears it leave and the
    /// dragging app that it was cancelled.
    fn cancel_drag(&mut self) {
        self.drag_leave();
        if let Some(drag) = self.app_drag.take()
            && drag.source.is_alive()
        {
            drag.source.cancelled();
        }
    }

    /// Ends the drag of files too many to take at `now`, saying so in a
    /// toast.
    fn refuse_drag(&mut self, now: Instant) {
        self.cancel_drag();
        let text = format!("Couldn't drop: {}", file_uri::TOO_MANY);
        self.wm.show_toast(ToastKind::Failed, text, now);
    }

    /// Ends the drag landed: the dragging app hears it finished.
    fn finish_drag(&mut self) {
        if let Some(drag) = self.app_drag.take()
            && drag.source.is_alive()
            && drag.source.version() >= 3
        {
            drag.source.dnd_finished();
        }
    }

    /// The drag's files being read for the desktop, if they are.
    pub(super) fn drag_stream(&self) -> Option<&UnixStream> {
        match &self.app_drag.as_ref()?.phase {
            DragPhase::Reading { stream, .. } => Some(stream),
            DragPhase::Held | DragPhase::Dropped { .. } => None,
        }
    }

    /// When the dropped drag stops waiting, if one waits.
    pub(super) fn drag_deadline(&self) -> Option<Instant> {
        match self.app_drag.as_ref()?.phase {
            DragPhase::Dropped { by } | DragPhase::Reading { by, .. } => Some(by),
            DragPhase::Held => None,
        }
    }

    /// Reads the files dragged onto the desktop as far as the dragging app
    /// wrote them, and gives up on a drop past its deadline. Returns the
    /// files once all are read, the drag over: the dragging app hears how
    /// it went once they are put there ([`DesktopFiles::answer`]). A list
    /// that names no local file is cancelled here.
    pub(super) fn pump_drag(&mut self, now: Instant) -> Option<DesktopFiles> {
        let drag = self.app_drag.as_mut()?;
        let (stream, data, at, target, moved, by) = match &mut drag.phase {
            DragPhase::Held => return None,
            DragPhase::Dropped { by } => {
                if *by <= now {
                    self.cancel_drag();
                }
                return None;
            }
            DragPhase::Reading {
                stream,
                data,
                at,
                target,
                moved,
                by,
            } => (stream, data, *at, target, *moved, *by),
        };
        let mut chunk = [0; 16 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) if data.len() + count <= MAX_LIST_BYTES => {
                    data.extend_from_slice(&chunk[..count]);
                }
                // Too long: the drop doesn't land, and says why.
                Ok(_) => {
                    self.refuse_drag(now);
                    return None;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && now < by => {
                    return None;
                }
                // Broken off or too slow: the drop doesn't land.
                _ => {
                    self.cancel_drag();
                    return None;
                }
            }
        }
        if file_uri::too_long(data) {
            self.refuse_drag(now);
            return None;
        }
        let paths = file_uri::paths(data);
        if paths.is_empty() {
            self.cancel_drag();
            return None;
        }
        let target = target.clone();
        let drag = self.app_drag.take()?;
        Some(DesktopFiles {
            at,
            target,
            paths,
            moved,
            source: drag.source,
        })
    }
}

impl GlobalDispatch<WlDataDeviceManager, ()> for State {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlDataDeviceManager>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WlDataDeviceManager,
        request: wl_data_device_manager::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device_manager::Request::CreateDataSource { id } => {
                data_init.init(
                    id,
                    Mutex::new(SourceOffer {
                        mimes: Vec::new(),
                        actions: DndAction::empty(),
                    }),
                );
            }
            wl_data_device_manager::Request::GetDataDevice { id, .. } => {
                let device = data_init.init(id, ());
                state.data_devices.push(device);
                state.offer_selection();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &WlDataDevice,
        request: wl_data_device::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device::Request::SetSelection { source, serial } => {
                if !state.may_set_selection(client, serial) {
                    tracing::debug!("an app copied without focus or input; ignored");
                    if let Some(source) = source
                        && state.selection.as_ref() != Some(&source)
                    {
                        source.cancelled();
                    }
                    return;
                }
                let Some(source) = source else {
                    state.clear_clipboard();
                    return;
                };
                if let Some(old) = state.selection.replace(source.clone())
                    && old != source
                {
                    old.cancelled();
                }
                state.read_selection(&source);
            }
            // A drag with no source stays within its app.
            wl_data_device::Request::StartDrag {
                source: Some(source),
                origin,
                serial,
                ..
            } => {
                if state.may_start_drag(client, &origin, serial) {
                    state.start_drag(source);
                } else {
                    tracing::debug!("an app dragged without holding the pointer; refused");
                    source.cancelled();
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlDataDevice, _data: &()) {
        state.data_devices.retain(|device| device != resource);
    }
}

impl Dispatch<WlDataSource, Mutex<SourceOffer>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlDataSource,
        request: wl_data_source::Request,
        data: &Mutex<SourceOffer>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut offer = data.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            wl_data_source::Request::Offer { mime_type } => {
                if offer.mimes.len() < MAX_SOURCE_MIMES {
                    offer.mimes.push(mime_type);
                }
            }
            wl_data_source::Request::SetActions {
                dnd_actions: WEnum::Value(actions),
            } => offer.actions = actions,
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &WlDataSource,
        _data: &Mutex<SourceOffer>,
    ) {
        if state.selection.as_ref() == Some(resource) {
            state.selection = None;
        }
        // The dragging app let go of its drag, or went away: it ends.
        if state
            .app_drag
            .as_ref()
            .is_some_and(|drag| drag.source == *resource)
        {
            state.drag_leave();
            state.app_drag = None;
        }
    }
}

impl Dispatch<WlDataOffer, Clip> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WlDataOffer,
        request: wl_data_offer::Request,
        clip: &Clip,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // The app takes the drop: it lands now, to copy, when the
            // offer is too old to agree on an action; a newer one waits for
            // the app's actions.
            wl_data_offer::Request::Accept {
                mime_type: Some(_), ..
            } if resource.version() < 3 => {
                if let Some(drop) = state.drop.as_mut().filter(|drop| drop.offer == *resource)
                    && !drop.dropped
                {
                    drop.release(DndAction::Copy);
                }
            }
            // The app says what it does with the drop: it lands now, moved
            // when the app prefers that or only moves, else copied.
            wl_data_offer::Request::SetActions {
                dnd_actions: WEnum::Value(actions),
                preferred_action,
            } if actions.intersects(DndAction::Copy | DndAction::Move) => {
                let moves = actions.contains(DndAction::Move)
                    && (!actions.contains(DndAction::Copy)
                        || preferred_action == WEnum::Value(DndAction::Move));
                let action = if moves {
                    DndAction::Move
                } else {
                    DndAction::Copy
                };
                if let Some(drop) = state.drop.as_mut().filter(|drop| drop.offer == *resource)
                    && !drop.dropped
                {
                    drop.release(action);
                }
            }
            wl_data_offer::Request::Finish => {
                if state.is_drop(resource) {
                    state.end_drop();
                }
            }
            wl_data_offer::Request::Receive { mime_type, fd } => {
                if !clip.kind.mimes().contains(&mime_type.as_str()) {
                    return;
                }
                if rustix::io::ioctl_fionbio(&fd, true).is_err() {
                    return;
                }
                // Each paste holds a descriptor: past the limit, the oldest goes.
                if state.clipboard_writes.len() >= MAX_CLIPBOARD_WRITES {
                    state.clipboard_writes.remove(0);
                }
                state.clipboard_writes.push(ClipboardWrite {
                    file: File::from(fd),
                    data: clip.bytes(&mime_type),
                    written: 0,
                    deadline: Instant::now() + CLIPBOARD_WRITE_TIMEOUT,
                });
                state.pump_clipboard();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlDataOffer, _data: &Clip) {
        if state.is_drop(resource) {
            state.end_drop();
        }
    }
}

/// An offer of an app's drag to the app under the pointer: its answers
/// and reads go to the dragging app's source, while it is the drag's.
impl Dispatch<WlDataOffer, WlDataSource> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WlDataOffer,
        request: wl_data_offer::Request,
        source: &WlDataSource,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(drag) = state.app_drag.as_mut() else {
            return;
        };
        let Some(over) = drag.over.as_mut().filter(|over| over.offer == *resource) else {
            return;
        };
        let held = matches!(drag.phase, DragPhase::Held);
        match request {
            wl_data_offer::Request::Accept { mime_type, .. } if held => {
                over.accepted = mime_type.is_some();
                source.target(mime_type);
            }
            wl_data_offer::Request::SetActions {
                dnd_actions: WEnum::Value(actions),
                preferred_action: WEnum::Value(preferred),
            } if held => {
                let (_, allowed) = source_offer(source);
                over.action = agree(allowed, actions, preferred);
                resource.action(over.action);
                if source.version() >= 3 {
                    source.action(over.action);
                }
            }
            wl_data_offer::Request::Receive { mime_type, fd } => {
                let (mimes, _) = source_offer(source);
                if mimes.contains(&mime_type) {
                    source.send(mime_type, fd.as_fd());
                }
            }
            wl_data_offer::Request::Finish if !held => state.finish_drag(),
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &WlDataOffer,
        _data: &WlDataSource,
    ) {
        let Some(drag) = state.app_drag.as_mut() else {
            return;
        };
        let Some(over) = drag.over.as_mut().filter(|over| over.offer == *resource) else {
            return;
        };
        // Gone while held, the app under the pointer takes nothing until
        // the drag leaves it. Gone once dropped without finishing, it is
        // done with it: an offer of version 3 or later had to finish, so
        // what it dropped never landed and the dragging app keeps its
        // data; an older one never finishes.
        if matches!(drag.phase, DragPhase::Held) {
            over.accepted = false;
            drag.source.target(None);
        } else if resource.version() >= 3 {
            drag.over = None;
            state.cancel_drag();
        } else {
            state.finish_drag();
        }
    }
}
