//! A Seat's replay: the H.264 video and Opus audio the guest already
//! encoded for viewers, kept as it arrives and muxed into one MP4 on
//! request, never encoded again.
//!
//! Recording ([`ReplayRecorder`]) appends each sample to a spool in a
//! directory only the host's user can read, on a thread of its own so the
//! guest's connection never waits on the disk:
//!
//! - `samples`: the samples back to back, video already in the MP4's
//!   length-prefixed form, so it is the `mdat` byte for byte.
//! - `index`: one fixed record per sample: track, sync flag, sample entry,
//!   size and time.
//!
//! The spool holds at most [`MAX_REPLAY_BYTES`]; past that the recorder
//! keeps what it has and drops the rest, its last picture showing until
//! the moment it stopped. Video starts at a keyframe with its
//! parameter sets, and each new connection to the guest (a resumed Seat)
//! starts again at a keyframe, its clock continuing where the last one
//! stopped, so time in the replay only moves forward.
//!
//! The guest sends nothing while the screen is still, so the replay keeps
//! the time itself: each connection's last picture shows, by the host's
//! clock from when it arrived, until the connection closes
//! ([`ReplayTap::end`]), or until now while it is open. A paused Seat's
//! time between connections is never in the replay.
//!
//! [`ReplayRecorder::snapshot`] writes the `ftyp` and `moov` (ISO/IEC
//! 14496-12, `avc1`/`avcC` from 14496-15, `Opus`/`dOps` from the Opus
//! mapping) in front of the spool's samples: a fast-start file a browser
//! seeks in at once.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use bytes::Bytes;
use futures_util::Stream;
use hotseat_proto::StreamFrame;
use tokio::sync::{mpsc, oneshot};

/// The most a Seat's replay spool holds, samples and index together.
pub const MAX_REPLAY_BYTES: u64 = 256 * 1024 * 1024;

/// Video ticks per second: MPEG's 90 kHz.
const VIDEO_TIMESCALE: u32 = 90_000;
/// Audio ticks per second: Opus always decodes at 48 kHz.
const AUDIO_TIMESCALE: u32 = 48_000;
/// The movie's own ticks per second, for its and the tracks' headers.
const MOVIE_TIMESCALE: u32 = 1_000;
/// How long the last video sample shows at least: one frame at 30 per
/// second.
const LAST_VIDEO_TICKS: u32 = VIDEO_TIMESCALE / 30;
/// The time between the end of one connection's samples and the next's.
const SEGMENT_GAP_US: u64 = 40_000;
/// Samples in one 20 ms Opus packet at 48 kHz: every audio sample's
/// duration, as the guest encodes nothing else.
const OPUS_FRAME_SAMPLES: u32 = 960;
/// One Opus packet's length, in microseconds.
const OPUS_FRAME_US: u64 = 20_000;
/// The decoder delay `dOps` names, in 48 kHz samples.
const OPUS_PRE_SKIP: u16 = 312;
/// Bytes of one index record.
const INDEX_RECORD: usize = 16;
/// Frames waiting for the spool thread; past this, frames are dropped and
/// video waits for the next keyframe.
const TAP_QUEUE: usize = 512;
/// The most sample entries (screen sizes) one replay holds.
const MAX_SAMPLE_ENTRIES: usize = 256;
/// Recorded bytes that make the spool write them at once rather than wait
/// for the rest of a batch.
const FLUSH_BYTES: usize = 64 * 1024;
/// Bytes read from the spool at a time when serving a replay.
const READ_CHUNK: usize = 256 * 1024;
/// The longest parameter set kept.
const MAX_PARAMETER_SET: usize = 1024;

const NAL_SLICE_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_FILLER: u8 = 12;

