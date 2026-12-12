//! The Archive Extractor (`hotseat-guest extract <archive>`), which a
//! double-click on an archive runs: it extracts it beside itself
//! ([`archive::extract_with_progress`]) on a thread of its own, and tells
//! the desktop how that ended. An archive that takes longer than
//! [`SHOW_AFTER`] shows a small window meanwhile, with how much is read
//! and a button that cancels it; a quick one opens no window at all. The
//! thread wakes the waiting, and the window, through a pipe as it goes,
//! so both sleep while nothing happens.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use tiny_skia::Pixmap;

use crate::archive::{self, ExtractError, Progress};
use crate::damage::Rect;
use crate::files_app::{label, size_label};
use crate::shell_ipc::ShellRequest;
use crate::ui::draw::{CAPTION, LabelCache, STRONG};
use crate::ui::icons::AppIcon;
use crate::ui::pane;
use crate::ui::shell_link::ShellLink;
use crate::ui::targets::Targets;
use crate::ui::tokens::CONTROL_HEIGHT;
use crate::ui::widgets::{PROGRESS_HEIGHT, Ui, progress_phase};
use crate::ui::window::{self, AppView, PointerEvent, Request, read_wakes};
use crate::wayland::keys::{CONTROL, KEY_ESC, KEY_W};

/// The window's size when it opens.
pub const WINDOW_SIZE: (u32, u32) = (380, 128);
/// The window's app id, its desktop entry's.
pub const APP_ID: &str = crate::mime::ARCHIVE_EXTRACTOR;
/// How long extracting runs before its window shows: what ends sooner
/// only tells the desktop.
pub const SHOW_AFTER: Duration = Duration::from_millis(600);
/// The window's padding, the archive's icon and the gap beside it.
const PADDING: i32 = 20;
const ICON: i32 = 36;
const GAP: i32 = 12;
/// The gap between the icon's row and the progress bar under it.
const BAR_GAP: i32 = 18;
/// The narrowest Cancel button.
const MIN_BUTTON: i32 = 76;

/// The extracting thread, as the window sees it: what it tells, the pipe
/// it wakes the window through, which ends with it, and its flag to stop.
#[derive(Debug)]
struct Worker {
    wake: io::PipeReader,
    progress: Receiver<Progress>,
    cancel: Arc<AtomicBool>,
}

/// What the window's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Cancel,
}

/// Extracts the archive at `archive`, showing a window while it takes
/// long, and tells the desktop how it ended; cancelling tells nothing.
///
/// # Errors
///
/// Why it didn't extract ([`ExtractError`]), unless cancelled.
pub fn run(archive: &Path) -> Result<(), ExtractError> {
    let (wake, mut writer) = io::pipe()?;
    let (send, progress) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let thread = {
        let archive = archive.to_owned();
        let cancel = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("extract".to_owned())
            .spawn(move || {
                archive::extract_with_progress(&archive, &cancel, |progress| {
                    send.send(progress).ok();
                    writer.write_all(&[0]).ok();
                })
                // The pipe ending with the thread wakes whoever waits.
            })?
    };
    let mut worker = Worker {
        wake,
        progress,
        cancel,
    };
    let name = label(archive);
    if !wait(&mut worker.wake, Instant::now() + SHOW_AFTER) {
        show(&name, worker);
    }
    // With no window, or once it closed: the thread is done, or goes on
    // without one.
    let extracted = thread
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("extracting stopped unexpectedly").into()));
    let message = match &extracted {
        Ok(out) => format!("Extracted {}", label(out)),
        Err(ExtractError::Cancelled) => return Ok(()),
        Err(error) => format!("Couldn't extract {name}: {error}"),
    };
    // The desktop lists the folder again only once something is there.
    let refresh = extracted.is_ok();
    match ShellLink::connect() {
        Ok(mut link) => {
            if let Err(error) = link.request(&ShellRequest::Notify { message, refresh }) {
                tracing::debug!(%error, "the desktop wasn't told");
            }
        }
        Err(error) => tracing::debug!(%error, "no desktop to tell"),
    }
    extracted.map(drop)
}

