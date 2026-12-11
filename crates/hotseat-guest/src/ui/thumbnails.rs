//! Thumbnails of pictures, the same in Files' rows, in Quick Look's
//! folder and on the desktop: each picture made small once, on a worker
//! thread, and kept a while, its icon showing meanwhile.
//!
//! A picture is read as the Image Viewer reads one ([`image_view`]): a
//! regular file reached through no link, at most [`MAX_BYTES`], its
//! header read for its size before anything is decoded, so no picture
//! over [`image_view::MAX_SIDE`] on a side or [`image_view::MAX_PIXELS`]
//! in all is ever decoded. What is decoded is fitted to the square it is
//! drawn in, at the screen's scale, its shape kept.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::io::{self, PipeReader, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::SystemTime;

use tiny_skia::{FillRule, FilterQuality, Paint, Pattern, Pixmap, SpreadMode, Transform};

use super::draw::{self, WHITE, rgb, rounded_path, with_alpha};
use super::icons;
use super::image_view;
use super::read_file::{read_regular, read_regular_confined};
use crate::damage::Rect;
use crate::shell::to_f32;

/// The most SVG elements rendered in a thumbnail.
const MAX_SVG_NODES: usize = 4096;

/// What a raised thumbnail's shadow and, on a light desktop, its hairline
/// are drawn in.
const BLACK: tiny_skia::ColorU8 = rgb(0, 0, 0);
/// The largest picture file a thumbnail is made of.
pub const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// How many thumbnails are kept, and how many of their bytes, at most:
/// the oldest seen is let go first.
const MAX_KEPT: usize = 128;
const MAX_KEPT_BYTES: usize = 4 * 1024 * 1024;
/// How many pictures wait for the worker at most; one more waits for a
/// later frame to ask again.
const QUEUE: usize = 64;

/// A picture made small, and whether every pixel of it is opaque.
#[derive(Debug, Clone, PartialEq)]
pub struct Thumb {
    pixmap: Arc<Pixmap>,
    opaque: bool,
}

impl Thumb {
    /// Its pixels, premultiplied.
    #[must_use]
    pub fn pixmap(&self) -> &Pixmap {
        &self.pixmap
    }

    /// Whether no pixel of it is see-through.
    #[must_use]
    pub const fn is_opaque(&self) -> bool {
        self.opaque
    }
}

/// A thumbnail asked for: the picture by its path, when it last changed
/// and its length, so a changed picture is made again, and the side of
/// the square it fits, in the screen's pixels at its scale.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    side: u32,
}

/// How the worker confines reads when running as root on behalf of a user.
#[derive(Debug, Clone)]
struct Confinement {
    home: PathBuf,
    owner_uid: Option<u32>,
}

/// The thumbnails made and being made for one window or the desktop.
#[derive(Debug, Default)]
pub struct Thumbnails {
    /// When set, every file read is confined below `home` without following
    /// links and must be owned by `owner_uid`.
    confinement: Option<Confinement>,
    /// What the worker writes to as each is made: the window wakes on it.
    wake: OnceCell<PipeReader>,
    state: RefCell<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The thumbnails made, the most recently seen last, with the draw pass
    /// in which each was last seen; none for a picture that can't be made one.
    kept: VecDeque<(Key, Option<Thumb>, u64)>,
    bytes: usize,
    /// Those asked of the worker, and their estimated byte budget.
    pending: HashSet<Key>,
    pending_bytes: usize,
    /// Two-phase pass state (`begin_pass` .. `end_pass`): hits claim their
    /// share of cache capacity first, and misses are buffered in `wanted` and
    /// only enqueued in `end_pass` while capacity remains so overflow items
    /// never evict visible siblings (even when preceding them in the list).
    in_pass: bool,
    pass: u64,
    seen_this_pass: usize,
    seen_bytes_this_pass: usize,
    wanted: Vec<Key>,
    wanted_set: HashSet<Key>,
    worker: Option<Worker>,
    /// Whether the worker couldn't start: no thumbnails, icons only.
    failed: bool,
}

/// The worker thread, as the window sees it: what it is asked, and what
/// it made.
#[derive(Debug)]
struct Worker {
    jobs: SyncSender<Key>,
    done: Receiver<(Key, Option<Thumb>)>,
}

/// Upper-bound RGBA byte estimate for a square thumbnail of `side` pixels.
fn estimated_bytes(side: u32) -> usize {
    let pixels = usize::try_from(side)
        .unwrap_or(0)
        .saturating_mul(usize::try_from(side).unwrap_or(0));
    pixels.saturating_mul(4)
}