const TRACK_VIDEO: u8 = 0;
const TRACK_AUDIO: u8 = 1;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a replay can't be served.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// No video has been recorded yet.
    #[error("the seat has recorded no video yet")]
    Empty,
    /// The spool couldn't be read or written.
    #[error("the replay spool failed: {0}")]
    Io(#[from] io::Error),
    /// The spool holds something no MP4 can carry.
    #[error("the replay can't be muxed: {0}")]
    Invalid(&'static str),
}

// ---- Recording --------------------------------------------------------------

/// One frame on its way to the spool.
#[derive(Debug)]
enum Tapped {
    Video { ts_us: u64, h264: Bytes },
    Audio { ts_us: u64, opus: Bytes },
    Viewport { width: u16, height: u16 },
}

/// One connection to the guest, as its tap and the spool share it.
#[derive(Debug)]
struct Segment {
    id: u64,
    /// When the connection closed, by the host's clock.
    ended: OnceLock<Instant>,
}

#[derive(Debug)]
enum TapMessage {
    Frame {
        /// Which connection to the guest it came over.
        segment: Arc<Segment>,
        /// Frames were dropped just before this one.
        gap: bool,
        /// When it arrived, by the host's clock.
        at: Instant,
        packet: Tapped,
    },
    /// Answered once everything before it is written.
    Flush(oneshot::Sender<()>),
}

/// Hands one guest connection's frames to a Seat's recorder without ever
/// waiting: a full queue drops frames.
#[derive(Debug)]
pub struct ReplayTap {
    segment: Arc<Segment>,
    sender: mpsc::Sender<TapMessage>,
    gap: AtomicBool,
}

impl ReplayTap {
    /// Records `frame` if it is video, audio or the screen's size.
    pub fn record(&self, frame: StreamFrame) {
        self.record_at(frame, Instant::now());
    }

    /// Records a video frame's H.264 access unit, as its `Video` frame
    /// carries it, without copying it.
    pub fn video(&self, ts_us: u64, h264: Bytes) {
        self.send(Tapped::Video { ts_us, h264 }, Instant::now());
    }

    /// Records an audio frame's Opus packet without copying it.
    pub fn audio(&self, ts_us: u64, opus: Bytes) {
        self.send(Tapped::Audio { ts_us, opus }, Instant::now());
    }

    /// Ends the connection's segment now: the replay's time stops here
    /// until a later connection starts the next one. Only the first call
    /// counts.
    pub fn end(&self) {
        self.end_at(Instant::now());
    }

    fn end_at(&self, at: Instant) {
        let _ = self.segment.ended.set(at);
    }

    fn record_at(&self, frame: StreamFrame, at: Instant) {
        let packet = match frame {
            StreamFrame::Video { ts_us, h264, .. } => Tapped::Video {
                ts_us,
                h264: Bytes::from(h264),
            },
            StreamFrame::Audio { ts_us, opus } => Tapped::Audio {
                ts_us,
                opus: Bytes::from(opus),
            },
            StreamFrame::Config { viewport, .. } => Tapped::Viewport {
                width: viewport.width,
                height: viewport.height,
            },
            _ => return,
        };
        self.send(packet, at);
    }

    fn send(&self, packet: Tapped, at: Instant) {
        let gap = self.gap.load(Ordering::Relaxed);
        let message = TapMessage::Frame {
            segment: Arc::clone(&self.segment),
            gap,
            at,
            packet,
        };
        match self.sender.try_send(message) {
            Ok(()) => {
                if gap {
                    self.gap.store(false, Ordering::Relaxed);
                }
            }
            Err(mpsc::error::TrySendError::Full(_)) => self.gap.store(true, Ordering::Relaxed),
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

impl Drop for ReplayTap {
    /// A connection's segment ends with its tap at the latest.
    fn drop(&mut self) {
        self.end();
    }
}

/// Records one Seat's replay into its spool directory, which goes when the
/// recorder does.
#[derive(Debug)]
pub struct ReplayRecorder {
    spool: Arc<Mutex<Spool>>,
    sender: mpsc::Sender<TapMessage>,
    segments: AtomicU64,
    dir: Mutex<Option<PathBuf>>,
}

impl ReplayRecorder {
    /// A recorder spooling into `dir`, which must not exist yet and is made
    /// for this user alone.
    ///
    /// # Errors
    ///
    /// When the directory, its files or the spool thread can't be made.
    pub fn create(dir: &Path) -> io::Result<Self> {
        Self::with_limit(dir, MAX_REPLAY_BYTES)
    }

    fn with_limit(dir: &Path, limit: u64) -> io::Result<Self> {
        std::fs::DirBuilder::new().mode(0o700).create(dir)?;
        let created = (|| {
            let spool = Spool::create(dir, limit)?;
            let spool = Arc::new(Mutex::new(spool));
            let (sender, receiver) = mpsc::channel(TAP_QUEUE);
            let writer = Arc::clone(&spool);
            std::thread::Builder::new()
                .name("hotseat-replay".to_owned())
                .spawn(move || write_spool(receiver, &writer))?;
            Ok(Self {
                spool,
                sender,
                segments: AtomicU64::new(0),
                dir: Mutex::new(Some(dir.to_owned())),
            })
        })();
        if created.is_err() {
            let _ = std::fs::remove_dir_all(dir);
        }
        created
    }

    /// A tap for a new connection to the guest: its frames continue the
    /// replay from a keyframe, after what earlier connections recorded.
    #[must_use]
    pub fn tap(&self) -> ReplayTap {
        ReplayTap {
            segment: Arc::new(Segment {
                id: self.segments.fetch_add(1, Ordering::Relaxed) + 1,
                ended: OnceLock::new(),
            }),
            sender: self.sender.clone(),
            gap: AtomicBool::new(false),
        }
    }

    /// The replay as recorded up to now: everything tapped before this call
    /// is in it, and its last picture shows until now, or until the last
    /// connection closed.
    ///
    /// # Errors
    ///
    /// [`ReplayError::Empty`] before the first video keyframe, or why the
    /// spool couldn't be read.
    pub async fn snapshot(&self) -> Result<Replay, ReplayError> {
        self.snapshot_at(Instant::now()).await
    }

    async fn snapshot_at(&self, now: Instant) -> Result<Replay, ReplayError> {
        let (flushed, done) = oneshot::channel();
        if self.sender.send(TapMessage::Flush(flushed)).await.is_ok() {
            let _ = done.await;
        }
        let spool = Arc::clone(&self.spool);
        tokio::task::spawn_blocking(move || {
            let recorded = lock(&spool).snapshot(now)?;
            recorded.mux()
        })
        .await
        .map_err(|error| ReplayError::Io(io::Error::other(error)))?
    }

    /// Deletes the spool off the async worker. A replay being served
    /// still reads to its end.
    pub async fn discard(&self) {
        let dir = lock(&self.dir).take();
        if let Some(dir) = dir {
            let _ = tokio::task::spawn_blocking(move || remove_dir(&dir)).await;
        }
    }
}

impl Drop for ReplayRecorder {
    fn drop(&mut self) {
        if let Some(dir) = lock(&self.dir).take() {
            remove_dir(&dir);
        }
    }
}

fn remove_dir(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(%error, dir = %dir.display(), "deleting a replay spool failed");
        }
        _ => {}
    }
}

/// The spool thread: appends what the taps send until every tap and the
/// recorder are gone, everything waiting at once in one write.
fn write_spool(mut receiver: mpsc::Receiver<TapMessage>, spool: &Mutex<Spool>) {
    while let Some(message) = receiver.blocking_recv() {
        let mut spool = lock(spool);
        spool.take(message);
        while let Ok(message) = receiver.try_recv() {
            spool.take(message);
        }
        spool.flush(Instant::now());
    }
}

/// One `avc1` sample entry: the parameter sets of one run of video.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AvcConfig {
    sps: Vec<u8>,
    pps: Vec<u8>,
    width: u16,
    height: u16,
}

/// Maps one connection's timestamps onto the replay's.
#[derive(Debug, Clone, Copy)]
struct Clock {
    /// The guest's timestamp of the connection's first keyframe.
    origin: u64,
    /// Where in the replay it is, in microseconds.
    base: u64,
    /// Where in the replay the connection's latest recorded picture is, in
    /// microseconds, and when it arrived by the host's clock: the screen
    /// stayed as it was from then on, so the host's clock measures only the
    /// time since, and the two clocks drifting apart moves the end by no
    /// more than they drift over that last still stretch.
    last_us: u64,
    last_at: Instant,
}

#[derive(Debug)]
struct Spool {
    /// Written at the end of what is recorded, a batch at a time: a failed
    /// write leaves only bytes past what was written before, which nothing
    /// reads.
    samples: File,
    index: File,
    /// Samples and index records recorded but not yet written, the end of
    /// what `samples_len` and `entries` count.
    pending_samples: Vec<u8>,
    pending_index: Vec<u8>,
    /// Bytes of samples and index records recorded, in step.
    samples_len: u64,
    entries: u64,
    limit: u64,
    /// No more fits, or the disk failed: nothing more is recorded, and the
    /// replay ends here, in microseconds, its last picture shown until the
    /// moment it stopped.
    stopped_us: Option<u64>,
    configs: Vec<AvcConfig>,
    current: Option<u16>,
    viewport: Option<(u16, u16)>,
    segment: Option<Arc<Segment>>,
    clock: Option<Clock>,
    /// Where in the replay earlier connections' segments ended, in
    /// microseconds: their last pictures show until then.
    held_us: u64,
    /// Video waits for a keyframe: at the start of each connection, and
    /// after frames were dropped.
    awaiting_keyframe: bool,
    /// The latest sample time in the replay, in microseconds.
    end_us: u64,
    /// `end_us` at the last completed flush, restored if a batch write fails.
    flushed_end_us: u64,
    /// The video sample being made, kept to be made again in place.
    avcc: Vec<u8>,
}

impl Spool {
    fn create(dir: &Path, limit: u64) -> io::Result<Self> {
        let open = |name: &str| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(name))
        };
        Ok(Self {
            samples: open("samples")?,
            index: open("index")?,
            pending_samples: Vec::new(),
            pending_index: Vec::new(),
            samples_len: 0,
            entries: 0,
            limit,
            stopped_us: None,
            configs: Vec::new(),
            current: None,
            viewport: None,
            segment: None,
            clock: None,
            held_us: 0,
            awaiting_keyframe: true,
            end_us: 0,
            flushed_end_us: 0,
            avcc: Vec::new(),
        })
    }

    /// Takes one tapped message. Every frame, the screen's size included,
    /// first notes which connection it came over and whether frames were
    /// dropped before it; a flush, from no connection, is answered once
    /// everything before it is written.
    fn take(&mut self, message: TapMessage) {
        let (segment, gap, at, packet) = match message {
            TapMessage::Flush(done) => {
                self.flush(Instant::now());
                let _ = done.send(());
                return;
            }
            TapMessage::Frame {
                segment,
                gap,
                at,
                packet,
            } => (segment, gap, at, packet),
        };
        self.enter(segment, gap);
        match packet {
            Tapped::Video { ts_us, h264 } => self.video(ts_us, &h264, at),
            Tapped::Audio { ts_us, opus } => self.audio(ts_us, &opus, at),
            Tapped::Viewport { width, height } => self.viewport = Some((width, height)),
        }
    }

    /// Notes which connection a frame came over: a new one starts its own
    /// clock at its first keyframe, after where the last one ended.
    fn enter(&mut self, segment: Arc<Segment>, gap: bool) {
        if self
            .segment
            .as_ref()
            .is_none_or(|current| current.id != segment.id)
        {
            // A segment that never said it ended is held for no longer than
            // its samples: its end can't be told from a pause after it.
            if let Some(ended) = self.segment.as_ref().and_then(|old| old.ended.get()) {
                self.held_us = self.held_us.max(self.segment_end_us(*ended));
            }
            self.segment = Some(segment);
            self.clock = None;
            self.awaiting_keyframe = true;
        }
        if gap {
            self.awaiting_keyframe = true;
        }
    }

    /// Where in the replay the current segment ends if it ends at `at`, by
    /// the host's clock: its latest picture shows until then. Where earlier
    /// ones ended before its first keyframe.
    fn segment_end_us(&self, at: Instant) -> u64 {
        self.clock.map_or(self.held_us, |clock| {
            let still = at.saturating_duration_since(clock.last_at).as_micros();
            clock
                .last_us
                .saturating_add(u64::try_from(still).unwrap_or(u64::MAX))
        })
    }

    /// Stops recording at `at`, by the host's clock, when a frame that
    /// arrived then can't be: the replay keeps everything before it, the
    /// still time up to it included.
    fn stop(&mut self, at: Instant) {
        self.stopped_us = Some(self.segment_end_us(at).max(self.end_us));
    }

    fn video(&mut self, ts_us: u64, h264: &[u8], at: Instant) {
        if self.stopped_us.is_some() {
            return;
        }
        let mut avcc = std::mem::take(&mut self.avcc);
        avcc.clear();
        self.video_sample(ts_us, h264, at, &mut avcc);
        self.avcc = avcc;
    }

    /// Records one access unit, made into its length-prefixed sample in
    /// `avcc`.
    fn video_sample(&mut self, ts_us: u64, h264: &[u8], at: Instant, avcc: &mut Vec<u8>) {
        let mut sps = None;
        let mut pps = None;
        let mut idr = false;
        for nal in annex_b_units(h264) {
            match nal[0] & 0x1f {
                NAL_SPS => {
                    sps.get_or_insert(nal);
                }
                NAL_PPS => {
                    pps.get_or_insert(nal);
                }
                NAL_AUD | NAL_FILLER => {}
                kind => {
                    idr |= kind == NAL_SLICE_IDR;
                    let Ok(len) = u32::try_from(nal.len()) else {
                        return;
                    };
                    avcc.extend_from_slice(&len.to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && !self.select_config(sps, pps)
        {
            // The frames that follow need the refused parameter sets, not
            // the current ones: video waits for a keyframe it can use.
            self.awaiting_keyframe = true;
            return;
        }
        let Some(config) = self.current else {
            return;
        };
        if avcc.is_empty() || (self.awaiting_keyframe && !idr) {
            return;
        }
        // The segment's clock starts with its first frame recorded, not
        // one refused: a refused one leaves the replay as it was.
        let mut clock = self.clock.unwrap_or(Clock {
            origin: ts_us,
            base: if self.entries == 0 {
                0
            } else {
                self.end_us.saturating_add(SEGMENT_GAP_US).max(self.held_us)
            },
            last_us: 0,
            last_at: at,
        });
        let replay_us = clock
            .base
            .saturating_add(ts_us.saturating_sub(clock.origin));
        if self.append(TRACK_VIDEO, idr, config, avcc, replay_us, at) {
            self.awaiting_keyframe = false;
            clock.last_us = replay_us;
            clock.last_at = at;
            self.clock = Some(clock);
        }
    }

    fn audio(&mut self, ts_us: u64, opus: &[u8], at: Instant) {
        // Audio joins once this connection's video has started.
        let Some(clock) = self.clock else {
            return;
        };
        if self.stopped_us.is_some() || opus.is_empty() {
            return;
        }
        let replay_us = clock
            .base
            .saturating_add(ts_us.saturating_sub(clock.origin));
        self.append(TRACK_AUDIO, true, 0, opus, replay_us, at);
    }

    /// Makes the parameter sets current, as a new sample entry if they
    /// differ from every earlier one; false when they can't be used.
    fn select_config(&mut self, sps: &[u8], pps: &[u8]) -> bool {
        if sps.len() < 4 || sps.len() > MAX_PARAMETER_SET || pps.len() > MAX_PARAMETER_SET {
            return false;
        }
        if let Some(index) = self
            .configs
            .iter()
            .position(|config| config.sps == sps && config.pps == pps)
        {
            self.current = u16::try_from(index).ok();
            return self.current.is_some();
        }
        let Some((width, height)) = sps_dimensions(sps).or(self.viewport) else {
            return false;
        };
        if self.configs.len() >= MAX_SAMPLE_ENTRIES {
            return false;
        }
        self.current = u16::try_from(self.configs.len()).ok();
        self.configs.push(AvcConfig {
            sps: sps.to_vec(),
            pps: pps.to_vec(),
            width,
            height,
        });
        self.current.is_some()
    }

    /// Appends one sample at `at` microseconds into the replay, which
    /// arrived at `arrived` by the host's clock; false when it wasn't
    /// recorded.
    fn append(
        &mut self,
        track: u8,
        sync: bool,
        config: u16,
        data: &[u8],
        at: u64,
        arrived: Instant,
    ) -> bool {
        let Ok(size) = u32::try_from(data.len()) else {
            return false;
        };
        let used = self
            .samples_len
            .saturating_add(self.entries.saturating_mul(INDEX_RECORD as u64));
        let cost = u64::from(size) + INDEX_RECORD as u64;
        if used.saturating_add(cost) > self.limit {
            tracing::info!(
                limit = self.limit,
                "a replay reached its size limit; later frames aren't recorded"
            );
            self.stop(arrived);
            return false;
        }
        let mut record = [0; INDEX_RECORD];
        record[0] = track;
        record[1] = u8::from(sync);
        record[2..4].copy_from_slice(&config.to_be_bytes());
        record[4..8].copy_from_slice(&size.to_be_bytes());
        record[8..16].copy_from_slice(&at.to_be_bytes());
        self.pending_samples.extend_from_slice(data);
        self.pending_index.extend_from_slice(&record);
        self.samples_len += u64::from(size);
        self.entries += 1;
        self.end_us = self.end_us.max(at);
        self.pending_samples.len() < FLUSH_BYTES || self.flush(arrived)
    }

    /// Writes what is recorded but not yet written; false when that fails,
    /// which stops recording at `at`, by the host's clock, keeping only what
    /// was written before.
    fn flush(&mut self, at: Instant) -> bool {
        let pending_entries = (self.pending_index.len() / INDEX_RECORD) as u64;
        if pending_entries == 0 {
            return true;
        }
        let samples_at = self.samples_len - self.pending_samples.len() as u64;
        let entries_at = self.entries - pending_entries;
        let written = self
            .samples
            .write_all_at(&self.pending_samples, samples_at)
            .and_then(|()| {
                let index_at = entries_at.saturating_mul(INDEX_RECORD as u64);
                self.index.write_all_at(&self.pending_index, index_at)
            });
        self.pending_samples.clear();
        self.pending_index.clear();
        if let Err(error) = written {
            tracing::warn!(%error, "writing a replay spool failed; recording stops");
            self.samples_len = samples_at;
            self.entries = entries_at;
            self.end_us = self.flushed_end_us;
            self.stop(at);
            return false;
        }
        self.flushed_end_us = self.end_us;
        true
    }

    /// What is recorded by `now`, with its own handle on the samples.
    fn snapshot(&mut self, now: Instant) -> Result<Recorded, ReplayError> {
        self.flush(now);
        let len = usize::try_from(self.entries)
            .ok()
            .and_then(|entries| entries.checked_mul(INDEX_RECORD))
            .ok_or(ReplayError::Invalid("the index is too large"))?;
        let mut index = vec![0; len];
        self.index.read_exact_at(&mut index, 0)?;
        let (records, _) = index.as_chunks::<INDEX_RECORD>();
        let entries = records
            .iter()
            .map(|record| {
                let [
                    track,
                    sync,
                    c0,
                    c1,
                    s0,
                    s1,
                    s2,
                    s3,
                    a0,
                    a1,
                    a2,
                    a3,
                    a4,
                    a5,
                    a6,
                    a7,
                ] = *record;
                Entry {
                    track,
                    sync: sync != 0,
                    config: u16::from_be_bytes([c0, c1]),
                    size: u32::from_be_bytes([s0, s1, s2, s3]),
                    at: u64::from_be_bytes([a0, a1, a2, a3, a4, a5, a6, a7]),
                }
            })
            .collect();
        let ended = self
            .segment
            .as_ref()
            .and_then(|segment| segment.ended.get().copied())
            .unwrap_or(now);
        Ok(Recorded {
            configs: self.configs.clone(),
            entries,
            samples: self.samples.try_clone()?,
            samples_len: self.samples_len,
            // Past its limit the screen went on unrecorded: the replay ends
            // where it stopped.
            shown_until_us: self
                .stopped_us
                .unwrap_or_else(|| self.segment_end_us(ended)),
        })
    }
}

/// The NAL units of an Annex-B byte stream, without their start codes or
/// the zero bytes that may trail them.
fn annex_b_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = start_code(stream).and_then(|at| stream.get(at + 3..));
    std::iter::from_fn(move || {
        loop {
            let current = rest?;
            let mut unit = if let Some(at) = start_code(current) {
                rest = current.get(at + 3..);
                current.get(..at)?
            } else {
                rest = None;
                current
            };
            while let [head @ .., 0] = unit {
                unit = head;
            }
            if !unit.is_empty() {
                return Some(unit);
            }
        }
    })
}

/// Where the first `00 00 01` start code in `bytes` begins.
fn start_code(bytes: &[u8]) -> Option<usize> {
    bytes.windows(3).position(|window| window == [0, 0, 1])
}

// ---- Parameter sets ---------------------------------------------------------

/// Reads an RBSP's bits, Exp-Golomb codes included, never past its end.
struct Bits {
    rbsp: Vec<u8>,
    position: usize,
}

impl Bits {
    /// The bits of a NAL unit's payload, emulation prevention bytes taken
    /// out.
    fn new(nal: &[u8]) -> Self {
        let mut rbsp = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &byte in nal {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            rbsp.push(byte);
        }
        Self { rbsp, position: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.rbsp.get(self.position / 8)?;
        let bit = (byte >> (7 - self.position % 8)) & 1;
        self.position += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |value, _| Some((value << 1) | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        let value = (1_u64 << zeros) - 1 + u64::from(rest);
        u32::try_from(value).ok()
    }

    fn se(&mut self) -> Option<i64> {
        let code = i64::from(self.ue()?);
        Some(if code % 2 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }
}

/// The profiles whose SPS carries chroma format, bit depths and scaling
/// matrices (ISO/IEC 14496-10, 7.3.2.1.1).
const HIGH_PROFILES: [u8; 12] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134];

/// What an SPS says beyond its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpsInfo {
    width: u32,
    height: u32,
    chroma_format_idc: u32,
    bit_depth_luma_minus8: u32,
    bit_depth_chroma_minus8: u32,
}

fn parse_sps(sps: &[u8]) -> Option<SpsInfo> {
    let mut bits = Bits::new(sps.get(1..)?);
    let profile_idc = u8::try_from(bits.bits(8)?).ok()?;
    let _constraints = bits.bits(8)?;
    let _level_idc = bits.bits(8)?;
    let _id = bits.ue()?;
    let mut chroma_format_idc = 1;
    let mut separate_colour_plane = false;
    let mut bit_depth_luma_minus8 = 0;
    let mut bit_depth_chroma_minus8 = 0;
    if HIGH_PROFILES.contains(&profile_idc) || profile_idc == 135 {
        chroma_format_idc = bits.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = bits.bit()? == 1;
        }
        bit_depth_luma_minus8 = bits.ue()?;
        bit_depth_chroma_minus8 = bits.ue()?;
        let _qpprime = bits.bit()?;
        if bits.bit()? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for list in 0..lists {
                if bits.bit()? == 1 {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let _log2_max_frame_num = bits.ue()?;
    match bits.ue()? {
        0 => {
            let _log2_max_poc_lsb = bits.ue()?;
        }
        1 => {
            let _delta_always_zero = bits.bit()?;
            let _offset_for_non_ref = bits.se()?;
            let _offset_top_to_bottom = bits.se()?;
            for _ in 0..bits.ue()?.min(255) {
                let _offset = bits.se()?;
            }
        }
        _ => {}
    }
    let _max_num_ref_frames = bits.ue()?;
    let _gaps_allowed = bits.bit()?;
    let width_mbs = u64::from(bits.ue()?) + 1;
    let height_map_units = u64::from(bits.ue()?) + 1;
    let frame_mbs_only = u64::from(bits.bit()?);
    if frame_mbs_only == 0 {
        let _adaptive = bits.bit()?;
    }
    let _direct_8x8 = bits.bit()?;
    let (mut crop_x, mut crop_y) = (0, 0);
    if bits.bit()? == 1 {
        let (left, right) = (u64::from(bits.ue()?), u64::from(bits.ue()?));
        let (top, bottom) = (u64::from(bits.ue()?), u64::from(bits.ue()?));
        let chroma_array_type = if separate_colour_plane {
            0
        } else {
            chroma_format_idc
        };
        let (unit_x, unit_y) = match chroma_array_type {
            1 => (2, 2 * (2 - frame_mbs_only)),
            2 => (2, 2 - frame_mbs_only),
            // Monochrome or 4:4:4.
            _ => (1, 2 - frame_mbs_only),
        };
        crop_x = unit_x * (left + right);
        crop_y = unit_y * (top + bottom);
    }
    let width = (width_mbs * 16).checked_sub(crop_x)?;
    let height = ((2 - frame_mbs_only) * height_map_units * 16).checked_sub(crop_y)?;
    Some(SpsInfo {
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
    })
}

fn skip_scaling_list(bits: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8_i64, 8_i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// The picture's size an SPS describes, if it fits a sample entry.
fn sps_dimensions(sps: &[u8]) -> Option<(u16, u16)> {
    let info = parse_sps(sps)?;
    let width = u16::try_from(info.width).ok().filter(|&side| side > 0)?;
    let height = u16::try_from(info.height).ok().filter(|&side| side > 0)?;
    Some((width, height))
}

// ---- Muxing -----------------------------------------------------------------

/// One index record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    track: u8,
    sync: bool,
    config: u16,
    size: u32,
    at: u64,
}

/// A consistent view of the spool.
#[derive(Debug)]
struct Recorded {
    configs: Vec<AvcConfig>,
    entries: Vec<Entry>,
    samples: File,
    samples_len: u64,
    /// Until when the last picture shows, in microseconds.
    shown_until_us: u64,
}

/// A run of one track's samples, back to back in the `mdat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk {
    offset: u64,
    samples: u32,
    config: u32,
}

/// One entry of a track's edit list (ISO/IEC 14496-12, 8.6.6): `duration`
/// movie ticks of nothing, or of the media from `media_time`, in the
/// track's own ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edit {
    duration: u64,
    media_time: Option<u64>,
}

/// One track's sample tables.
#[derive(Debug, Default)]
struct Track {
    durations: Vec<u32>,
    sizes: Vec<u32>,
    syncs: Vec<u32>,
    chunks: Vec<Chunk>,
    /// Where its media plays in the movie; none when it plays from the
    /// start, as it is.
    edits: Vec<Edit>,
}

impl Track {
    /// Its media's length in its own ticks.
    fn duration(&self) -> u64 {
        self.durations
            .iter()
            .map(|&duration| u64::from(duration))
            .sum()
    }

    /// How long it plays in the movie, in movie ticks.
    fn presented(&self, timescale: u32) -> u64 {
        if self.edits.is_empty() {
            ticks_to_movie(self.duration(), timescale)
        } else {
            self.edits.iter().map(|edit| edit.duration).sum()
        }
    }
}

fn ticks(us: u64, timescale: u32) -> u64 {
    u64::try_from(u128::from(us) * u128::from(timescale) / 1_000_000).unwrap_or(u64::MAX)
}

/// Sample durations from their times: each lasts until the next, and the
/// last until `until_us`, at least `last` ticks. A sample lasts one tick at
/// least, and at most what `stts` holds, `u32::MAX` ticks (13 hours at
/// 90 kHz).
fn durations(times: &[u64], timescale: u32, until_us: u64, last: u32) -> Vec<u32> {
    let ticks: Vec<u64> = times.iter().map(|&us| ticks(us, timescale)).collect();
    let delta = |from: u64, to: u64| u32::try_from(to.saturating_sub(from)).unwrap_or(u32::MAX);
    let tail = ticks
        .last()
        .map(|&at| delta(at, self::ticks(until_us, timescale)).max(last));
    ticks
        .windows(2)
        .map(|pair| delta(pair[0], pair[1]).max(1))
        .chain(tail)
        .collect()
}

/// The edit list that plays Opus packets, sent at `times`, when they were
/// sent: each packet lasts its 20 ms, so silence between bursts is an
/// empty edit rather than a stretched packet. Empty when the packets play
/// back to back from the start.
fn opus_edits(times: &[u64]) -> Vec<Edit> {
    // Each burst: its first packet's time and index, and how many it holds.
    let mut bursts: Vec<(u64, u64, u64)> = Vec::new();
    for (index, &at) in (0_u64..).zip(times) {
        match bursts.last_mut() {
            // On time, give or take half a packet: the burst goes on.
            Some((start, _, count))
                if at <= start.saturating_add((*count * OPUS_FRAME_US) + OPUS_FRAME_US / 2) =>
            {
                *count += 1;
            }
            _ => bursts.push((at, index, 1)),
        }
    }
    let mut edits = Vec::new();
    let mut shown = 0_u64;
    for (start, first, count) in bursts {
        let start = ticks(start, MOVIE_TIMESCALE);
        if start > shown {
            edits.push(Edit {
                duration: start - shown,
                media_time: None,
            });
            shown = start;
        }
        let duration = ticks(count * OPUS_FRAME_US, MOVIE_TIMESCALE);
        edits.push(Edit {
            duration,
            media_time: Some(first * u64::from(OPUS_FRAME_SAMPLES)),
        });
        shown += duration;
    }
    if let [
        Edit {
            media_time: Some(0),
            ..
        },
    ] = edits.as_slice()
    {
        edits.clear();
    }
    edits
}

impl Recorded {
    fn tracks(&self) -> (Track, Track) {
        let mut video = Track::default();
        let mut audio = Track::default();
        let mut video_times = Vec::new();
        let mut audio_times = Vec::new();
        let mut offset = 0_u64;
        let mut previous: Option<(u8, u16)> = None;
        for entry in &self.entries {
            let (track, times) = if entry.track == TRACK_VIDEO {
                (&mut video, &mut video_times)
            } else {
                (&mut audio, &mut audio_times)
            };
            let key = (entry.track, entry.config);
            match track.chunks.last_mut() {
                Some(chunk) if previous == Some(key) => chunk.samples += 1,
                _ => track.chunks.push(Chunk {
                    offset,
                    samples: 1,
                    config: u32::from(entry.config) + 1,
                }),
            }
            previous = Some(key);
            if entry.sync && entry.track == TRACK_VIDEO {
                track
                    .syncs
                    .push(u32::try_from(track.sizes.len() + 1).unwrap_or(u32::MAX));
            }
            track.sizes.push(entry.size);
            times.push(entry.at);
            offset += u64::from(entry.size);
        }
        video.durations = durations(
            &video_times,
            VIDEO_TIMESCALE,
            self.shown_until_us,
            LAST_VIDEO_TICKS,
        );
        let start_us = video_times.first().copied().unwrap_or_default();
        if start_us > 0 {
            let presented = ticks_to_movie(video.duration(), VIDEO_TIMESCALE);
            video.edits = vec![
                Edit {
                    duration: ticks(start_us, MOVIE_TIMESCALE),
                    media_time: None,
                },
                Edit {
                    duration: presented,
                    media_time: Some(0),
                },
            ];
        }
        audio.durations = vec![OPUS_FRAME_SAMPLES; audio_times.len()];
        audio.edits = opus_edits(&audio_times);
        (video, audio)
    }

    /// The finished replay: the `ftyp`, `moov` and `mdat` header to send
    /// before the samples.
    fn mux(self) -> Result<Replay, ReplayError> {
        let (video, audio) = self.tracks();
        if video.sizes.is_empty() || self.configs.is_empty() {
            return Err(ReplayError::Empty);
        }
        let audio = (!audio.sizes.is_empty()).then_some(audio);
        let ftyp = ftyp();
        let large = self.samples_len > u64::from(u32::MAX) - 8;
        let mdat_header = if large { 16 } else { 8 };
        let last = video
            .chunks
            .iter()
            .chain(audio.iter().flat_map(|audio| &audio.chunks))
            .map(|chunk| chunk.offset)
            .max()
            .unwrap_or_default();
        // Offsets depend on the `moov`'s size, which depends on whether they
        // need 64 bits: try 32 first, and move them once the size is known.
        let mut wide = false;
        let (mut moov, base) = loop {
            let moov = moov(&self.configs, &video, audio.as_ref(), wide)?;
            let base = (ftyp.len() + moov.bytes.len() + mdat_header) as u64;
            if !wide && base.saturating_add(last) > u64::from(u32::MAX) {
                wide = true;
                continue;
            }
            break (moov, base);
        };
        moov.rebase(base, wide)?;
        let mut header = ftyp;
        header.extend_from_slice(&moov.bytes);
        if large {
            header.extend_from_slice(&1_u32.to_be_bytes());
            header.extend_from_slice(b"mdat");
            header.extend_from_slice(&(self.samples_len + 16).to_be_bytes());
        } else {
            let size = u32::try_from(self.samples_len + 8)
                .map_err(|_| ReplayError::Invalid("the mdat is too large"))?;
            header.extend_from_slice(&size.to_be_bytes());
            header.extend_from_slice(b"mdat");
        }
        Ok(Replay {
            header: Bytes::from(header),
            samples: self.samples,
            samples_len: self.samples_len,
        })
    }
}

/// Builds nested boxes, patching each one's size when it closes.
struct Boxes {
    out: Vec<u8>,
    open: Vec<usize>,
    overflow: bool,
    /// Where each chunk offset is in `out`.
    chunk_offsets: Vec<usize>,
}

impl Boxes {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            open: Vec::new(),
            overflow: false,
            chunk_offsets: Vec::new(),
        }
    }

    fn begin(&mut self, kind: [u8; 4]) {
        self.open.push(self.out.len());
        self.out.extend_from_slice(&[0; 4]);
        self.out.extend_from_slice(&kind);
    }

    /// A full box: a box with a version and flags.
    fn begin_full(&mut self, kind: [u8; 4], version: u8, flags: u32) {
        self.begin(kind);
        self.u32((u32::from(version) << 24) | (flags & 0x00ff_ffff));
    }

    fn end(&mut self) {
        let Some(start) = self.open.pop() else {
            self.overflow = true;
            return;
        };
        match u32::try_from(self.out.len() - start) {
            Ok(size) => self.out[start..start + 4].copy_from_slice(&size.to_be_bytes()),
            Err(_) => self.overflow = true,
        }
    }

    fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_be_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.out.extend_from_slice(value);
    }

    /// A version 0 or 1 time field: 32 bits if `wide` is false.
    fn time(&mut self, value: u64, wide: bool) {
        if wide {
            self.u64(value);
        } else {
            self.u32(u32::try_from(value).unwrap_or(u32::MAX));
        }
    }

    /// A chunk's offset into the samples, to be moved to its place in the
    /// file by [`Moov::rebase`].
    fn chunk_offset(&mut self, offset: u64, wide: bool) {
        self.chunk_offsets.push(self.out.len());
        self.time(offset, wide);
    }

    fn matrix(&mut self) {
        for value in [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(value);
        }
    }

    fn finish(self) -> Result<Moov, ReplayError> {
        if self.overflow || !self.open.is_empty() {
            return Err(ReplayError::Invalid("a box is larger than 4 GiB"));
        }
        Ok(Moov {
            bytes: self.out,
            chunk_offsets: self.chunk_offsets,
        })
    }
}