/// Waits for the thread whose pipe is `wake` until `deadline`, sleeping
/// meanwhile; returns whether it ended.
fn wait(wake: &mut io::PipeReader, deadline: Instant) -> bool {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let timeout = Timespec {
            tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&*wake, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return false,
            Err(Errno::INTR) => {}
            Ok(_) => {
                if read_wakes(wake) {
                    return true;
                }
            }
            // The window waits on it as well.
            Err(_) => return false,
        }
    }
}

/// Shows the window over `worker` until it ends, or is cancelled and has
/// cleaned up.
fn show(name: &str, worker: Worker) {
    let progress = worker.progress.try_iter().last().unwrap_or_default();
    let shown = ShellLink::connect()
        .map_err(|error| error.to_string())
        .and_then(|link| {
            let view = Extractor::new(link, name.to_owned())
                .with_progress(progress)
                .watching(worker);
            window::run(view, WINDOW_SIZE).map_err(|error| error.to_string())
        });
    if let Err(error) = shown {
        tracing::warn!(%error, "extracting goes on without a window");
    }
}

/// The Archive Extractor's window.
#[derive(Debug)]
pub struct Extractor {
    link: ShellLink,
    /// The archive's name.
    name: String,
    progress: Progress,
    cancelling: bool,
    /// When the window opened, driving the bar while the size is unknown.
    since: Option<Instant>,
    worker: Option<Worker>,
    size: (i32, i32),
    targets: Targets<Action>,
    requests: VecDeque<Request>,
}

impl Extractor {
    /// The window of the archive named `name`, nothing read yet.
    #[must_use]
    pub fn new(link: ShellLink, name: String) -> Self {
        Self {
            link,
            name,
            progress: Progress::default(),
            cancelling: false,
            since: None,
            worker: None,
            size: (1, 1),
            targets: Targets::default(),
            requests: VecDeque::new(),
        }
    }

    /// Shows `progress`, as a preview does.
    #[must_use]
    pub const fn with_progress(mut self, progress: Progress) -> Self {
        self.progress = progress;
        self
    }

    /// Follows `worker` until it ends.
    fn watching(mut self, worker: Worker) -> Self {
        self.worker = Some(worker);
        self.since = Some(Instant::now());
        self
    }

    /// Asks the thread to stop; the window closes once it has cleaned up.
    fn cancel(&mut self) {
        match &self.worker {
            Some(worker) => {
                worker.cancel.store(true, Ordering::Relaxed);
                self.cancelling = true;
            }
            None => self.requests.push_back(Request::Close),
        }
    }

    /// The line under the name: how much is read, of how much.
    fn status(&self) -> String {
        let Progress {
            read_bytes,
            total_bytes,
        } = self.progress;
        if self.cancelling {
            "Cancelling\u{2026}".to_owned()
        } else if total_bytes == 0 {
            "Extracting\u{2026}".to_owned()
        } else {
            format!(
                "{} of {}",
                size_label(read_bytes.min(total_bytes)),
                size_label(total_bytes)
            )
        }
    }

    /// How much of the archive is read, when its size is known.
    #[expect(clippy::cast_precision_loss, reason = "a bar shows a fraction of it")]
    fn fraction(&self) -> Option<f32> {
        let Progress {
            read_bytes,
            total_bytes,
        } = self.progress;
        (total_bytes > 0).then(|| read_bytes as f32 / total_bytes as f32)
    }