impl Thumbnails {
    /// Thumbnails whose reads are confined below `home` without following
    /// links and restricted to files owned by `owner_uid`, as used by the
    /// root compositor reading the apps' user's desktop.
    #[must_use]
    pub fn confined(home: PathBuf, owner_uid: Option<u32>) -> Self {
        Self {
            confinement: Some(Confinement { home, owner_uid }),
            wake: OnceCell::new(),
            state: RefCell::new(State::default()),
        }
    }

    /// Marks the start of a two-phase visible draw pass: cache hits claim
    /// capacity during `get`, misses are buffered, and [`Self::end_pass`]
    /// enqueues only what fits without evicting visible siblings.
    pub fn begin_pass(&self) {
        let mut state = self.state.borrow_mut();
        state.in_pass = true;
        state.pass = state.pass.wrapping_add(1);
        state.seen_this_pass = 0;
        state.seen_bytes_this_pass = 0;
        state.wanted.clear();
        state.wanted_set.clear();
    }

    /// Whether the current pass recorded any cache misses waiting for
    /// [`Self::end_pass`].
    #[must_use]
    pub fn has_wanted(&self) -> bool {
        !self.state.borrow().wanted.is_empty()
    }

    /// Marks an already-cached thumbnail as visible in the current pass
    /// without enqueueing a miss (used on partial-damage desktop repaints so
    /// cached off-rect desktop icons still count toward the frame's budget).
    pub fn touch(&self, path: &Path, (modified, len): (SystemTime, u64), side: u32) {
        if len > MAX_BYTES || side == 0 || !image_view::is_image(path) {
            return;
        }
        let key = Key {
            path: path.to_owned(),
            modified,
            len,
            side,
        };
        let mut state = self.state.borrow_mut();
        if let Some(at) = state.kept.iter().position(|(kept, _, _)| *kept == key)
            && let Some((kept_key, thumb_opt, last_pass)) = state.kept.remove(at)
        {
            let pass = state.pass;
            if last_pass != pass {
                state.seen_this_pass += 1;
                state.seen_bytes_this_pass += thumb_opt
                    .as_ref()
                    .map_or(0, |thumb| thumb.pixmap.data().len());
            }
            state.kept.push_back((kept_key, thumb_opt, pass));
        }
    }

    /// Finishes the current draw pass, enqueueing buffered misses only while
    /// cache capacity remains beyond the visible cached items seen in this
    /// pass.
    pub fn end_pass(&self) {
        let mut state = self.state.borrow_mut();
        state.in_pass = false;
        let wanted = std::mem::take(&mut state.wanted);
        state.wanted_set.clear();
        for key in wanted {
            if !self.enqueue(&mut state, key) {
                break;
            }
        }
    }

    /// The thumbnail of the picture at `path`, last changed at `modified`
    /// and `len` bytes long, fitting a square `side` pixels wide: kept, or
    /// none while it is made, as it is asked of the worker then. None for
    /// a file that isn't a picture.
    pub fn get(&self, path: &Path, (modified, len): (SystemTime, u64), side: u32) -> Option<Thumb> {
        if len > MAX_BYTES || side == 0 || !image_view::is_image(path) {
            return None;
        }
        let key = Key {
            path: path.to_owned(),
            modified,
            len,
            side,
        };
        let mut state = self.state.borrow_mut();
        if let Some(at) = state.kept.iter().position(|(kept, _, _)| *kept == key) {
            let (kept_key, thumb_opt, last_pass) = state.kept.remove(at)?;
            let pass = state.pass;
            if last_pass != pass {
                state.seen_this_pass += 1;
                state.seen_bytes_this_pass += thumb_opt
                    .as_ref()
                    .map_or(0, |thumb| thumb.pixmap.data().len());
            }
            let thumb = thumb_opt.clone();
            state.kept.push_back((kept_key, thumb_opt, pass));
            return thumb;
        }
        if state.pending.contains(&key) {
            return None;
        }
        if state.in_pass {
            if state.wanted_set.insert(key.clone()) {
                state.wanted.push(key);
            }
            return None;
        }
        let _ = self.enqueue(&mut state, key);
        None
    }