/// A `moov` whose chunk offsets count from the first sample.
struct Moov {
    bytes: Vec<u8>,
    /// Where each chunk offset is in `bytes`.
    chunk_offsets: Vec<usize>,
}

impl Moov {
    /// Moves every chunk offset `base` bytes on, to where the samples start
    /// in the file; each is 64 bits when `wide`.
    fn rebase(&mut self, base: u64, wide: bool) -> Result<(), ReplayError> {
        const TOO_FAR: ReplayError = ReplayError::Invalid("a chunk offset is past 4 GiB");
        let width = if wide { 8 } else { 4 };
        for &at in &self.chunk_offsets {
            let field = self
                .bytes
                .get_mut(at..at + width)
                .ok_or(ReplayError::Invalid("a chunk offset is out of place"))?;
            let mut value = [0; 8];
            value[8 - width..].copy_from_slice(field);
            let moved = u64::from_be_bytes(value)
                .checked_add(base)
                .ok_or(TOO_FAR)?
                .to_be_bytes();
            let (high, low) = moved.split_at(8 - width);
            if high.iter().any(|&byte| byte != 0) {
                return Err(TOO_FAR);
            }
            field.copy_from_slice(low);
        }
        Ok(())
    }
}

fn ftyp() -> Vec<u8> {
    let mut boxes = Boxes::new();
    boxes.begin(*b"ftyp");
    boxes.bytes(b"isom");
    boxes.u32(0x200);
    for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
        boxes.bytes(brand);
    }
    boxes.end();
    boxes.out
}