    fn draw(&self, ui: &mut Ui<'_, Action>) {
        let palette = ui.palette;
        let (width, height) = self.size;
        let top = (height - ICON - BAR_GAP - PROGRESS_HEIGHT) / 2;
        let icon = Rect::new_clamped(PADDING, top, ICON, ICON);
        ui.app_icon_faded(&AppIcon::ArchiveExtractor, icon, 1.0);

        let side = ui.button_width("Cancel").max(MIN_BUTTON);
        let button_y = icon.y() + (ICON - CONTROL_HEIGHT) / 2;
        let button = Rect::new_clamped(width - PADDING - side, button_y, side, CONTROL_HEIGHT);
        ui.button(button, "Cancel", Action::Cancel);

        let text_left = icon.right() + GAP;
        let text_room = button.x() - GAP - text_left;
        ui.label_centered(
            &format!("Extracting {}\u{2026}", self.name),
            (text_left, icon.y() + 10),
            STRONG,
            palette.text,
            text_room,
        );
        ui.label_centered(
            &self.status(),
            (text_left, icon.y() + 27),
            CAPTION,
            palette.text_muted,
            text_room,
        );

        let track = Rect::new_clamped(
            PADDING,
            icon.bottom() + BAR_GAP,
            width - 2 * PADDING,
            PROGRESS_HEIGHT,
        );
        let phase = if self.link.reduced_motion() {
            0.5
        } else {
            self.since
                .map_or(0.28, |since| progress_phase(since.elapsed()))
        };
        ui.progress_bar(track, self.fraction(), phase);
    }
}

impl AppView for Extractor {
    const MIN_SIZE: (i32, i32) = (380, 128);
    const MAX_SIZE: Option<(i32, i32)> = Some((380, 128));

    fn title(&self) -> &'static str {
        "Extracting"
    }

    fn app_id(&self) -> &str {
        APP_ID
    }

    fn font(&self) -> Option<&str> {
        self.link.font()
    }

    fn render(&mut self, pixmap: &mut Pixmap, labels: &mut LabelCache, width: u32, height: u32) {
        self.on_resize(width, height);
        let palette = self.link.palette();
        let pane = pane::begin(pixmap, &palette, (self.size, labels.scale()), false);
        let mut hits = self.targets.begin();
        {
            let mut ui = Ui::new(
                pixmap,
                labels,
                palette,
                (0, 0),
                pane.sheet,
                self.targets.pointer(),
                &mut hits,
            )
            .with_pressed(self.targets.pressed());
            self.draw(&mut ui);
        }
        self.targets.end(hits);
    }

    fn on_pointer(&mut self, event: PointerEvent) -> bool {
        match event {
            PointerEvent::Motion { x, y } => self.targets.motion(x, y),
            PointerEvent::Leave => self.targets.leave(),
            PointerEvent::Press { x, y, .. } => self.targets.press(x, y).is_some(),
            PointerEvent::Menu { .. } => false,
            // A press let go elsewhere is drawn unpressed.
            PointerEvent::Release { x, y } => {
                let held = self.targets.pressed().is_some();
                if self.targets.release(x, y) == Some(Action::Cancel) {
                    self.cancel();
                    return true;
                }
                held
            }
        }
    }

    fn on_scroll(&mut self, _x: i32, _y: i32, _delta: (f32, f32), _smooth: bool) -> bool {
        false
    }

    fn on_key(&mut self, key: u32, pressed: bool, modifiers: u32) -> bool {
        let cancels = key == KEY_ESC || (key == KEY_W && modifiers & CONTROL != 0);
        if pressed && cancels {
            self.cancel();
        }
        pressed && cancels
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.size = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
    }

    fn on_close(&mut self) -> bool {
        self.cancel();
        self.worker.is_none()
    }

    fn on_configure(&mut self) -> bool {
        self.link.refresh()
    }

    fn cursor(&self) -> &'static str {
        if self.targets.hovered().is_some() {
            "pointer"
        } else {
            "default"
        }
    }

    fn animating(&self) -> bool {
        !self.link.reduced_motion() && self.worker.is_some() && self.fraction().is_none()
    }

    fn watch_fds(&self) -> Vec<BorrowedFd<'_>> {
        self.worker
            .iter()
            .map(|worker| worker.wake.as_fd())
            .collect()
    }

    fn on_watch(&mut self) -> bool {
        let Some(worker) = &mut self.worker else {
            return false;
        };
        let ended = read_wakes(&mut worker.wake);
        if let Some(progress) = worker.progress.try_iter().last() {
            self.progress = progress;
        }
        if ended {
            self.worker = None;
            self.requests.push_back(Request::Close);
        }
        !ended
    }

    fn take_request(&mut self) -> Option<Request> {
        self.requests.pop_front()
    }
}

#[cfg(test)]
mod tests;