    /// Enqueues `key` on the worker if capacity remains beyond the current
    /// pass's visible cached and pending items; returns `false` when full.
    fn enqueue(&self, state: &mut State, key: Key) -> bool {
        if state.pending.contains(&key) {
            return true;
        }
        let est = estimated_bytes(key.side);
        let claimed = state.seen_this_pass + state.pending.len();
        let claimed_bytes = state.seen_bytes_this_pass + state.pending_bytes;
        if claimed > 0
            && (claimed >= MAX_KEPT || claimed_bytes.saturating_add(est) > MAX_KEPT_BYTES)
        {
            return false;
        }
        if state.worker.is_none() && !state.failed {
            match self.start() {
                Ok(worker) => state.worker = Some(worker),
                Err(error) => {
                    tracing::warn!(%error, "thumbnails couldn't start; icons stand in");
                    state.failed = true;
                }
            }
        }
        let asked = state
            .worker
            .as_ref()
            .is_some_and(|worker| worker.jobs.try_send(key.clone()).is_ok());
        if asked {
            state.pending.insert(key);
            state.pending_bytes = state.pending_bytes.saturating_add(est);
        }
        asked
    }

    /// What the window waits on while thumbnails are being made: readable
    /// once one is ready ([`Thumbnails::take_ready`]). None while none is.
    #[must_use]
    pub fn wake_fd(&self) -> Option<BorrowedFd<'_>> {
        let waiting = !self.state.borrow().pending.is_empty();
        self.wake.get().filter(|_| waiting).map(AsFd::as_fd)
    }

    /// Keeps the thumbnails made since; returns whether any was, so what
    /// shows them is drawn again.
    pub fn take_ready(&self) -> bool {
        if let Some(mut wake) = self.wake.get() {
            let mut wakes = [0; 64];
            while wake.read(&mut wakes).is_ok_and(|read| read > 0) {}
        }
        let mut state = self.state.borrow_mut();
        let made: Vec<(Key, Option<Thumb>)> = match &state.worker {
            Some(worker) => worker.done.try_iter().collect(),
            None => return false,
        };
        let any = !made.is_empty();
        for (key, thumb) in made {
            if state.pending.remove(&key) {
                state.pending_bytes = state
                    .pending_bytes
                    .saturating_sub(estimated_bytes(key.side));
            }
            state.keep(key, thumb);
        }
        any
    }

    /// Starts the worker, which ends once these thumbnails are dropped.
    fn start(&self) -> io::Result<Worker> {
        let (wake, mut writer) = io::pipe()?;
        rustix::io::ioctl_fionbio(&wake, true)?;
        // A full pipe already wakes the window.
        rustix::io::ioctl_fionbio(&writer, true)?;
        let (jobs, asked) = mpsc::sync_channel::<Key>(QUEUE);
        let (made, done) = mpsc::channel();
        let confinement = self.confinement.clone();
        std::thread::Builder::new()
            .name("thumbnails".to_owned())
            .spawn(move || {
                for key in asked {
                    let thumb = load_with_confinement(&key.path, key.side, confinement.as_ref());
                    if made.send((key, thumb)).is_err() {
                        return;
                    }
                    let _ = writer.write(&[0]);
                }
            })?;
        let _ = self.wake.set(wake);
        Ok(Worker { jobs, done })
    }
}

impl State {
    /// Keeps `thumb` as `key`'s, letting the oldest go past the bounds,
    /// without evicting entries already shown in the current pass.
    fn keep(&mut self, key: Key, thumb: Option<Thumb>) {
        let added = thumb.as_ref().map_or(0, |thumb| thumb.pixmap.data().len());
        let pass = self.pass;
        while !self.kept.is_empty()
            && (self.kept.len() >= MAX_KEPT || self.bytes.saturating_add(added) > MAX_KEPT_BYTES)
        {
            if self
                .kept
                .front()
                .is_some_and(|(_, _, last_pass)| *last_pass == pass)
            {
                return;
            }
            if let Some((_, Some(old), _)) = self.kept.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.pixmap.data().len());
            }
        }
        self.bytes += added;
        self.kept.push_back((key, thumb, pass));
    }
}

/// The thumbnail of the picture at `path`, fitting a square `side` pixels
/// wide, made now: none when it isn't a regular file reached through no
/// link, is larger than [`MAX_BYTES`], is over the decoder's limits by its
/// header, or doesn't decode.
#[must_use]
pub fn load(path: &Path, side: u32) -> Option<Thumb> {
    load_with_confinement(path, side, None)
}