/// The `moov`, with chunk offsets from the first sample, in 64 bits when
/// `wide`.
fn moov(
    configs: &[AvcConfig],
    video: &Track,
    audio: Option<&Track>,
    wide: bool,
) -> Result<Moov, ReplayError> {
    let video_ms = video.presented(VIDEO_TIMESCALE);
    let audio_ms = audio.map_or(0, |audio| audio.presented(AUDIO_TIMESCALE));
    let movie = video_ms.max(audio_ms);
    // Version 0's all-ones duration means "unknown" (ISO/IEC 14496-12,
    // 8.2.2.3, 8.3.2.3, 8.4.2.3): a duration that long takes version 1.
    let long = movie >= u64::from(u32::MAX);
    let mut boxes = Boxes::new();
    boxes.begin(*b"moov");
    boxes.begin_full(*b"mvhd", u8::from(long), 0);
    boxes.time(0, long);
    boxes.time(0, long);
    boxes.u32(MOVIE_TIMESCALE);
    boxes.time(movie, long);
    boxes.u32(0x0001_0000);
    boxes.u16(0x0100);
    boxes.bytes(&[0; 10]);
    boxes.matrix();
    boxes.bytes(&[0; 24]);
    boxes.u32(if audio.is_some() { 3 } else { 2 });
    boxes.end();
    let (width, height) = configs
        .first()
        .map_or((0, 0), |config| (config.width, config.height));
    track(
        &mut boxes,
        &TrackKind::Video {
            configs,
            width,
            height,
        },
        video,
        wide,
    );
    if let Some(audio) = audio {
        track(&mut boxes, &TrackKind::Audio, audio, wide);
    }
    boxes.end();
    boxes.finish()
}

