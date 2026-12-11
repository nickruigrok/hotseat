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
//! `text/uri-list` for copying, and the drop follows its answer, or a short
//! wait for apps that take drops without one. Only one such drag runs at a
//! time; a new one ends the last.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hotseat_proto::{GuestMessage, MAX_FILE_BYTES, MAX_PAYLOAD_LEN, StreamFrame};
use wayland_server::backend::ClientId;
use wayland_server::protocol::wl_data_device::{self, WlDataDevice};
use wayland_server::protocol::wl_data_device_manager::{self, DndAction, WlDataDeviceManager};
use wayland_server::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_server::protocol::wl_data_source::{self, WlDataSource};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use super::{
    CLIPBOARD_WRITE_TIMEOUT, ClipboardRead, ClipboardWrite, MAX_CLIPBOARD_WRITES, State, write_some,
};

/// The text types the clipboard offers and reads, most preferred first.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// The longest clipboard text or file list: what fits a stream frame with
/// its type.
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
    UriList,
}

impl ClipKind {
    /// Most preferred first: an app's copy is read as the first kind it
    /// offers.
    const ALL: [Self; 3] = [Self::Text, Self::Png, Self::UriList];

    /// The types it is offered as, the stream's first.
    const fn mimes(self) -> &'static [&'static str] {
        match self {
            Self::Text => &TEXT_MIMES,
            Self::Png => &["image/png"],
            Self::UriList => &["text/uri-list"],
        }
    }

    /// The kind a stream frame's type names: any `text/plain`, whatever
    /// its case and parameters, is text.
    fn of_mime(mime: &str) -> Option<Self> {
        let is_plain = mime.get(.."text/plain".len()).is_some_and(|start| {
            start.eq_ignore_ascii_case("text/plain")
                && mime["text/plain".len()..]
                    .chars()
                    .next()
                    .is_none_or(|ch| ch == ';' || ch.is_ascii_whitespace())
        });
        if is_plain {
            Some(Self::Text)
        } else if mime.eq_ignore_ascii_case("image/png") {
            Some(Self::Png)
        } else if mime.eq_ignore_ascii_case("text/uri-list") {
            Some(Self::UriList)
        } else {
            None
        }
    }

    /// The most bytes it holds: an image is a file, the rest a frame.
    const fn limit(self) -> usize {
        match self {
            Self::Png => MAX_FILE_BYTES,
            Self::Text | Self::UriList => MAX_CLIPBOARD_BYTES,
        }
    }
}

/// The clipboard's content, or a drop's.
#[derive(Debug, Clone)]
pub(super) struct Clip {
    pub(super) kind: ClipKind,
    pub(super) data: Arc<[u8]>,
}

