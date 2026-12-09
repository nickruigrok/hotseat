//! The clipboard: `wl_data_device_manager` and its devices, sources and
//! offers, for plain text.
//!
//! The compositor holds the clipboard itself. When an app copies, it reads
//! the text out right away and sends it to the host; when the focused app
//! pastes, it writes its copy. So the clipboard outlives the app that
//! copied, and the host and every app see the same text.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use hotseat_proto::{GuestMessage, MAX_PAYLOAD_LEN, StreamFrame};
use wayland_server::backend::ClientId;
use wayland_server::protocol::wl_data_device::{self, WlDataDevice};
use wayland_server::protocol::wl_data_device_manager::{self, WlDataDeviceManager};
use wayland_server::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_server::protocol::wl_data_source::{self, WlDataSource};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{
    CLIPBOARD_WRITE_TIMEOUT, ClipboardRead, ClipboardWrite, MAX_CLIPBOARD_WRITES, State, write_some,
};

/// The text types the clipboard offers and reads, most preferred first.
const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
/// The type of clipboard frames on the stream.
pub(super) const CLIPBOARD_MIME: &str = TEXT_MIMES[0];
/// The longest clipboard text: what fits a stream frame with its type.
const MAX_CLIPBOARD_BYTES: usize = MAX_PAYLOAD_LEN - 256;
/// The most types one source may offer.
const MAX_SOURCE_MIMES: usize = 64;

pub(super) fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<State, WlDataDeviceManager, ()>(3, ());
}

impl State {
    /// Makes `text` the clipboard and offers it to the focused app. Text an
    /// app copied also goes to the host.
    pub(super) fn set_clipboard(&mut self, text: Arc<[u8]>, from_app: bool) {
        if !from_app {
            // Newer than any app's copy: one still being read never lands.
            self.clipboard_reads.clear();
            if let Some(source) = self.selection.take() {
                source.cancelled();
            }
        }
        if from_app {
            self.outbox
                .push(GuestMessage::Stream(StreamFrame::Clipboard {
                    mime: CLIPBOARD_MIME.to_owned(),
                    data: text.to_vec(),
                }));
        }
        self.clipboard = Some(text);
        self.offer_selection();
    }

    /// Offers the clipboard to the focused app's data devices.
    pub(super) fn offer_selection(&mut self) {
        let (Some(text), Some(focus)) = (self.clipboard.clone(), self.keyboard.focus.clone())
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
                Arc::clone(&text),
            ) else {
                continue;
            };
            device.data_offer(&offer);
            for mime in TEXT_MIMES {
                offer.offer(mime.to_owned());
            }
            device.selection(Some(&offer));
        }
    }

    /// Reads copied text from apps and writes it to pasting ones, as far as
    /// their sockets take it without blocking.
    pub(super) fn pump_clipboard(&mut self) {
        let mut finished = None;
        self.clipboard_reads.retain_mut(|read| {
            let mut chunk = [0; 16 * 1024];
            loop {
                match read.stream.read(&mut chunk) {
                    Ok(0) => {
                        finished = Some(std::mem::take(&mut read.data));
                        return false;
                    }
                    Ok(count) => {
                        if read.data.len() + count > MAX_CLIPBOARD_BYTES {
                            tracing::warn!("copied text is over the clipboard's limit; ignored");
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
        if let Some(text) = finished {
            self.set_clipboard(Arc::from(text), true);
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
        // Only the newest copy counts, even one without text.
        self.clipboard_reads.clear();
        let mimes = source
            .data::<Mutex<Vec<String>>>()
            .map(|mimes| mimes.lock().unwrap_or_else(PoisonError::into_inner).clone())
            .unwrap_or_default();
        let Some(mime) = TEXT_MIMES
            .iter()
            .find(|wanted| mimes.iter().any(|offered| offered == *wanted))
        else {
            return;
        };
        let Ok((ours, theirs)) = UnixStream::pair() else {
            return;
        };
        if ours.set_nonblocking(true).is_err() {
            return;
        }
        source.send((*mime).to_owned(), theirs.as_fd());
        self.clipboard_reads.push(ClipboardRead {
            stream: ours,
            data: Vec::new(),
        });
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

impl Dispatch<WlDataOffer, Arc<[u8]>> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WlDataOffer,
        request: wl_data_offer::Request,
        text: &Arc<[u8]>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_data_offer::Request::Receive { mime_type, fd } = request {
            if !TEXT_MIMES.contains(&mime_type.as_str()) {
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
                data: Arc::clone(text),
                written: 0,
                deadline: Instant::now() + CLIPBOARD_WRITE_TIMEOUT,
            });
            state.pump_clipboard();
        }
    }
}