fn ticks_to_movie(ticks: u64, timescale: u32) -> u64 {
    u64::try_from(u128::from(ticks) * u128::from(MOVIE_TIMESCALE) / u128::from(timescale))
        .unwrap_or(u64::MAX)
}

enum TrackKind<'a> {
    Video {
        configs: &'a [AvcConfig],
        width: u16,
        height: u16,
    },
    Audio,
}

fn track(boxes: &mut Boxes, kind: &TrackKind<'_>, track: &Track, wide: bool) {
    let (id, timescale, handler, name): (u32, u32, &[u8; 4], &[u8]) = match kind {
        TrackKind::Video { .. } => (1, VIDEO_TIMESCALE, b"vide", b"VideoHandler\0"),
        TrackKind::Audio => (2, AUDIO_TIMESCALE, b"soun", b"SoundHandler\0"),
    };
    let media = track.duration();
    let total = track.presented(timescale);
    // As in the `mvhd`: all ones in version 0 is an unknown duration.
    let long = total >= u64::from(u32::MAX) || media >= u64::from(u32::MAX);
    boxes.begin(*b"trak");
    // Enabled, in the movie.
    boxes.begin_full(*b"tkhd", u8::from(long), 0x3);
    boxes.time(0, long);
    boxes.time(0, long);
    boxes.u32(id);
    boxes.u32(0);
    boxes.time(total, long);
    boxes.bytes(&[0; 8]);
    boxes.u16(0);
    boxes.u16(0);
    boxes.u16(if matches!(kind, TrackKind::Audio) {
        0x0100
    } else {
        0
    });
    boxes.u16(0);
    boxes.matrix();
    let (width, height) = match kind {
        TrackKind::Video { width, height, .. } => (*width, *height),
        TrackKind::Audio => (0, 0),
    };
    boxes.u32(u32::from(width) << 16);
    boxes.u32(u32::from(height) << 16);
    boxes.end();
    if !track.edits.is_empty() {
        edit_list(boxes, &track.edits);
    }
    boxes.begin(*b"mdia");
    boxes.begin_full(*b"mdhd", u8::from(long), 0);
    boxes.time(0, long);
    boxes.time(0, long);
    boxes.u32(timescale);
    boxes.time(media, long);
    // `und`, packed as three 5-bit letters.
    boxes.u16(0x55c4);
    boxes.u16(0);
    boxes.end();
    boxes.begin_full(*b"hdlr", 0, 0);
    boxes.u32(0);
    boxes.bytes(handler);
    boxes.bytes(&[0; 12]);
    boxes.bytes(name);
    boxes.end();
    boxes.begin(*b"minf");
    match kind {
        TrackKind::Video { .. } => {
            boxes.begin_full(*b"vmhd", 0, 1);
            boxes.bytes(&[0; 8]);
            boxes.end();
        }
        TrackKind::Audio => {
            boxes.begin_full(*b"smhd", 0, 0);
            boxes.u32(0);
            boxes.end();
        }
    }
    boxes.begin(*b"dinf");
    boxes.begin_full(*b"dref", 0, 0);
    boxes.u32(1);
    // The samples are in this file.
    boxes.begin_full(*b"url ", 0, 1);
    boxes.end();
    boxes.end();
    boxes.end();
    boxes.begin(*b"stbl");
    boxes.begin_full(*b"stsd", 0, 0);
    match kind {
        TrackKind::Video { configs, .. } => {
            boxes.u32(u32::try_from(configs.len()).unwrap_or(u32::MAX));
            for config in *configs {
                avc1(boxes, config);
            }
        }
        TrackKind::Audio => {
            boxes.u32(1);
            opus(boxes);
        }
    }
    boxes.end();
    sample_tables(boxes, track, wide, matches!(kind, TrackKind::Video { .. }));
    boxes.end();
    boxes.end();
    boxes.end();
    boxes.end();
}

/// The `edts` and its `elst`: an empty edit's media time is -1, and every
/// edit plays at rate 1.
fn edit_list(boxes: &mut Boxes, edits: &[Edit]) {
    let max = u64::from(u32::MAX >> 1);
    let long = edits.iter().any(|edit| {
        edit.duration > u64::from(u32::MAX) || edit.media_time.is_some_and(|time| time > max)
    });
    boxes.begin(*b"edts");
    boxes.begin_full(*b"elst", u8::from(long), 0);
    boxes.u32(u32::try_from(edits.len()).unwrap_or(u32::MAX));
    for edit in edits {
        boxes.time(edit.duration, long);
        match edit.media_time {
            Some(time) => boxes.time(time, long),
            None if long => boxes.u64(u64::MAX),
            None => boxes.u32(u32::MAX),
        }
        boxes.u32(0x0001_0000);
    }
    boxes.end();
    boxes.end();
}