impl Clip {
    /// `data` as `mime` names it: `None` for a type the clipboard doesn't
    /// hold, or more than its kind holds.
    pub(super) fn new(mime: &str, data: &[u8]) -> Option<Self> {
        let kind = ClipKind::of_mime(mime)?;
        (data.len() <= kind.limit()).then(|| Self {
            kind,
            data: Arc::from(data),
        })
    }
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
    /// Drops the offer on the app, to copy, and waits for it to finish.
    fn release(&mut self) {
        if self.offer.version() >= 3 {
            self.offer.action(DndAction::Copy);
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
        self.offer_selection();
    }

    /// Puts `text` the shell copied on the clipboard: newer than any
    /// app's copy, offered to the focused app and sent to the host, as an
    /// app's copy is.
    pub(super) fn copy_text(&mut self, text: &str) {
        let clip = Clip {
            kind: ClipKind::Text,
            data: Arc::from(text.as_bytes()),
        };
        self.send_clipboard(&clip);
        self.set_clipboard(clip, false);
    }

    /// Sends the host what the clipboard holds now.
    fn send_clipboard(&mut self, clip: &Clip) {
        self.outbox
            .push(GuestMessage::Stream(StreamFrame::Clipboard {
                mime: clip.kind.mimes()[0].to_owned(),
                data: clip.data.to_vec(),
            }));
    }

    /// Offers the clipboard to the focused app's data devices.
    pub(super) fn offer_selection(&mut self) {
        let (Some(clip), Some(focus)) = (self.clipboard.clone(), self.keyboard.focus.clone())
        else {
            return;
        };
        let Some(client) = focus.client() else {
            return;
        };
        for device in &self.data_devices {
            if !device.id().same_client_as(&focus.id()) {
                continue;
            }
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
        self.clipboard_reads.retain_mut(|read| {
            let mut chunk = [0; 16 * 1024];
            loop {
                match read.stream.read(&mut chunk) {
                    Ok(0) => {
                        finished = Some(Clip {
                            kind: read.kind,
                            data: Arc::from(std::mem::take(&mut read.data)),
                        });
                        return false;
                    }
                    Ok(count) => {
                        if read.data.len() + count > read.kind.limit() {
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
        let mimes = source
            .data::<Mutex<Vec<String>>>()
            .map(|mimes| mimes.lock().unwrap_or_else(PoisonError::into_inner).clone())
            .unwrap_or_default();
        let Some((kind, mime)) = ClipKind::ALL.into_iter().find_map(|kind| {
            kind.mimes()
                .iter()
                .find(|wanted| mimes.iter().any(|offered| offered == *wanted))
                .map(|mime| (kind, *mime))
        }) else {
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
            kind,
            data: Vec::new(),
        });
    }

    /// Drags `uri_list` onto the app under screen point `x`, `y` and drops
    /// it there once the app answers, or after [`DROP_ACCEPT_TIMEOUT`].
    /// Ends the drag before. `false` when no app that takes drops is there.
    pub(super) fn drop_uris(&mut self, x: i32, y: i32, uri_list: Arc<[u8]>) -> bool {
        self.end_drop();
        let Some((window, cx, cy)) = self.wm.client_at(x, y) else {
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
            kind: ClipKind::UriList,
            data: uri_list,
        };
        let Ok(offer) =
            client.create_resource::<WlDataOffer, _, Self>(&self.dh, device.version(), clip)
        else {
            return false;
        };
        device.data_offer(&offer);
        for mime in ClipKind::UriList.mimes() {
            offer.offer((*mime).to_owned());
        }
        if offer.version() >= 3 {
            offer.source_actions(DndAction::Copy);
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
            Some(drop) if drop.deadline <= now && !drop.dropped => drop.release(),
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
                data_init.init(id, Mutex::new(Vec::<String>::new()));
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
                    state.clipboard_reads.clear();
                    if let Some(old) = state.selection.take() {
                        old.cancelled();
                    }
                    return;
                };
                if let Some(old) = state.selection.replace(source.clone())
                    && old != source
                {
                    old.cancelled();
                }
                state.read_selection(&source);
            }
            // Drag and drop between apps isn't supported: the drag ends at
            // once.
            wl_data_device::Request::StartDrag {
                source: Some(source),
                ..
            } => source.cancelled(),
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &WlDataDevice, _data: &()) {
        state.data_devices.retain(|device| device != resource);
    }
}

impl Dispatch<WlDataSource, Mutex<Vec<String>>> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlDataSource,
        request: wl_data_source::Request,
        data: &Mutex<Vec<String>>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_source::Request::Offer { mime_type } = request {
            let mut mimes = data.lock().unwrap_or_else(PoisonError::into_inner);
            if mimes.len() < MAX_SOURCE_MIMES {
                mimes.push(mime_type);
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        resource: &WlDataSource,
        _data: &Mutex<Vec<String>>,
    ) {
        if state.selection.as_ref() == Some(resource) {
            state.selection = None;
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
            // The app takes the drop: it lands now.
            wl_data_offer::Request::Accept {
                mime_type: Some(_), ..
            } => {
                if let Some(drop) = state.drop.as_mut().filter(|drop| drop.offer == *resource)
                    && !drop.dropped
                {
                    drop.release();
                }
            }
            wl_data_offer::Request::SetActions {
                dnd_actions: WEnum::Value(actions),
                ..
            } if actions.contains(DndAction::Copy) => {
                if let Some(drop) = state.drop.as_mut().filter(|drop| drop.offer == *resource)
                    && !drop.dropped
                {
                    drop.release();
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
                    data: Arc::clone(&clip.data),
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