fn load_with_confinement(
    path: &Path,
    side: u32,
    confinement: Option<&Confinement>,
) -> Option<Thumb> {
    let read = match confinement {
        Some(confine) => {
            read_regular_confined(&confine.home, path, confine.owner_uid, MAX_BYTES).ok()?
        }
        None => read_regular(path, MAX_BYTES).ok()?,
    };
    if read.truncated {
        return None;
    }
    let svg = crate::mime::mime_type_for(path).as_deref() == Some("image/svg+xml");
    let picture = if svg {
        image_view::decode_svg_within(&read.bytes, side, Some(MAX_SVG_NODES))
    } else {
        image_view::decode(read.bytes, image::ImageFormat::from_path(path).ok())
    }
    .ok()?;
    let side = i32::try_from(side).ok()?;
    let pixmap = icons::fit(picture.pixmap(), side)?;
    Some(Thumb {
        pixmap: Arc::new(pixmap),
        opaque: picture.is_opaque(),
    })
}

/// How a thumbnail is framed: its corners' radius, and whether an opaque
/// one is raised off what is under it by a hairline and a soft shadow.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub radius: f32,
    pub raised: bool,
}

/// In a list's row, beside its name.
pub const ROW: Frame = Frame {
    radius: 2.5,
    raised: false,
};
/// On the desktop, over the wallpaper.
pub const DESKTOP: Frame = Frame {
    radius: 5.0,
    raised: true,
};

/// Draws `thumb` centered in `square`, in screen pixels, as large as it
/// fits with its shape kept, at `transform`'s scale and `opacity`, framed
/// as `frame` says. A see-through picture shows what is under it through
/// itself, with no backing or frame.
pub fn draw(
    pixmap: &mut Pixmap,
    thumb: &Thumb,
    square: Rect,
    (transform, dark, opacity): (Transform, bool, f32),
    frame: Frame,
) {
    let scale = transform.sx.max(1.0);
    let natural = (
        to_f32(draw::pixmap_width(&thumb.pixmap)) / scale,
        to_f32(draw::pixmap_height(&thumb.pixmap)) / scale,
    );
    let (room_x, room_y) = (to_f32(square.width()), to_f32(square.height()));
    let fit = (room_x / natural.0).min(room_y / natural.1);
    if !fit.is_finite() || fit <= 0.0 {
        return;
    }
    let (width, height) = (natural.0 * fit, natural.1 * fit);
    let left = to_f32(square.x()) + (room_x - width) / 2.0;
    let top = to_f32(square.y()) + (room_y - height) / 2.0;
    let corner = |grow: f32| {
        rounded_path(
            (left - grow, top - grow),
            (left + width + grow, top + height + grow),
            [frame.radius + grow; 4],
        )
    };
    let raised = frame.raised && thumb.opaque;
    if raised {
        let shade = |alpha: f32| {
            let alpha = (alpha * opacity).round().clamp(0.0, 255.0);
            with_alpha(BLACK, crate::shell::to_u8(alpha))
        };
        for (grow, drop, alpha) in [(2.0, 1.5, 14.0), (1.0, 1.0, 22.0)] {
            if let Some(path) = corner(grow) {
                let path = path.transform(Transform::from_translate(0.0, drop));
                if let Some(path) = path {
                    draw::fill_path(pixmap, &path, shade(alpha), transform);
                }
            }
        }
    }
    let Some(path) = corner(0.0) else {
        return;
    };
    let paint = Paint {
        shader: Pattern::new(
            Pixmap::as_ref(&thumb.pixmap),
            SpreadMode::Pad,
            FilterQuality::Bicubic,
            opacity,
            Transform::from_row(fit / scale, 0.0, 0.0, fit / scale, left, top),
        ),
        anti_alias: true,
        ..Paint::default()
    };
    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
    if raised
        && let Some(edge) = rounded_path(
            (left + 0.5 / scale, top + 0.5 / scale),
            (left + width - 0.5 / scale, top + height - 0.5 / scale),
            [frame.radius; 4],
        )
    {
        let (color, alpha) = if dark { (WHITE, 46.0) } else { (BLACK, 40.0) };
        let alpha = crate::shell::to_u8((alpha * opacity).round().clamp(0.0, 255.0));
        draw::stroke_path(
            pixmap,
            &edge,
            1.0 / scale,
            with_alpha(color, alpha),
            transform,
        );
    }
}

#[cfg(test)]
mod tests;