fn sample_tables(boxes: &mut Boxes, track: &Track, wide: bool, sync_table: bool) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &duration in &track.durations {
        match runs.last_mut() {
            Some((count, delta)) if *delta == duration => *count += 1,
            _ => runs.push((1, duration)),
        }
    }
    boxes.begin_full(*b"stts", 0, 0);
    boxes.u32(u32::try_from(runs.len()).unwrap_or(u32::MAX));
    for (count, delta) in runs {
        boxes.u32(count);
        boxes.u32(delta);
    }
    boxes.end();
    if sync_table {
        boxes.begin_full(*b"stss", 0, 0);
        boxes.u32(u32::try_from(track.syncs.len()).unwrap_or(u32::MAX));
        for &sync in &track.syncs {
            boxes.u32(sync);
        }
        boxes.end();
    }
    let mut stsc: Vec<(u32, u32, u32)> = Vec::new();
    for (index, chunk) in track.chunks.iter().enumerate() {
        if stsc
            .last()
            .is_none_or(|&(_, samples, config)| (samples, config) != (chunk.samples, chunk.config))
        {
            stsc.push((
                u32::try_from(index + 1).unwrap_or(u32::MAX),
                chunk.samples,
                chunk.config,
            ));
        }
    }
    boxes.begin_full(*b"stsc", 0, 0);
    boxes.u32(u32::try_from(stsc.len()).unwrap_or(u32::MAX));
    for (first, samples, config) in stsc {
        boxes.u32(first);
        boxes.u32(samples);
        boxes.u32(config);
    }
    boxes.end();
    boxes.begin_full(*b"stsz", 0, 0);
    boxes.u32(0);
    boxes.u32(u32::try_from(track.sizes.len()).unwrap_or(u32::MAX));
    for &size in &track.sizes {
        boxes.u32(size);
    }
    boxes.end();
    boxes.begin_full(if wide { *b"co64" } else { *b"stco" }, 0, 0);
    boxes.u32(u32::try_from(track.chunks.len()).unwrap_or(u32::MAX));
    for chunk in &track.chunks {
        boxes.chunk_offset(chunk.offset, wide);
    }
    boxes.end();
}

fn avc1(boxes: &mut Boxes, config: &AvcConfig) {
    boxes.begin(*b"avc1");
    boxes.bytes(&[0; 6]);
    boxes.u16(1);
    boxes.bytes(&[0; 16]);
    boxes.u16(config.width);
    boxes.u16(config.height);
    boxes.u32(0x0048_0000);
    boxes.u32(0x0048_0000);
    boxes.u32(0);
    boxes.u16(1);
    boxes.bytes(&[0; 32]);
    boxes.u16(0x0018);
    boxes.u16(0xffff);
    boxes.begin(*b"avcC");
    boxes.u8(1);
    boxes.bytes(&config.sps[1..4]);
    // Four-byte NAL lengths.
    boxes.u8(0xff);
    boxes.u8(0xe1);
    boxes.u16(u16::try_from(config.sps.len()).unwrap_or(u16::MAX));
    boxes.bytes(&config.sps);
    boxes.u8(1);
    boxes.u16(u16::try_from(config.pps.len()).unwrap_or(u16::MAX));
    boxes.bytes(&config.pps);
    if matches!(config.sps[1], 100 | 110 | 122 | 144)
        && let Some(info) = parse_sps(&config.sps)
    {
        let field = |value: u32, mask: u8| u8::try_from(value).unwrap_or_default() & mask;
        boxes.u8(0xfc | field(info.chroma_format_idc, 0x3));
        boxes.u8(0xf8 | field(info.bit_depth_luma_minus8, 0x7));
        boxes.u8(0xf8 | field(info.bit_depth_chroma_minus8, 0x7));
        boxes.u8(0);
    }
    boxes.end();
    boxes.end();
}

fn opus(boxes: &mut Boxes) {
    boxes.begin(*b"Opus");
    boxes.bytes(&[0; 6]);
    boxes.u16(1);
    boxes.bytes(&[0; 8]);
    boxes.u16(2);
    boxes.u16(16);
    boxes.u16(0);
    boxes.u16(0);
    boxes.u32(AUDIO_TIMESCALE << 16);
    boxes.begin(*b"dOps");
    boxes.u8(0);
    boxes.u8(2);
    boxes.u16(OPUS_PRE_SKIP);
    boxes.u32(AUDIO_TIMESCALE);
    boxes.u16(0);
    boxes.u8(0);
    boxes.end();
    boxes.end();
}

// ---- Serving ----------------------------------------------------------------

/// A muxed replay: its header, then the spool's samples as they are.
#[derive(Debug)]
pub struct Replay {
    header: Bytes,
    samples: File,
    samples_len: u64,
}

impl Replay {
    /// The whole file's length in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.header.len() as u64 + self.samples_len
    }

    /// Whether the file is empty; a replay never is.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The file, chunk by chunk, read off the async worker.
    pub fn into_stream(self) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
        let Self {
            header,
            samples,
            samples_len,
        } = self;
        let samples = Arc::new(samples);
        futures_util::stream::unfold((Some(header), 0_u64), move |(header, position)| {
            let samples = Arc::clone(&samples);
            async move {
                if let Some(header) = header {
                    return Some((Ok(header), (None, position)));
                }
                if position >= samples_len {
                    return None;
                }
                let want = usize::try_from((samples_len - position).min(READ_CHUNK as u64))
                    .unwrap_or(READ_CHUNK);
                let read = tokio::task::spawn_blocking(move || {
                    let mut chunk = vec![0; want];
                    samples.read_exact_at(&mut chunk, position).map(|()| chunk)
                })
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)));
                match read {
                    Ok(chunk) => Some((Ok(Bytes::from(chunk)), (None, position + want as u64))),
                    // Ends the body after the error.
                    Err(error) => Some((Err(error), (None, samples_len))),
                }
            }
        })
    }
}

#[cfg(test)]
#[path = "../tests/support/mp4.rs"]
mod mp4;

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;

    use super::mp4::{Mp4, avcc_units};
    use super::*;

    /// A Baseline SPS for 1440x900: 90 by 57 macroblocks, the bottom 12
    /// lines cropped.
    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x29, 0xda, 0x01, 0x68, 0x1c, 0xfe, 0x74];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-replay-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }

        fn spool(&self) -> PathBuf {
            self.0.join("spool")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn annex_b(units: &[&[u8]]) -> Vec<u8> {
        let mut stream = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            // Both start code lengths, and a trailing zero to drop.
            if index % 2 == 0 {
                stream.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                stream.extend_from_slice(&[0, 0, 1]);
            }
            stream.extend_from_slice(unit);
            if index == 0 {
                stream.push(0);
            }
        }
        stream
    }

    fn idr(seed: u8) -> Vec<u8> {
        vec![0x65, 0x88, seed, 0x10, 0x20]
    }

    fn delta(seed: u8) -> Vec<u8> {
        vec![0x41, 0x9a, seed, 0x30]
    }

    fn keyframe(ts_us: u64, seed: u8) -> StreamFrame {
        StreamFrame::Video {
            ts_us,
            keyframe: true,
            h264: annex_b(&[&[0x09, 0xf0], SPS, PPS, &[0x06, 0x05, 0x01], &idr(seed)]),
        }
    }

    fn deltaframe(ts_us: u64, seed: u8) -> StreamFrame {
        StreamFrame::Video {
            ts_us,
            keyframe: false,
            h264: annex_b(&[&[0x09, 0x30], &delta(seed)]),
        }
    }

    fn audio(ts_us: u64, seed: u8) -> StreamFrame {
        StreamFrame::Audio {
            ts_us,
            opus: vec![0xfc, seed, seed, seed],
        }
    }

    async fn bytes(replay: Replay) -> Vec<u8> {
        let len = replay.len();
        let mut stream = std::pin::pin!(replay.into_stream());
        let mut file = Vec::new();
        while let Some(chunk) = stream.next().await {
            file.extend_from_slice(&chunk.expect("reads"));
        }
        assert_eq!(file.len() as u64, len);
        file
    }

    #[test]
    fn annex_b_splits_on_both_start_codes_and_drops_trailing_zeros() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3, 0, 0,
        ];
        let units: Vec<&[u8]> = annex_b_units(&stream).collect();
        assert_eq!(units, [&[0x67, 1][..], &[0x68, 2], &[0x65, 3]]);
        assert_eq!(annex_b_units(&[1, 2, 3]).count(), 0);
        assert_eq!(annex_b_units(&[0, 0, 1]).count(), 0);
    }

    #[test]
    fn the_sps_gives_the_cropped_picture_size() {
        let info = parse_sps(SPS).expect("parses");
        assert_eq!((info.width, info.height), (1440, 900));
        assert_eq!(info.chroma_format_idc, 1);
        assert_eq!(parse_sps(&[0x67, 0x42]), None);
        assert_eq!(parse_sps(&[0x67, 0x42, 0xc0, 0x29, 0, 0, 0, 0, 0]), None);
    }

    #[tokio::test]
    async fn a_recording_muxes_into_a_fast_start_mp4_with_both_tracks() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let tap = recorder.tap();
        // All in a burst by the host's clock, as the guest's times say.
        let now = Instant::now();
        let record = |frame| tap.record_at(frame, now);
        // Before the first keyframe: dropped, audio included.
        record(deltaframe(900, 1));
        record(audio(950, 1));
        record(keyframe(1_000, 2));
        record(audio(1_000, 3));
        record(audio(21_000, 4));
        record(deltaframe(41_000, 5));
        // Silence in the audio, after 40 ms of it.
        record(audio(81_000, 6));
        record(deltaframe(81_000, 7));
        record(keyframe(121_000, 8));
        let file = bytes(recorder.snapshot_at(now).await.expect("muxes")).await;

        let mp4 = Mp4::parse(&file);
        assert_eq!(mp4.top_level(), ["ftyp", "moov", "mdat"]);
        let video = mp4.track("vide");
        assert_eq!(video.timescale, VIDEO_TIMESCALE);
        let avc = video.avc.as_ref().expect("an avc1 entry");
        assert_eq!((avc.width, avc.height), (1440, 900));
        assert_eq!(
            (avc.profile, avc.compatibility, avc.level),
            (0x42, 0xc0, 0x29)
        );
        assert_eq!((avc.sps.as_slice(), avc.pps.as_slice()), (SPS, PPS));
        assert_eq!(video.durations, [3600, 3600, 3600, 3000]);
        assert_eq!(video.syncs, Some(vec![1, 4]));
        let samples = video.samples(&file);
        // SEI and slices, length-prefixed; no SPS, PPS or delimiters.
        let expected: [Vec<Vec<u8>>; 4] = [
            vec![vec![0x06, 0x05, 0x01], idr(2)],
            vec![delta(5)],
            vec![delta(7)],
            vec![vec![0x06, 0x05, 0x01], idr(8)],
        ];
        for (sample, units) in samples.iter().zip(expected) {
            assert_eq!(avcc_units(sample), units);
        }

        let sound = mp4.track("soun");
        assert_eq!(sound.timescale, AUDIO_TIMESCALE);
        assert_eq!(sound.opus, Some((2, OPUS_PRE_SKIP, 48_000, 0, 0)));
        // Every packet lasts its 20 ms; the silence is an empty edit, after
        // which the third packet plays from its place in the media.
        assert_eq!(sound.durations, [960, 960, 960]);
        assert_eq!(sound.samples(&file).len(), 3);
        assert_eq!(sound.samples(&file)[2], [0xfc, 6, 6, 6]);
        assert_eq!(
            sound.edits,
            Some(vec![(40, Some(0)), (40, None), (20, Some(1920))])
        );
        assert_eq!(video.edits, None);
    }

    /// A spool fed straight from a tap, each frame taken as it comes, as
    /// the spool thread would.
    struct Direct {
        dir: Dir,
        spool: Spool,
        tap: ReplayTap,
        receiver: mpsc::Receiver<TapMessage>,
    }

    impl Direct {
        fn new() -> Self {
            let dir = Dir::new();
            std::fs::create_dir(dir.spool()).expect("mkdir");
            let spool = Spool::create(&dir.spool(), MAX_REPLAY_BYTES).expect("creates");
            let (sender, receiver) = mpsc::channel(TAP_QUEUE);
            let tap = ReplayTap {
                segment: Arc::new(Segment {
                    id: 1,
                    ended: OnceLock::new(),
                }),
                sender,
                gap: AtomicBool::new(false),
            };
            Self {
                dir,
                spool,
                tap,
                receiver,
            }
        }

        fn record(&mut self, frame: StreamFrame) {
            self.tap.record(frame);
            while let Ok(message) = self.receiver.try_recv() {
                self.spool.take(message);
            }
            self.spool.flush(Instant::now());
        }

        /// Frames are dropped, as a full queue drops them.
        fn drop_frames(&self) {
            self.tap.gap.store(true, Ordering::Relaxed);
        }

        async fn video_samples(&mut self) -> Vec<Vec<u8>> {
            let replay = self
                .spool
                .snapshot(Instant::now())
                .expect("snapshot")
                .mux()
                .expect("muxes");
            let file = bytes(replay).await;
            let mp4 = Mp4::parse(&file);
            mp4.track("vide")
                .samples(&file)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect()
        }
    }

    fn config(width: u16, height: u16) -> StreamFrame {
        StreamFrame::Config {
            viewport: hotseat_proto::Viewport {
                width,
                height,
                dpr: 1.0,
            },
            video_codec: "avc1.42c029".to_owned(),
            audio_codec: "opus".to_owned(),
            mode: hotseat_proto::SeatMode::Agent,
        }
    }

    #[tokio::test]
    async fn frames_dropped_before_a_screen_size_hold_video_until_a_keyframe() {
        let mut direct = Direct::new();
        direct.record(keyframe(0, 1));
        // The frames dropped right before the screen's new size held the
        // video the next delta needs.
        direct.drop_frames();
        direct.record(config(1440, 900));
        direct.record(deltaframe(33_000, 2));
        direct.record(keyframe(66_000, 3));
        direct.record(deltaframe(99_000, 4));
        let samples = direct.video_samples().await;
        assert_eq!(samples.len(), 3);
        assert_eq!(avcc_units(&samples[1]).last(), Some(&idr(3)));
    }

    #[tokio::test]
    async fn frames_after_refused_parameter_sets_wait_for_a_usable_keyframe() {
        let mut direct = Direct::new();
        direct.record(keyframe(0, 1));
        direct.record(deltaframe(33_000, 2));
        // Parameter sets no sample entry can hold, and the deltas that
        // depend on them.
        let refused = StreamFrame::Video {
            ts_us: 66_000,
            keyframe: true,
            h264: annex_b(&[&[0x67, 0x42], PPS, &idr(3)]),
        };
        direct.record(refused);
        direct.record(deltaframe(99_000, 4));
        direct.record(deltaframe(132_000, 5));
        direct.record(keyframe(165_000, 6));
        let samples = direct.video_samples().await;
        assert_eq!(samples.len(), 3);
        assert_eq!(avcc_units(&samples[1]), [delta(2)]);
        assert_eq!(avcc_units(&samples[2]).last(), Some(&idr(6)));
    }

    #[tokio::test]
    async fn a_failed_write_keeps_what_was_recorded() {
        let mut direct = Direct::new();
        direct.record(keyframe(0, 1));
        direct.record(deltaframe(33_000, 2));
        // The disk refuses the next index record, after its sample.
        direct.spool.index = File::open(direct.dir.spool().join("index")).expect("opens");
        direct.record(deltaframe(66_000, 3));
        direct.record(keyframe(99_000, 4));
        let samples = direct.video_samples().await;
        assert_eq!(samples.len(), 2);
        assert_eq!(avcc_units(&samples[1]), [delta(2)]);
    }

    #[test]
    fn opus_packets_on_time_play_back_to_back_and_silence_is_an_empty_edit() {
        assert_eq!(opus_edits(&[]), []);
        // Within half a packet of on time.
        assert_eq!(opus_edits(&[0, 20_300, 39_800, 60_000]), []);
        let empty = |duration| Edit {
            duration,
            media_time: None,
        };
        let media = |duration, media_time| Edit {
            duration,
            media_time: Some(media_time),
        };
        assert_eq!(
            opus_edits(&[10_000, 30_000, 100_000]),
            [empty(10), media(40, 0), empty(50), media(20, 1920)]
        );
    }

    #[tokio::test]
    async fn a_resumed_seat_continues_the_same_replay_in_order() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        // All in a burst by the host's clock, as the guest's times say.
        let now = Instant::now();
        let first = recorder.tap();
        first.record_at(keyframe(5_000_000, 1), now);
        first.record_at(deltaframe(5_040_000, 2), now);
        first.end_at(now);
        drop(first);
        // The restored guest's clock starts over; its first frames before a
        // keyframe can't be decoded.
        let second = recorder.tap();
        second.record_at(deltaframe(10, 3), now);
        second.record_at(keyframe(20, 4), now);
        second.record_at(audio(60_020, 5), now);
        let file = bytes(recorder.snapshot_at(now).await.expect("muxes")).await;
        let mp4 = Mp4::parse(&file);
        let video = mp4.track("vide");
        assert_eq!(video.durations, [3600, 3600, 3000]);
        assert_eq!(video.syncs, Some(vec![1, 3]));
        let sound = mp4.track("soun");
        // The audio starts 60 ms into the second segment, which starts one
        // gap after the first one's last frame, 40 ms in.
        assert_eq!(sound.edits, Some(vec![(40 + 40 + 60, None), (20, Some(0))]));
    }

    fn secs(seconds: u64) -> std::time::Duration {
        std::time::Duration::from_secs(seconds)
    }

    /// The video's sample durations, and how long the movie and its video
    /// play in milliseconds, of `recorder`'s replay as it is at `now`.
    async fn timing(recorder: &ReplayRecorder, now: Instant) -> (Vec<u32>, u64, u64) {
        let file = bytes(recorder.snapshot_at(now).await.expect("muxes")).await;
        let mp4 = Mp4::parse(&file);
        let video = mp4.track("vide");
        (video.durations, mp4.duration_ms(), video.presented_ms)
    }

    #[tokio::test]
    async fn a_still_screen_shows_its_last_picture_until_now() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(config(1440, 900), start);
        tap.record_at(keyframe(7_000, 1), start);
        // The guest sends nothing more while the screen stays still.
        assert_eq!(
            timing(&recorder, start + secs(10)).await,
            (vec![10 * VIDEO_TIMESCALE], 10_000, 10_000)
        );
        // Changes after a while each show until the next.
        tap.record_at(deltaframe(12_007_000, 2), start + secs(12));
        assert_eq!(
            timing(&recorder, start + secs(15)).await,
            (
                vec![12 * VIDEO_TIMESCALE, 3 * VIDEO_TIMESCALE],
                15_000,
                15_000
            )
        );
        // The last picture shows a frame's time at least, however late
        // the host's clock has it.
        assert_eq!(
            timing(&recorder, start + secs(1)).await.0,
            [12 * VIDEO_TIMESCALE, LAST_VIDEO_TICKS]
        );
    }

    #[tokio::test]
    async fn a_paused_seats_time_is_never_in_its_replay() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let first = recorder.tap();
        first.record_at(config(1440, 900), start);
        first.record_at(keyframe(5_000_000, 1), start);
        // Still for 5 s, then paused for a minute.
        first.end_at(start + secs(5));
        drop(first);
        assert_eq!(
            timing(&recorder, start + secs(65)).await,
            (vec![5 * VIDEO_TIMESCALE], 5_000, 5_000)
        );

        // Resumed: until its first keyframe, the replay still ends where
        // the pause began.
        let second = recorder.tap();
        second.record_at(config(1440, 900), start + secs(65));
        assert_eq!(timing(&recorder, start + secs(66)).await.1, 5_000);
        // Its clock starts over, and its first picture follows the last
        // one's 5 s; it shows for 3 s more.
        second.record_at(keyframe(20, 2), start + secs(65));
        let (durations, movie, video) = timing(&recorder, start + secs(68)).await;
        assert_eq!(
            durations,
            [5 * VIDEO_TIMESCALE, 3 * VIDEO_TIMESCALE],
            "the minute paused isn't in it"
        );
        assert_eq!((movie, video), (8_000, 8_000));
        // Ended, the replay keeps that length however long after it's
        // fetched.
        second.end_at(start + secs(68));
        assert_eq!(timing(&recorder, start + secs(600)).await.1, 8_000);
    }

    #[tokio::test]
    async fn a_picture_shown_longer_than_stts_holds_lasts_as_long_as_it_can() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(keyframe(0, 1), start);
        let longest = u64::from(u32::MAX) * 1000 / u64::from(VIDEO_TIMESCALE);
        assert_eq!(
            timing(&recorder, start + secs(20 * 3600)).await,
            (vec![u32::MAX], longest, longest)
        );
    }

    /// 13 hours: a picture shown that long fits in `stts`, just.
    const THIRTEEN_HOURS: u64 = 13 * 3600;

    #[tokio::test]
    async fn a_video_longer_than_32_bits_of_its_ticks_has_a_version_1_media_header() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(keyframe(0, 1), start);
        tap.record_at(
            deltaframe(THIRTEEN_HOURS * 1_000_000, 2),
            start + secs(THIRTEEN_HOURS),
        );
        // Two pictures of 13 hours: more 90 kHz ticks than 32 bits hold,
        // which the reader takes only from a version 1 `mdhd`.
        let shown = THIRTEEN_HOURS * u64::from(VIDEO_TIMESCALE);
        let (durations, movie, video) = timing(&recorder, start + secs(2 * THIRTEEN_HOURS)).await;
        assert_eq!(
            durations,
            [u32::try_from(shown).expect("fits"); 2],
            "{} ticks in all",
            2 * shown
        );
        assert!(2 * shown > u64::from(u32::MAX));
        assert_eq!(
            (movie, video),
            (2 * THIRTEEN_HOURS * 1000, 2 * THIRTEEN_HOURS * 1000)
        );
    }

    #[tokio::test]
    async fn a_movie_longer_than_32_bits_of_milliseconds_has_version_1_headers() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(keyframe(0, 0), start);
        // A picture every 13 hours for 53 days: longer than 32 bits of
        // milliseconds, which the reader takes only from version 1 `mvhd`
        // and `tkhd` boxes.
        let pictures = 100_u64;
        for n in 1..pictures {
            let at = n * THIRTEEN_HOURS;
            tap.record_at(deltaframe(at * 1_000_000, 1), start + secs(at));
        }
        let last = (pictures - 1) * THIRTEEN_HOURS;
        let (durations, movie, video) = timing(&recorder, start + secs(last + 10)).await;
        assert_eq!(durations.len(), 100);
        assert_eq!(durations.last(), Some(&(10 * VIDEO_TIMESCALE)));
        let expected_ms = (last + 10) * 1000;
        assert!(expected_ms > u64::from(u32::MAX));
        assert_eq!((movie, video), (expected_ms, expected_ms));
    }

    /// A spool limit with room for a first keyframe, its SEI and IDR units
    /// length-prefixed and its index record, and not for another picture.
    fn first_picture_only() -> u64 {
        let keyframe = 4 + 3 + 4 + idr(1).len();
        (keyframe + INDEX_RECORD + 4) as u64
    }

    #[tokio::test]
    async fn a_spool_filling_while_the_screen_is_still_keeps_the_still_time() {
        let dir = Dir::new();
        let limit = first_picture_only();
        let recorder = ReplayRecorder::with_limit(&dir.spool(), limit).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(keyframe(0, 1), start);
        // Still for 5 minutes, then a change that no longer fits.
        tap.record_at(deltaframe(300_000_000, 2), start + secs(300));
        let expected = (vec![300 * VIDEO_TIMESCALE], 300_000, 300_000);
        assert_eq!(timing(&recorder, start + secs(301)).await, expected);
        // The replay ends where recording stopped, however long the Seat
        // runs on.
        assert_eq!(timing(&recorder, start + secs(3600)).await, expected);
    }

    #[tokio::test]
    async fn a_spool_filling_at_a_resumed_seats_first_picture_keeps_the_time_before() {
        let dir = Dir::new();
        let limit = first_picture_only();
        let recorder = ReplayRecorder::with_limit(&dir.spool(), limit).expect("creates");
        let start = Instant::now();
        let first = recorder.tap();
        first.record_at(keyframe(0, 1), start);
        // Still for a minute, then paused.
        first.end_at(start + secs(60));
        drop(first);
        // Resumed, its first keyframe no longer fits.
        let second = recorder.tap();
        second.record_at(keyframe(0, 2), start + secs(600));
        let expected = (vec![60 * VIDEO_TIMESCALE], 60_000, 60_000);
        assert_eq!(timing(&recorder, start + secs(601)).await, expected);
        assert_eq!(timing(&recorder, start + secs(3600)).await, expected);
    }

    #[tokio::test]
    async fn a_still_screens_end_follows_its_last_picture_not_its_first() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let start = Instant::now();
        let tap = recorder.tap();
        tap.record_at(keyframe(0, 1), start);
        // The guest's clock runs a second fast over the hour: its last
        // picture is at 3601 s, though it arrived at 3600 s.
        tap.record_at(deltaframe(3_601_000_000, 2), start + secs(3600));
        // Still for 10 s after it: the drift before doesn't eat into that.
        let (durations, ..) = timing(&recorder, start + secs(3610)).await;
        assert_eq!(durations, [3601 * VIDEO_TIMESCALE, 10 * VIDEO_TIMESCALE]);
    }

    #[tokio::test]
    async fn no_video_yet_is_an_empty_replay() {
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let tap = recorder.tap();
        tap.record(deltaframe(1, 1));
        tap.record(audio(2, 2));
        assert!(matches!(recorder.snapshot().await, Err(ReplayError::Empty)));
        tap.record(keyframe(3, 3));
        assert!(recorder.snapshot().await.is_ok());
    }

    #[tokio::test]
    async fn the_spool_stops_at_its_limit_and_keeps_what_it_has() {
        let dir = Dir::new();
        let limit = 4096;
        let recorder = ReplayRecorder::with_limit(&dir.spool(), limit).expect("creates");
        let tap = recorder.tap();
        tap.record(keyframe(0, 0));
        for frame in 1..1000_u64 {
            tap.record(deltaframe(frame * 33_333, 1));
            tap.record(audio(frame * 20_000, 2));
        }
        let file = bytes(recorder.snapshot().await.expect("muxes")).await;
        let samples = std::fs::metadata(dir.spool().join("samples"))
            .expect("spool")
            .len();
        let index = std::fs::metadata(dir.spool().join("index"))
            .expect("spool")
            .len();
        assert!(samples + index <= limit, "{samples} + {index}");
        let mp4 = Mp4::parse(&file);
        let kept = mp4.track("vide").samples(&file).len();
        assert!(kept > 10, "{kept}");
        // More frames after it filled are dropped, quietly, and the replay
        // ends at its last picture however long the Seat runs on.
        tap.record(keyframe(99_000_000, 9));
        let later = Instant::now() + std::time::Duration::from_secs(3600);
        let again = bytes(recorder.snapshot_at(later).await.expect("muxes")).await;
        let video = Mp4::parse(&again).track("vide");
        assert_eq!(video.samples(&again).len(), kept);
        assert_eq!(video.durations.last(), Some(&LAST_VIDEO_TICKS));
    }

    #[tokio::test]
    async fn the_spool_is_private_and_goes_with_the_recorder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("exists")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&dir.spool()), 0o700);
        assert_eq!(mode(&dir.spool().join("samples")), 0o600);
        assert_eq!(mode(&dir.spool().join("index")), 0o600);
        drop(recorder);
        assert!(!dir.spool().exists());

        let recorder = ReplayRecorder::create(&dir.spool()).expect("creates");
        recorder.discard().await;
        assert!(!dir.spool().exists());
    }
}
