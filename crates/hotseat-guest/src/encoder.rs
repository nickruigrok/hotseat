//! Turns the shell's frames and the Seat's speaker into stream frames.
//!
//! - An idle screen sends nothing.
//! - Small or infrequent changes (typing, clicks, menus) send lossless
//!   WebP tiles of just the damage, so text stays sharp.
//! - Motion (a quarter of the screen or more, or 4 sizeable updates
//!   within half a second) sends whole H.264 frames; 100 ms after it stops,
//!   lossless tiles of the whole screen make text crisp again, one band of
//!   rows at a time. A frame that arrives between bands goes first, and
//!   the refresh resumes where it stopped unless that frame was motion.
//!   A blinking caret or a spinner never counts as motion.
//! - A recorded Seat sends every change as H.264, small ones too, since its
//!   replay keeps the video alone; the crisp tile still follows for
//!   viewers.
//! - A screen drawn at 2x moves as H.264 at 1x, each pixel the mean of the
//!   four drawn for it: a quarter of the pixels to encode, send and decode
//!   while it moves. The crisp tiles after it are at 2x.
//! - Once the crisp refresh is out, the encoder lets go of the frame.
//! - `OpenH264`, and the reference frames it holds, is let go once no
//!   video was sent for [`VIDEO_RELEASE`], and started again, from a
//!   keyframe, by the next motion.
//! - Audio sends 20 ms Opus packets, and nothing while the speaker is
//!   silent.
//!
//! [`EncoderPipeline`] runs both on their own thread, fed by a queue of two
//! frames: a slow link drops stale frames instead of building lag.

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, at, bounded, never, select};
use hotseat_proto::{MAX_PAYLOAD_LEN, StreamFrame};
use image_webp::{ColorType, WebPEncoder};
use openh264::Timestamp;
use openh264::encoder::{
    BitRate, Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, FrameType,
    IntraFramePeriod, Profile, QpRange, RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::YUVSource;
use thiserror::Error;
use tiny_skia::Pixmap;

use crate::damage::{DamageTracker, Rect, area_ratio};

/// How long after motion stops the crisp refresh follows.
pub const IDLE_REFRESH: Duration = Duration::from_millis(100);
/// How long after the last video frame `OpenH264` is let go, its tens of
/// megabytes of reference frames with it.
pub const VIDEO_RELEASE: Duration = Duration::from_secs(30);
/// Damage covering this share of the screen or more is motion.
pub const MOTION_AREA: f64 = 0.25;
/// This many sizeable updates within [`MOTION_WINDOW`] is motion:
/// scrolling and dragging, but not typing. A drag at 60 frames a second
/// turns into video on its fourth frame, about 50 ms in.
pub const MOTION_RATE: usize = 4;
/// How recent the updates [`MOTION_RATE`] counts are.
pub const MOTION_WINDOW: Duration = Duration::from_millis(500);
/// An update counts toward [`MOTION_RATE`] only when it damages this many
/// of the screen's pixels (each the square of its scale in buffer pixels)
/// or [`SIZEABLE_SHARE`] of the screen, whichever is fewer: a caret or a
/// spinner never turns the screen into 4:2:0 video.
pub const SIZEABLE_PIXELS: f64 = 10_000.0;
/// See [`SIZEABLE_PIXELS`].
pub const SIZEABLE_SHARE: f64 = 0.01;
/// Interleaved stereo samples in one 20 ms chunk at 48 kHz.
pub const AUDIO_FRAME_SAMPLES: usize = 2 * 960;

const AUDIO_SAMPLE_RATE: u32 = 48_000;
const AUDIO_FRAME_US: u64 = 20_000;
const AUDIO_BITRATE: i32 = 64_000;
/// Samples at or below this magnitude are silence (about -72 dBFS).
const SILENCE_PEAK: u16 = 8;
/// Chunks still sent after sound stops, 100 ms, so the decoder fades out.
pub const AUDIO_HANGOVER: u8 = 5;
/// The largest Opus packet.
const MAX_OPUS_PACKET: usize = 4000;
/// High enough that text stays legible while it scrolls.
const VIDEO_BITRATE: u32 = 25_000_000;
const VIDEO_MAX_FPS: f32 = 60.0;
/// A minimum above 0 keeps `OpenH264`'s screen-content mode from raising
/// it to 26 or more, which blurs text while it moves.
const VIDEO_QP: QpRange = QpRange::new(12, 26);
/// A keyframe every 2 s at 60 fps, so a viewer that lost one recovers
/// without asking.
const VIDEO_INTRA_PERIOD: u32 = 120;
/// `OpenH264`'s threads, at most: one per core the Seat has, up to two, so
/// video never takes every core from the apps and the compositor.
const VIDEO_MAX_THREADS: usize = 2;
/// Upper bound per H.264 slice, enabling `OpenH264`'s multi-threaded
/// `SM_SIZELIMITED_SLICE` path instead of forcing a single slice.
const VIDEO_MAX_SLICE_LEN: u32 = 60_000;
/// The largest frame `OpenH264` encodes, either way round.
const H264_MAX_LONG_SIDE: usize = 3840;
const H264_MAX_SHORT_SIDE: usize = 2160;
/// The smallest frame `OpenH264` encodes, each side once padded to even.
const H264_MIN_SIDE: usize = 16;
/// The largest side of a WebP image.
const WEBP_MAX_SIDE: i32 = 16_383;
/// Payload bytes before a tile's or video frame's data.
const TILE_HEADER: usize = 8;
const VIDEO_HEADER: usize = 9;
/// The rows of each tile of a crisp refresh: between them, a frame that
/// arrived cuts the refresh short.
const REFRESH_BAND: i32 = 256;
/// Frames waiting for the encoder thread; more replace the oldest.
const FRAME_QUEUE: usize = 2;
/// Audio chunks waiting, 80 ms.
const AUDIO_QUEUE: usize = 4;
/// Encoded frames waiting for the I/O thread: few, so none go stale.
const OUTPUT_QUEUE: usize = 4;

/// Why encoding failed.
#[derive(Debug, Error)]
pub enum EncodeError {
    /// `OpenH264` refused the frame.
    #[error("H.264 encoding failed: {0}")]
    H264(#[from] openh264::Error),
    /// The WebP encoder failed.
    #[error("WebP encoding failed: {0}")]
    WebP(#[from] image_webp::EncodingError),
    /// The Opus encoder failed, or couldn't be set up.
    #[error("Opus encoding failed: {0}")]
    Opus(String),
    /// An audio chunk was not 20 ms of 48 kHz stereo.
    #[error("an audio chunk is {AUDIO_FRAME_SAMPLES} samples, not {0}")]
    PcmLength(usize),
    /// An encoded frame is larger than a stream frame may be.
    #[error("an encoded frame of {0} bytes is over the stream's limit")]
    PayloadTooLarge(usize),
    /// The screen is larger than a stream frame can describe.
    #[error("the screen is too large to encode")]
    ScreenTooLarge,
    /// The encoder thread couldn't start.
    #[error("the encoder thread couldn't start: {0}")]
    Thread(#[from] std::io::Error),
}

/// A rendered frame and what changed in it.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// The whole screen, premultiplied RGBA, shared with the renderer.
    pub pixmap: Arc<Pixmap>,
    /// What changed since the previous frame.
    pub damage: Vec<Rect>,
    /// When it was rendered.
    pub at: Instant,
    /// A new viewer starts here: the frame must stand on its own, an H.264
    /// keyframe or tiles, never a delta on frames the viewer never saw.
    pub restart: bool,
    /// The buffer pixels drawn to each of the screen's pixels, 1 or 2: at
    /// 2, video goes at the screen's own size.
    pub scale: i32,
}

/// Encodes frames as WebP tiles or H.264, whichever suits the change.
#[derive(Debug)]
pub struct VideoEncoder {
    /// `None` while let go, after [`VIDEO_RELEASE`] without video.
    h264: Option<H264>,
    /// When the last video frame was encoded.
    last_video: Option<Instant>,
    epoch: Instant,
    /// When the last [`MOTION_RATE`] updates happened, for the update rate.
    recent: VecDeque<Instant>,
    last_motion: Option<Instant>,
    /// The first row the pending crisp refresh has yet to send.
    refresh_row: i32,
    /// The latest frame, kept only while a crisp refresh is pending.
    last_frame: Option<Arc<Pixmap>>,
    last_ts: Option<u64>,
    /// Every change goes out as H.264, for the Seat's replay.
    recording: bool,
}

impl VideoEncoder {
    /// An encoder whose timestamps count from `epoch`.
    ///
    /// # Errors
    ///
    /// [`EncodeError::H264`] when `OpenH264` can't start.
    pub fn new(epoch: Instant) -> Result<Self, EncodeError> {
        Ok(Self {
            h264: Some(H264::new()?),
            last_video: None,
            epoch,
            recent: VecDeque::new(),
            last_motion: None,
            refresh_row: 0,
            last_frame: None,
            last_ts: None,
            recording: false,
        })
    }

    /// Sends every change as H.264 while `on`, small or infrequent ones
    /// too, so a replay made of the video misses none. Switching on makes
    /// the next H.264 frame a keyframe, where a replay can start.
    pub fn set_recording(&mut self, on: bool) {
        if on && !self.recording {
            self.restart_video();
        }
        self.recording = on;
    }

    /// Encodes `frame`: nothing without damage, tiles for small or
    /// infrequent changes, one H.264 frame for motion or while
    /// [recording](VideoEncoder::set_recording).
    ///
    /// # Errors
    ///
    /// When an encoder fails or a frame can't fit the stream; the encoder
    /// then [resyncs](VideoEncoder::resync).
    pub fn encode(&mut self, frame: VideoFrame) -> Result<Vec<StreamFrame>, EncodeError> {
        if frame.restart {
            self.restart_video();
        }
        let damage = coalesce(&frame.pixmap, &frame.damage)?;
        if damage.is_empty() {
            return Ok(Vec::new());
        }
        let at = frame.at;
        while self
            .recent
            .front()
            .is_some_and(|&then| at.saturating_duration_since(then) >= MOTION_WINDOW)
        {
            self.recent.pop_front();
        }
        let share = area_ratio(&damage, frame.pixmap.width(), frame.pixmap.height());
        let pixels = f64::from(frame.pixmap.width()) * f64::from(frame.pixmap.height());
        let sizeable = SIZEABLE_PIXELS * f64::from(frame.scale * frame.scale);
        if share >= SIZEABLE_SHARE || share * pixels >= sizeable {
            // Updates at the same instant would otherwise pile up unbounded.
            if self.recent.len() >= MOTION_RATE {
                self.recent.pop_front();
            }
            self.recent.push_back(at);
        }

        let motion = share >= MOTION_AREA || self.recent.len() >= MOTION_RATE;
        let scale = video_scale(&frame.pixmap, frame.scale);
        let result = if (motion || self.recording)
            && let Some(scale) = scale
        {
            self.last_motion = Some(at);
            self.last_video = Some(at);
            self.refresh_row = 0;
            let ts_us = self.timestamp(at);
            self.video()
                .and_then(|h264| h264.encode(&frame.pixmap, &damage, ts_us, scale))
                .map(Vec::from_iter)
        } else {
            // The picture moves on without the H.264 copy: the next video
            // frame converts the whole screen again.
            if let Some(h264) = &mut self.h264 {
                h264.invalidate();
            }
            tiles(&frame.pixmap, &damage)
        };
        if result.is_err() {
            self.resync(at);
        }
        // Only a pending refresh reads the frame again; otherwise it is the
        // renderer's alone, which then draws the next in place.
        self.last_frame = self.last_motion.is_some().then_some(frame.pixmap);
        result
    }

    /// When [`VideoEncoder::poll_idle_refresh`] has a refresh to send, if
    /// one is pending.
    #[must_use]
    pub fn idle_deadline(&self) -> Option<Instant> {
        self.last_motion.map(|at| at + IDLE_REFRESH)
    }

    /// Once motion has stopped for [`IDLE_REFRESH`], returns lossless
    /// tiles of the next band of [`REFRESH_BAND`] rows of the screen, so
    /// text snaps sharp; nothing otherwise. Every H.264 frame repaints the
    /// whole screen, so the refresh covers all of it, a band per call,
    /// and stays due until the last band is out. Frames encoded between
    /// calls go first: tiles leave the refresh to resume where it stopped,
    /// and motion starts it over.
    ///
    /// # Errors
    ///
    /// When the WebP encoder fails.
    pub fn poll_idle_refresh(&mut self, now: Instant) -> Result<Vec<StreamFrame>, EncodeError> {
        if self.idle_deadline().is_none_or(|deadline| now < deadline) {
            return Ok(Vec::new());
        }
        let Some(frame) = self.last_frame.clone() else {
            self.last_motion = None;
            return Ok(Vec::new());
        };
        let (width, height) = (side(frame.width())?, side(frame.height())?);
        let top = self.refresh_row.min(height);
        let rows = REFRESH_BAND.min(height - top);
        self.refresh_row = top + rows;
        if self.refresh_row >= height {
            self.last_motion = None;
            self.refresh_row = 0;
            self.last_frame = None;
        }
        match Rect::new(0, top, width, rows) {
            Some(band) => tiles(&frame, &[band]),
            None => Ok(Vec::new()),
        }
    }

    /// Makes the next H.264 frame a keyframe and schedules a crisp full
    /// refresh, so a viewer that missed frames sees the whole screen again.
    pub fn resync(&mut self, now: Instant) {
        self.restart_video();
        self.last_motion = Some(now.checked_sub(IDLE_REFRESH).unwrap_or(now));
        self.refresh_row = 0;
    }

    /// When [`VideoEncoder::release_idle`] lets `OpenH264` go, if it holds
    /// one that has encoded.
    #[must_use]
    pub fn release_deadline(&self) -> Option<Instant> {
        self.h264
            .as_ref()
            .and(self.last_video)
            .map(|at| at + VIDEO_RELEASE)
    }

    /// Lets `OpenH264` go once no video was encoded for
    /// [`VIDEO_RELEASE`]: the next motion starts a new one, whose first
    /// frame is a keyframe.
    pub fn release_idle(&mut self, now: Instant) {
        if self.release_deadline().is_some_and(|due| due <= now) {
            self.h264 = None;
            self.last_video = None;
        }
    }

    /// Makes the next H.264 frame a keyframe that converts the whole
    /// screen; a new `OpenH264` starts with one anyway.
    fn restart_video(&mut self) {
        if let Some(h264) = &mut self.h264 {
            h264.encoder.force_intra_frame();
            h264.invalidate();
        }
    }

    /// `OpenH264`, started again when it was let go.
    fn video(&mut self) -> Result<&mut H264, EncodeError> {
        let h264 = match self.h264.take() {
            Some(h264) => h264,
            None => H264::new()?,
        };
        Ok(self.h264.insert(h264))
    }

    /// Microseconds since the epoch, strictly increasing.
    fn timestamp(&mut self, at: Instant) -> u64 {
        let since =
            u64::try_from(at.saturating_duration_since(self.epoch).as_micros()).unwrap_or(u64::MAX);
        let ts = match self.last_ts {
            Some(last) if since <= last => last.saturating_add(1),
            _ => since,
        };
        self.last_ts = Some(ts);
        ts
    }
}

/// `OpenH264` with its conversion buffers.
struct H264 {
    encoder: H264Encoder,
    yuv: I420,
    /// A screen drawn at 2x halved, in RGBA, kept up to date where damaged
    /// while `yuv` holds it.
    halved: Vec<u8>,
    /// The share of the screen's size `yuv` holds it at.
    scale: usize,
}

impl fmt::Debug for H264 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("H264").finish_non_exhaustive()
    }
}

impl H264 {
    fn new() -> Result<Self, EncodeError> {
        // Screen content tuning, Baseline (no B-frames) and the lowest
        // complexity, so each frame goes out as soon as it is encoded. A
        // burst over the bitrate raises the quantizer within its range
        // rather than skip frames, which froze the picture. BT.709 limited
        // range, signalled, so video and tiles show the same colours.
        let threads = thread::available_parallelism()
            .map_or(2, usize::from)
            .clamp(1, VIDEO_MAX_THREADS);
        let config = EncoderConfig::new()
            .num_threads(u16::try_from(threads).unwrap_or(2))
            .max_slice_len(VIDEO_MAX_SLICE_LEN)
            .usage_type(UsageType::ScreenContentRealTime)
            .profile(Profile::Baseline)
            .complexity(Complexity::Low)
            .rate_control_mode(RateControlMode::Quality)
            .bitrate(BitRate::from_bps(VIDEO_BITRATE))
            .max_frame_rate(FrameRate::from_hz(VIDEO_MAX_FPS))
            .skip_frames(false)
            .qp(VIDEO_QP)
            .intra_frame_period(IntraFramePeriod::from_num_frames(VIDEO_INTRA_PERIOD))
            .vui(VuiConfig::bt709())
            .adaptive_quantization(false)
            .background_detection(false);
        Ok(Self {
            encoder: H264Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?,
            yuv: I420::default(),
            halved: Vec::new(),
            scale: 1,
        })
    }

    /// Forgets the converted picture: the next frame converts all of it.
    fn invalidate(&mut self) {
        self.yuv.valid = false;
    }

    /// Encodes `pixmap` at `1 / scale` of its size, converting only
    /// `damage` when the previous frame was H.264 too.
    fn encode(
        &mut self,
        pixmap: &Pixmap,
        damage: &[Rect],
        ts_us: u64,
        scale: usize,
    ) -> Result<Option<StreamFrame>, EncodeError> {
        let width = usize::try_from(pixmap.width()).map_err(|_| EncodeError::ScreenTooLarge)?;
        let height = usize::try_from(pixmap.height()).map_err(|_| EncodeError::ScreenTooLarge)?;
        // The desktop is opaque, so premultiplied RGBA is the picture.
        if scale != self.scale {
            self.scale = scale;
            self.invalidate();
        }
        if scale == 2 {
            let (half_width, half_height) = (width / 2, height / 2);
            let whole = !self.yuv.valid
                || (self.yuv.source_width, self.yuv.source_height) != (half_width, half_height);
            if whole {
                self.halved.resize(half_width * half_height * 4, 0);
            }
            let halved: Vec<Rect> = if whole {
                Rect::new(0, 0, side_of(half_width)?, side_of(half_height)?)
                    .into_iter()
                    .collect()
            } else {
                damage.iter().filter_map(|rect| halve(*rect)).collect()
            };
            for rect in &halved {
                box_halve(pixmap.data(), width, &mut self.halved, half_width, *rect);
            }
            self.yuv
                .read_rgba_damage(&self.halved, half_width, half_height, &halved);
        } else {
            self.yuv
                .read_rgba_damage(pixmap.data(), width, height, damage);
        }
        let stream = self
            .encoder
            .encode_at(&self.yuv, Timestamp::from_millis(ts_us / 1000))?;
        let keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        let h264 = stream.to_vec();
        if h264.is_empty() {
            return Ok(None);
        }
        if VIDEO_HEADER + h264.len() > MAX_PAYLOAD_LEN {
            return Err(EncodeError::PayloadTooLarge(h264.len()));
        }
        Ok(Some(StreamFrame::Video {
            ts_us,
            keyframe,
            h264,
        }))
    }
}

/// A picture in I420, the 4:2:0 YUV `OpenH264` takes, in BT.709 limited
/// range, as browsers decode HD video and as the encoder signals. Its
/// planes are reused from frame to frame.
#[derive(Debug, Default)]
struct I420 {
    width: usize,
    height: usize,
    source_width: usize,
    source_height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    /// The planes hold the last picture read, so a damaged region of the
    /// next one is all that needs converting.
    valid: bool,
}

impl I420 {
    /// Converts `width` by `height` opaque RGBA, padding an odd side to an
    /// even one by repeating its last column or row, as 4:2:0 chroma needs.
    /// Each chroma sample is the mean of its 2 by 2 pixels.
    fn read_rgba(&mut self, rgba: &[u8], width: usize, height: usize) {
        let (even_width, even_height) = (width + width % 2, height + height % 2);
        let half = even_width / 2;
        self.width = even_width;
        self.height = even_height;
        self.source_width = width;
        self.source_height = height;
        self.y.resize(even_width * even_height, 0);
        self.u.resize(half * (even_height / 2), 0);
        self.v.resize(half * (even_height / 2), 0);
        self.valid = width != 0 && height != 0 && rgba.len() >= width * 4 * height;
        if self.valid {
            self.convert(rgba, width, height, 0..even_height / 2, 0..half);
        }
    }

    /// As [`I420::read_rgba`], converting only the 2 by 2 blocks `damage`
    /// touches when the planes hold the previous picture of the same size.
    fn read_rgba_damage(&mut self, rgba: &[u8], width: usize, height: usize, damage: &[Rect]) {
        let (even_width, even_height) = (width + width % 2, height + height % 2);
        if !self.valid || (self.source_width, self.source_height) != (width, height) {
            self.read_rgba(rgba, width, height);
            return;
        }
        if rgba.len() < width * 4 * height {
            self.valid = false;
            return;
        }
        let blocks = |start: i32, end: i32, limit: usize| {
            let start = usize::try_from(start).unwrap_or(0) / 2;
            let end = usize::try_from(end).unwrap_or(0).div_ceil(2).min(limit);
            start.min(end)..end
        };
        for rect in damage {
            self.convert(
                rgba,
                width,
                height,
                blocks(rect.y(), rect.bottom(), even_height / 2),
                blocks(rect.x(), rect.right(), even_width / 2),
            );
        }
    }

    /// Converts the 2 by 2 blocks of `pairs` of rows and `columns` of
    /// chroma samples. The loops run over fixed-size blocks so they compile
    /// without bounds checks.
    fn convert(
        &mut self,
        rgba: &[u8],
        width: usize,
        height: usize,
        pairs: Range<usize>,
        columns: Range<usize>,
    ) {
        if pairs.is_empty() || columns.is_empty() {
            return;
        }
        let (even_width, half) = (self.width, self.width / 2);
        let stride = width * 4;
        // Blocks of two whole pixels; an odd width's last block repeats one.
        let whole = columns.start.min(width / 2)..columns.end.min(width / 2);
        let odd_tail = width % 2 == 1 && columns.end > width / 2;
        let line = |index: usize| {
            let start = index.min(height - 1) * stride;
            rgba.get(start..start + stride).unwrap_or_default()
        };
        for pair in pairs {
            let (top, bottom) = (line(2 * pair), line(2 * pair + 1));
            let (Some(luma), Some(u_row), Some(v_row)) = (
                self.y
                    .get_mut(2 * pair * even_width..2 * (pair + 1) * even_width),
                self.u.get_mut(pair * half..(pair + 1) * half),
                self.v.get_mut(pair * half..(pair + 1) * half),
            ) else {
                continue;
            };
            let (y_top, y_bottom) = luma.split_at_mut(even_width);
            let pixels = 8 * whole.start..8 * whole.end;
            let lumas = 2 * whole.start..2 * whole.end;
            let blocks = chunks::<8>(top.get(pixels.clone()))
                .iter()
                .zip(chunks::<8>(bottom.get(pixels)));
            let lumas = chunks_mut::<2>(y_top.get_mut(lumas.clone()))
                .iter_mut()
                .zip(chunks_mut::<2>(y_bottom.get_mut(lumas)));
            let chroma = u_row
                .get_mut(whole.clone())
                .unwrap_or_default()
                .iter_mut()
                .zip(v_row.get_mut(whole.clone()).unwrap_or_default());
            for (((above, below), (y_above, y_below)), (cb, cr)) in blocks.zip(lumas).zip(chroma) {
                let pixels = [
                    [above[0], above[1], above[2]],
                    [above[4], above[5], above[6]],
                    [below[0], below[1], below[2]],
                    [below[4], below[5], below[6]],
                ];
                *y_above = [bt709_luma(pixels[0]), bt709_luma(pixels[1])];
                *y_below = [bt709_luma(pixels[2]), bt709_luma(pixels[3])];
                (*cb, *cr) = bt709_chroma(pixels);
            }
            if odd_tail {
                // The last column, repeated once.
                let last = |line: &[u8]| match line.get(stride - 4..stride - 1) {
                    Some(&[red, green, blue]) => [red, green, blue],
                    _ => [0; 3],
                };
                let (above, below) = (last(top), last(bottom));
                let fill = |row: &mut [u8], rgb| {
                    if let Some(tail) = row.get_mut(even_width - 2..) {
                        tail.fill(bt709_luma(rgb));
                    }
                };
                fill(y_top, above);
                fill(y_bottom, below);
                if let (Some(cb), Some(cr)) = (u_row.last_mut(), v_row.last_mut()) {
                    (*cb, *cr) = bt709_chroma([above, above, below, below]);
                }
            }
        }
    }
}

/// `bytes` as whole blocks of `N`, none when out of range.
fn chunks<const N: usize>(bytes: Option<&[u8]>) -> &[[u8; N]] {
    bytes.unwrap_or_default().as_chunks::<N>().0
}

/// `bytes` as whole mutable blocks of `N`, none when out of range.
fn chunks_mut<const N: usize>(bytes: Option<&mut [u8]>) -> &mut [[u8; N]] {
    bytes.unwrap_or_default().as_chunks_mut::<N>().0
}

impl YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// BT.709 limited-range luma, 16 to 235, in 8-bit fixed point.
fn bt709_luma([red, green, blue]: [u8; 3]) -> u8 {
    let luma = (47 * u32::from(red) + 157 * u32::from(green) + 16 * u32::from(blue) + 128) >> 8;
    u8::try_from(luma + 16).unwrap_or(u8::MAX)
}

/// BT.709 limited-range chroma, 16 to 240, of a 2 by 2 block's mean.
fn bt709_chroma(pixels: [[u8; 3]; 4]) -> (u8, u8) {
    let [mut red, mut green, mut blue] = [0_i32; 3];
    for [r, g, b] in pixels {
        red += i32::from(r);
        green += i32::from(g);
        blue += i32::from(b);
    }
    // Four pixels' sums, so 10 bits of fixed point in place of 8.
    let scale = |value: i32| u8::try_from((((value + 512) >> 10) + 128).clamp(0, 255)).unwrap_or(0);
    (
        scale(-26 * red - 86 * green + 112 * blue),
        scale(112 * red - 102 * green - 10 * blue),
    )
}

/// The share of `pixmap`'s size, `1 / scale`, its video goes at: at its
/// own size for a screen drawn at 1x, and halved for one drawn at 2x that
/// halves evenly to a size H.264 takes. `None` when H.264 takes neither.
fn video_scale(pixmap: &Pixmap, scale: i32) -> Option<usize> {
    let (Ok(width), Ok(height)) = (
        usize::try_from(pixmap.width()),
        usize::try_from(pixmap.height()),
    ) else {
        return None;
    };
    let halves = scale == 2 && width % 2 == 0 && height % 2 == 0;
    if halves && fits_h264(width / 2, height / 2) {
        Some(2)
    } else {
        fits_h264(width, height).then_some(1)
    }
}

fn fits_h264(width: usize, height: usize) -> bool {
    let (even_width, even_height) = (width + width % 2, height + height % 2);
    even_width >= H264_MIN_SIDE
        && even_height >= H264_MIN_SIDE
        && width.max(height) <= H264_MAX_LONG_SIDE
        && width.min(height) <= H264_MAX_SHORT_SIDE
}

fn side(pixels: u32) -> Result<i32, EncodeError> {
    i32::try_from(pixels).map_err(|_| EncodeError::ScreenTooLarge)
}

fn side_of(pixels: usize) -> Result<i32, EncodeError> {
    i32::try_from(pixels).map_err(|_| EncodeError::ScreenTooLarge)
}

/// The pixels of a screen at half its size that `rect` touches.
fn halve(rect: Rect) -> Option<Rect> {
    let (x, y) = (rect.x().div_euclid(2), rect.y().div_euclid(2));
    let right = rect.right().saturating_add(1).div_euclid(2);
    let bottom = rect.bottom().saturating_add(1).div_euclid(2);
    Rect::new(x, y, right - x, bottom - y)
}

/// Writes `rect` of `halved`, RGBA `half_width` pixels wide, as the mean
/// of each 2 by 2 block of `rgba`, RGBA twice that size, `width` wide.
/// What lies outside either is left as it is.
fn box_halve(rgba: &[u8], width: usize, halved: &mut [u8], half_width: usize, rect: Rect) {
    let (Ok(x), Ok(y), Ok(right), Ok(bottom)) = (
        usize::try_from(rect.x()),
        usize::try_from(rect.y()),
        usize::try_from(rect.right()),
        usize::try_from(rect.bottom()),
    ) else {
        return;
    };
    let right = right.min(half_width);
    if x >= right {
        return;
    }
    let stride = width * 4;
    for row in y..bottom {
        let start = 2 * row * stride;
        let (Some(top), Some(below), Some(out)) = (
            rgba.get(start + 8 * x..start + 8 * right),
            rgba.get(start + stride + 8 * x..start + stride + 8 * right),
            halved.get_mut(4 * (row * half_width + x)..4 * (row * half_width + right)),
        ) else {
            return;
        };
        let pairs = top.as_chunks::<8>().0.iter().zip(below.as_chunks::<8>().0);
        for ((above, under), pixel) in pairs.zip(out.as_chunks_mut::<4>().0) {
            for (channel, value) in pixel.iter_mut().enumerate() {
                let sum = u16::from(above[channel])
                    + u16::from(above[channel + 4])
                    + u16::from(under[channel])
                    + u16::from(under[channel + 4]);
                *value = u8::try_from((sum + 2) / 4).unwrap_or(u8::MAX);
            }
        }
    }
}

/// `damage` clipped to the frame and merged.
fn coalesce(pixmap: &Pixmap, damage: &[Rect]) -> Result<Vec<Rect>, EncodeError> {
    let width = u16::try_from(pixmap.width()).map_err(|_| EncodeError::ScreenTooLarge)?;
    let height = u16::try_from(pixmap.height()).map_err(|_| EncodeError::ScreenTooLarge)?;
    let mut tracker = DamageTracker::new(width, height);
    for &rect in damage {
        tracker.add(rect);
    }
    Ok(tracker.take())
}

/// Lossless WebP tiles of `rects`, split where a tile would exceed WebP's
/// size limit or the stream's payload limit.
fn tiles(pixmap: &Pixmap, rects: &[Rect]) -> Result<Vec<StreamFrame>, EncodeError> {
    let mut pending = rects.to_vec();
    let mut tiles = Vec::with_capacity(pending.len());
    while let Some(rect) = pending.pop() {
        if rect.width() > WEBP_MAX_SIDE || rect.height() > WEBP_MAX_SIDE {
            pending.extend(split(rect).into_iter().flatten());
            continue;
        }
        let webp = webp(pixmap, rect)?;
        if TILE_HEADER + webp.len() > MAX_PAYLOAD_LEN {
            let halves = split(rect).ok_or(EncodeError::PayloadTooLarge(webp.len()))?;
            pending.extend(halves);
            continue;
        }
        let coordinate = |value: i32| u16::try_from(value).map_err(|_| EncodeError::ScreenTooLarge);
        tiles.push(StreamFrame::Tile {
            x: coordinate(rect.x())?,
            y: coordinate(rect.y())?,
            width: coordinate(rect.width())?,
            height: coordinate(rect.height())?,
            webp,
        });
    }
    Ok(tiles)
}

/// `rect` cut in two across its longer side, or `None` for one pixel.
fn split(rect: Rect) -> Option<[Rect; 2]> {
    let (x, y, width, height) = (rect.x(), rect.y(), rect.width(), rect.height());
    if width >= height {
        let half = width / 2;
        Some([
            Rect::new(x, y, half, height)?,
            Rect::new(x + half, y, width - half, height)?,
        ])
    } else {
        let half = height / 2;
        Some([
            Rect::new(x, y, width, half)?,
            Rect::new(x, y + half, width, height - half)?,
        ])
    }
}

/// All of `pixmap` as one lossless WebP image, in straight alpha.
///
/// # Errors
///
/// When the image is larger than WebP allows or the encoder fails.
pub fn encode_webp(pixmap: &Pixmap) -> Result<Vec<u8>, EncodeError> {
    let screen = Rect::new(0, 0, side(pixmap.width())?, side(pixmap.height())?)
        .ok_or(EncodeError::ScreenTooLarge)?;
    if screen.width() > WEBP_MAX_SIDE || screen.height() > WEBP_MAX_SIDE {
        return Err(EncodeError::ScreenTooLarge);
    }
    webp(pixmap, screen)
}

/// A lossless WebP of `rect`, in straight (not premultiplied) RGBA.
fn webp(pixmap: &Pixmap, rect: Rect) -> Result<Vec<u8>, EncodeError> {
    let index = |value: i32| usize::try_from(value).map_err(|_| EncodeError::ScreenTooLarge);
    let stride = usize::try_from(pixmap.width()).map_err(|_| EncodeError::ScreenTooLarge)?;
    let (x, y, width, height) = (
        index(rect.x())?,
        index(rect.y())?,
        index(rect.width())?,
        index(rect.height())?,
    );
    let pixels = pixmap.pixels();
    let mut lines = Vec::with_capacity(height);
    for row in y..y + height {
        let start = row * stride + x;
        lines.push(
            pixels
                .get(start..start + width)
                .ok_or(EncodeError::ScreenTooLarge)?,
        );
    }
    // The desktop is opaque nearly everywhere: there, premultiplied is
    // straight, and RGB is a quarter smaller and faster to encode.
    let opaque = lines
        .iter()
        .flat_map(|line| line.iter())
        .all(|pixel| pixel.alpha() == u8::MAX);
    let (color_type, channels) = if opaque {
        (ColorType::Rgb8, 3)
    } else {
        (ColorType::Rgba8, 4)
    };
    let mut data = Vec::with_capacity(width * height * channels);
    for pixel in lines.into_iter().flatten() {
        if opaque {
            data.extend_from_slice(&[pixel.red(), pixel.green(), pixel.blue()]);
        } else {
            let color = pixel.demultiply();
            data.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
        }
    }
    let mut webp = Vec::new();
    WebPEncoder::new(&mut webp).encode(
        &data,
        u32::try_from(width).map_err(|_| EncodeError::ScreenTooLarge)?,
        u32::try_from(height).map_err(|_| EncodeError::ScreenTooLarge)?,
        color_type,
    )?;
    Ok(webp)
}

/// Encodes 20 ms chunks of 48 kHz stereo as Opus, skipping silence.
#[derive(Debug)]
pub struct AudioEncoder {
    opus: mousiki::Encoder,
    epoch: Instant,
    packet: Vec<u8>,
    /// Silent chunks still to send.
    hangover: u8,
    /// The earliest timestamp the next chunk may have: chunks never overlap.
    next_ts: u64,
}

impl AudioEncoder {
    /// An encoder whose timestamps count from `epoch`, on the same clock as
    /// [`VideoEncoder`]'s.
    ///
    /// # Errors
    ///
    /// [`EncodeError::Opus`] when the Opus encoder can't start.
    pub fn new(epoch: Instant) -> Result<Self, EncodeError> {
        let opus = mousiki::Encoder::builder(
            AUDIO_SAMPLE_RATE,
            mousiki::Channels::Stereo,
            mousiki::Application::LowDelay,
        )
        .bitrate(mousiki::Bitrate::Bits(AUDIO_BITRATE))
        .build()
        .map_err(opus_error)?;
        Ok(Self {
            opus,
            epoch,
            packet: vec![0; MAX_OPUS_PACKET],
            hangover: 0,
            next_ts: 0,
        })
    }

    /// Encodes one chunk of [`AUDIO_FRAME_SAMPLES`] interleaved samples,
    /// captured at `at`. Its timestamp is `at` since the epoch, so a late
    /// start or dropped chunks leave a gap rather than pull later audio
    /// ahead of the video; chunks captured closer than 20 ms apart follow
    /// on directly. Returns `None` during silence, after a 100 ms tail.
    ///
    /// # Errors
    ///
    /// [`EncodeError::PcmLength`] for a chunk of the wrong size, and
    /// [`EncodeError::Opus`] when the encoder fails.
    pub fn encode(&mut self, pcm: &[i16], at: Instant) -> Result<Option<StreamFrame>, EncodeError> {
        if pcm.len() != AUDIO_FRAME_SAMPLES {
            return Err(EncodeError::PcmLength(pcm.len()));
        }
        if is_silent(pcm) {
            if self.hangover == 0 {
                return Ok(None);
            }
            self.hangover -= 1;
        } else {
            if self.hangover == 0 {
                // Sound after silence: start fresh rather than predict from
                // audio the viewer heard long ago.
                self.opus.reset_state().map_err(opus_error)?;
            }
            self.hangover = AUDIO_HANGOVER;
        }
        let len = self
            .opus
            .encode(pcm, &mut self.packet)
            .map_err(opus_error)?;
        let since =
            u64::try_from(at.saturating_duration_since(self.epoch).as_micros()).unwrap_or(u64::MAX);
        let ts_us = since.max(self.next_ts);
        self.next_ts = ts_us.saturating_add(AUDIO_FRAME_US);
        Ok(Some(StreamFrame::Audio {
            ts_us,
            opus: self.packet.get(..len).unwrap_or_default().to_vec(),
        }))
    }
}

/// Whether a chunk of samples is silence, which is sent only for
/// [`AUDIO_HANGOVER`] chunks after sound.
#[must_use]
pub fn is_silent(pcm: &[i16]) -> bool {
    pcm.iter()
        .all(|sample| sample.unsigned_abs() <= SILENCE_PEAK)
}

/// The Opus encoder's errors are `Debug` only.
fn opus_error(error: impl fmt::Debug) -> EncodeError {
    EncodeError::Opus(format!("{error:?}"))
}

/// What [`EncoderPipeline::try_submit`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submitted {
    /// Queued behind fewer than two others.
    Queued,
    /// Queued in place of the oldest waiting frame, whose damage it took
    /// over, since its newer pixels cover that damage too.
    ReplacedStale,
    /// The encoder thread has stopped: the stream's receiver was dropped.
    Stopped,
}

/// The encoder thread: frames and audio in, stream frames out.
#[derive(Debug)]
pub struct EncoderPipeline {
    frames: Option<Sender<VideoFrame>>,
    /// The queue's other end, to take back a stale frame.
    stale: Receiver<VideoFrame>,
    audio: Option<Sender<(Vec<i16>, Instant)>>,
    /// Never sent on: dropping it tells the thread to stop.
    stop: Option<Sender<()>>,
    /// Cleared when the thread exits, however it exits.
    running: Arc<AtomicBool>,
    /// Whether the Seat records, read before each frame.
    recording: Arc<AtomicBool>,
    /// Whether anyone watches the stream: unwatched, nothing is submitted.
    watched: AtomicBool,
    /// Audio chunks the encoder thread is done with, to read into again.
    spare_pcm: Receiver<Vec<i16>>,
    worker: Option<JoinHandle<()>>,
}

impl EncoderPipeline {
    /// Starts the encoder thread, with timestamps counting from `epoch`.
    /// The encoded stream frames come out of the returned receiver, in
    /// order; dropping it stops the thread.
    ///
    /// # Errors
    ///
    /// When an encoder or the thread can't start.
    pub fn spawn(epoch: Instant) -> Result<(Self, Receiver<StreamFrame>), EncodeError> {
        Self::spawn_with_waker(epoch, || {})
    }

    /// As [`EncoderPipeline::spawn`], calling `wake` from the encoder
    /// thread after each stream frame it hands over, so an event loop
    /// elsewhere drains the receiver without polling it.
    ///
    /// # Errors
    ///
    /// When an encoder or the thread can't start.
    pub fn spawn_with_waker(
        epoch: Instant,
        wake: impl Fn() + Send + 'static,
    ) -> Result<(Self, Receiver<StreamFrame>), EncodeError> {
        let video = VideoEncoder::new(epoch)?;
        let audio = AudioEncoder::new(epoch)?;
        let (frames, frames_in) = bounded(FRAME_QUEUE);
        let (audio_out, audio_in) = bounded(AUDIO_QUEUE);
        let (output_out, output) = bounded(OUTPUT_QUEUE);
        let (spare_out, spare_pcm) = bounded(AUDIO_QUEUE);
        let (stop, stop_in) = bounded(0);
        let running = Arc::new(AtomicBool::new(true));
        let recording = Arc::new(AtomicBool::new(false));
        let stale = frames_in.clone();
        let exited = ClearOnExit(Arc::clone(&running));
        let recorded = Arc::clone(&recording);
        let worker = thread::Builder::new()
            .name("hotseat-encoder".to_owned())
            .spawn(move || {
                let _exited = exited;
                run(
                    video,
                    audio,
                    Inputs {
                        frames: &frames_in,
                        pcm: audio_in,
                        spare_pcm: &spare_out,
                        recording: &recorded,
                        stop: &stop_in,
                    },
                    &output_out,
                    &wake,
                );
            })?;
        let pipeline = Self {
            frames: Some(frames),
            stale,
            audio: Some(audio_out),
            stop: Some(stop),
            running,
            recording,
            watched: AtomicBool::new(true),
            spare_pcm,
            worker: Some(worker),
        };
        Ok((pipeline, output))
    }

    /// Sends every change from the next frame on as H.264 while `on`, for
    /// the Seat's replay ([`VideoEncoder::set_recording`]).
    pub fn set_recording(&self, on: bool) {
        self.recording.store(on, Ordering::Release);
    }

    /// Notes whether anyone watches the stream; until told, someone does.
    pub fn set_watched(&self, watched: bool) {
        self.watched.store(watched, Ordering::Release);
    }

    /// Whether anyone watches the stream: frames and audio are submitted
    /// only while someone does.
    #[must_use]
    pub fn is_watched(&self) -> bool {
        self.watched.load(Ordering::Acquire)
    }

    /// A buffer for the next audio chunk: one the encoder thread is done
    /// with when there is one, so chunks reuse their memory.
    #[must_use]
    pub fn pcm_buffer(&self) -> Vec<i16> {
        self.spare_pcm
            .try_recv()
            .unwrap_or_else(|_| Vec::with_capacity(AUDIO_FRAME_SAMPLES))
    }

    /// Queues a frame without blocking. When two are already waiting, the
    /// oldest gives way and its damage carries over.
    #[must_use]
    pub fn try_submit(&self, mut frame: VideoFrame) -> Submitted {
        let Some(frames) = &self.frames else {
            return Submitted::Stopped;
        };
        let mut replaced = false;
        loop {
            if !self.running.load(Ordering::Acquire) {
                return Submitted::Stopped;
            }
            match frames.try_send(frame) {
                Ok(()) if replaced => return Submitted::ReplacedStale,
                Ok(()) => return Submitted::Queued,
                Err(TrySendError::Disconnected(_)) => return Submitted::Stopped,
                Err(TrySendError::Full(full)) => {
                    frame = full;
                    if let Ok(stale) = self.stale.try_recv() {
                        take_over(&mut frame, stale);
                        replaced = true;
                    }
                }
            }
        }
    }

    /// Queues a 20 ms audio chunk captured now without blocking; `false`
    /// when the queue is full and the chunk was dropped.
    #[must_use]
    pub fn try_submit_audio(&self, pcm: Vec<i16>) -> bool {
        self.try_submit_audio_at(pcm, Instant::now())
    }

    /// Queues a 20 ms audio chunk captured at `at` without blocking;
    /// `false` when the queue is full and the chunk was dropped. Later
    /// chunks keep their own capture times, so a drop leaves a gap in the
    /// audio instead of shifting it ahead of the video.
    #[must_use]
    pub fn try_submit_audio_at(&self, pcm: Vec<i16>, at: Instant) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|audio| audio.try_send((pcm, at)).is_ok())
    }
}

impl Drop for EncoderPipeline {
    fn drop(&mut self) {
        self.frames = None;
        self.audio = None;
        // Wakes the thread wherever it waits, even handing over output.
        self.stop = None;
        // Frames still waiting are never encoded.
        while self.stale.try_recv().is_ok() {}
        if let Some(worker) = self.worker.take() {
            // The thread doesn't panic; nothing to report if it did.
            let _ = worker.join();
        }
    }
}

/// Clears the flag when dropped, so the pipeline sees the thread exit,
/// even by a panic.
struct ClearOnExit(Arc<AtomicBool>);

impl Drop for ClearOnExit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Gives `frame` the damage of the `stale` frame it replaces, merged and
/// bounded like any frame's. A stale frame of another size leaves the
/// viewer's picture at that size, so all of `frame` is damaged.
fn take_over(frame: &mut VideoFrame, stale: VideoFrame) {
    frame.restart |= stale.restart;
    let resized = (stale.pixmap.width(), stale.pixmap.height())
        != (frame.pixmap.width(), frame.pixmap.height());
    let damage = if resized {
        vec![Rect::new_clamped(0, 0, i32::MAX, i32::MAX)]
    } else {
        let mut damage = stale.damage;
        damage.append(&mut frame.damage);
        damage
    };
    // A frame too large to describe fails to encode anyway.
    frame.damage = coalesce(&frame.pixmap, &damage).unwrap_or_default();
}

/// What the encoder thread takes in.
struct Inputs<'a> {
    frames: &'a Receiver<VideoFrame>,
    pcm: Receiver<(Vec<i16>, Instant)>,
    /// Where encoded chunks' buffers go back to, for the next.
    spare_pcm: &'a Sender<Vec<i16>>,
    recording: &'a AtomicBool,
    /// Never sent on: disconnects when the thread is to stop.
    stop: &'a Receiver<()>,
}

fn run(
    mut video: VideoEncoder,
    mut audio: AudioEncoder,
    inputs: Inputs<'_>,
    output: &Sender<StreamFrame>,
    wake: &dyn Fn(),
) {
    let Inputs {
        frames,
        mut pcm,
        spare_pcm,
        recording,
        stop,
    } = inputs;
    loop {
        let due = video
            .idle_deadline()
            .into_iter()
            .chain(video.release_deadline())
            .min();
        let idle = due.map_or_else(never, at);
        let encoded = select! {
            recv(stop) -> _ => return,
            recv(frames) -> frame => {
                let Ok(frame) = frame else {
                    return;
                };
                video.set_recording(recording.load(Ordering::Acquire));
                video.encode(frame)
            },
            recv(pcm) -> chunk => {
                let Ok((chunk, at)) = chunk else {
                    pcm = never();
                    continue;
                };
                let encoded = audio.encode(&chunk, at).map(Vec::from_iter);
                // Full, the buffer goes: the pump makes another.
                let _ = spare_pcm.try_send(chunk);
                encoded
            },
            // `select!` picks among ready arms at random: a frame waiting
            // goes first, as a refresh of the one before it would be
            // stale, and followed by another once that frame is encoded.
            // One band at a time, sent at once, so a frame that arrives
            // meanwhile waits for one band at most.
            recv(idle) -> _ => {
                let now = Instant::now();
                video.release_idle(now);
                if frames.is_empty() {
                    video.poll_idle_refresh(now)
                } else {
                    continue;
                }
            },
        };
        // A failed frame is lost; the encoder resynced, so the next one
        // repairs the picture.
        let Ok(encoded) = encoded else {
            continue;
        };
        for frame in encoded {
            select! {
                send(output, frame) -> sent => if sent.is_err() {
                    return;
                } else {
                    wake();
                },
                recv(stop) -> _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::io::Cursor;

    use image_webp::WebPDecoder;
    use tiny_skia::{ColorU8, PremultipliedColorU8};

    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect::new(x, y, width, height).expect("non-empty")
    }

    fn pixmap(width: u32, height: u32, color: ColorU8) -> Pixmap {
        let mut pixmap = Pixmap::new(width, height).expect("pixmap");
        pixmap.pixels_mut().fill(color.premultiply());
        pixmap
    }

    fn paint(pixmap: &mut Pixmap, area: Rect, color: PremultipliedColorU8) {
        let width = usize::try_from(pixmap.width()).expect("width");
        for y in area.y()..area.bottom() {
            for x in area.x()..area.right() {
                let index = usize::try_from(y).expect("y") * width + usize::try_from(x).expect("x");
                pixmap.pixels_mut()[index] = color;
            }
        }
    }

    /// A tile's pixels as straight RGBA, and whether it kept an alpha
    /// channel.
    fn decode_tile(webp: &[u8]) -> (Vec<u8>, bool) {
        let mut decoder = WebPDecoder::new(Cursor::new(webp)).expect("valid WebP");
        let mut pixels = vec![0; decoder.output_buffer_size().expect("size")];
        decoder.read_image(&mut pixels).expect("decodes");
        if decoder.has_alpha() {
            return (pixels, true);
        }
        let rgba = pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [red, green, blue, u8::MAX])
            .collect();
        (rgba, false)
    }

    fn decode_webp(webp: &[u8]) -> Vec<u8> {
        decode_tile(webp).0
    }

    /// The straight RGBA of `area` in `pixmap`.
    fn straight(pixmap: &Pixmap, area: Rect) -> Vec<u8> {
        let mut rgba = Vec::new();
        for y in area.y()..area.bottom() {
            for x in area.x()..area.right() {
                let color = pixmap
                    .pixel(u32::try_from(x).expect("x"), u32::try_from(y).expect("y"))
                    .expect("pixel")
                    .demultiply();
                rgba.extend([color.red(), color.green(), color.blue(), color.alpha()]);
            }
        }
        rgba
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the tone stays within the i16 range"
    )]
    fn to_sample(value: f32) -> i16 {
        value.round() as i16
    }

    fn frame(pixmap: &Pixmap, damage: Vec<Rect>, at: Instant) -> VideoFrame {
        VideoFrame {
            pixmap: Arc::new(pixmap.clone()),
            damage,
            at,
            restart: false,
            scale: 1,
        }
    }

    #[test]
    fn an_idle_screen_sends_nothing() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let screen = pixmap(64, 48, ColorU8::from_rgba(10, 20, 30, 255));
        let none = video.encode(frame(&screen, Vec::new(), start));
        assert_eq!(none.expect("encodes"), []);
        // Damage off the screen is no damage.
        let off_screen = video.encode(frame(&screen, vec![rect(100, 100, 5, 5)], start));
        assert_eq!(off_screen.expect("encodes"), []);
        assert_eq!(video.idle_deadline(), None);
        assert_eq!(
            video
                .poll_idle_refresh(start + Duration::from_secs(5))
                .expect("polls"),
            []
        );
    }

    #[test]
    fn small_updates_are_lossless_tiles_in_straight_alpha() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(240, 240, 240, 255));
        let changed = rect(10, 5, 8, 6);
        paint(
            &mut screen,
            changed,
            ColorU8::from_rgba(200, 100, 50, 128).premultiply(),
        );
        paint(
            &mut screen,
            rect(10, 5, 2, 2),
            ColorU8::from_rgba(20, 40, 60, 255).premultiply(),
        );

        let frames = video
            .encode(frame(&screen, vec![changed], start))
            .expect("encodes");
        let [
            StreamFrame::Tile {
                x,
                y,
                width,
                height,
                webp,
            },
        ] = frames.as_slice()
        else {
            panic!("expected one tile, got {frames:?}");
        };
        assert_eq!((*x, *y, *width, *height), (10, 5, 8, 6));
        assert_eq!(decode_webp(webp), straight(&screen, changed));
    }

    #[test]
    fn opaque_tiles_drop_the_alpha_channel_and_stay_lossless() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(240, 240, 240, 255));
        let changed = rect(3, 4, 9, 7);
        paint(
            &mut screen,
            rect(3, 4, 4, 7),
            ColorU8::from_rgba(12, 200, 99, 255).premultiply(),
        );
        let frames = video
            .encode(frame(&screen, vec![changed], start))
            .expect("encodes");
        let [StreamFrame::Tile { webp, .. }] = frames.as_slice() else {
            panic!("expected one tile, got {frames:?}");
        };
        let (rgba, alpha) = decode_tile(webp);
        assert!(!alpha, "an opaque tile needs no alpha channel");
        assert_eq!(rgba, straight(&screen, changed));
    }

    #[test]
    fn sizeable_quick_updates_are_motion_but_typing_paced_ones_stay_tiles() {
        let start = Instant::now();
        let screen = pixmap(400, 400, ColorU8::from_rgba(0, 0, 0, 255));
        let kinds = |gap: Duration, damage: Rect| {
            let mut video = VideoEncoder::new(start).expect("encoder");
            (0..10_u32)
                .map(|i| {
                    let frames = video
                        .encode(frame(&screen, vec![damage], start + gap * i))
                        .expect("encodes");
                    matches!(frames.as_slice(), [StreamFrame::Video { .. }])
                })
                .collect::<Vec<_>>()
        };
        let sizeable = rect(0, 0, 200, 100);
        // An update every 200 ms: never four within half a second.
        assert_eq!(kinds(Duration::from_millis(200), sizeable), [false; 10]);
        // A drag at 60 frames a second: H.264 from the fourth frame on.
        let mut expected = vec![false; MOTION_RATE - 1];
        expected.resize(10, true);
        assert_eq!(kinds(Duration::from_millis(16), sizeable), expected);
        // A caret or spinner at 60 frames a second never is.
        assert_eq!(
            kinds(Duration::from_millis(16), rect(10, 10, 4, 16)),
            [false; 10]
        );
        // A quarter of the screen at once is motion straight away.
        assert_eq!(
            kinds(Duration::from_secs(2), rect(0, 0, 400, 100)),
            [true; 10]
        );
    }

    #[test]
    fn the_crisp_refresh_goes_out_a_band_at_a_time_and_resumes() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let (width, height) = (64, 600);
        let screen = pixmap(width, height, ColorU8::from_rgba(30, 60, 90, 255));
        let full = rect(0, 0, 64, 600);
        let motion = video
            .encode(frame(&screen, vec![full], start))
            .expect("encodes");
        assert!(matches!(motion.as_slice(), [StreamFrame::Video { .. }]));
        let due = start + IDLE_REFRESH;
        let bands = |frames: &[StreamFrame]| {
            frames
                .iter()
                .map(|frame| match frame {
                    StreamFrame::Tile {
                        x: 0,
                        y,
                        width: 64,
                        height,
                        ..
                    } => (*y, *height),
                    other => panic!("expected a band, got {other:?}"),
                })
                .collect::<Vec<_>>()
        };

        let first = video.poll_idle_refresh(due).expect("polls");
        assert_eq!(bands(&first), [(0, 256)], "one band at a time");
        assert_eq!(video.idle_deadline(), Some(due), "the refresh stays due");

        // A small change between bands goes out, and the refresh resumes.
        let tile = video
            .encode(frame(&screen, vec![rect(0, 0, 4, 4)], due))
            .expect("encodes");
        assert!(matches!(tile.as_slice(), [StreamFrame::Tile { .. }]));
        let mut whole = first;
        for _ in 0..2 {
            whole.extend(video.poll_idle_refresh(due).expect("polls"));
        }
        assert_eq!(bands(&whole), [(0, 256), (256, 256), (512, 88)]);
        let painted: Vec<u8> = whole
            .iter()
            .flat_map(|tile| match tile {
                StreamFrame::Tile { webp, .. } => decode_webp(webp),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(painted, straight(&screen, full));
        assert_eq!(video.idle_deadline(), None);

        // Motion between bands starts the next refresh over from the top.
        video
            .encode(frame(&screen, vec![full], due))
            .expect("encodes");
        let later = due + IDLE_REFRESH;
        assert_eq!(
            bands(&video.poll_idle_refresh(later).expect("polls")),
            [(0, 256)]
        );
        video
            .encode(frame(&screen, vec![full], later))
            .expect("encodes");
        let again = later + IDLE_REFRESH;
        assert_eq!(
            bands(&video.poll_idle_refresh(again).expect("polls")),
            [(0, 256)]
        );
    }

    #[test]
    fn rgba_converts_to_bt709_i420_with_odd_sides_padded() {
        // White, black and red in a row, three pixels wide and one tall.
        let rgba = [255, 255, 255, 255, 0, 0, 0, 255, 255, 0, 0, 255];
        let mut yuv = I420::default();
        yuv.read_rgba(&rgba, 3, 1);
        assert_eq!(yuv.dimensions(), (4, 2));
        assert_eq!(yuv.strides(), (4, 2, 2));
        // The last column and row repeat.
        assert_eq!(yuv.y(), [235, 16, 63, 63, 235, 16, 63, 63]);
        // Chroma of white and black averaged is neutral; red's is not.
        assert_eq!((yuv.u()[0], yuv.v()[0]), (128, 128));
        assert_eq!((yuv.u()[1], yuv.v()[1]), (102, 240));
    }

    /// Deterministic opaque RGBA noise.
    fn noise(width: usize, height: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..width * height)
            .flat_map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let [red, green, blue, _] = state.to_le_bytes();
                [red, green, blue, 255]
            })
            .collect()
    }

    #[test]
    fn converting_only_the_damage_matches_converting_everything() {
        let cases: [(usize, usize, &[Rect]); 6] = [
            (1, 1, &[rect(0, 0, 1, 1)]),
            (3, 1, &[rect(2, 0, 1, 1)]),
            (7, 5, &[rect(6, 4, 1, 1), rect(0, 0, 1, 1)]),
            (
                16,
                9,
                &[rect(3, 3, 5, 5), rect(5, 1, 6, 4), rect(0, 8, 16, 1)],
            ),
            (
                33,
                17,
                &[rect(1, 1, 3, 3), rect(30, 2, 3, 15), rect(11, 11, 2, 2)],
            ),
            (40, 30, &[rect(0, 0, 40, 30), rect(9, 9, 1, 1)]),
        ];
        for (seed, (width, height, damage)) in (0..).zip(cases) {
            let before = noise(width, height, seed);
            let mut after = before.clone();
            let fresh = noise(width, height, seed + 100);
            for area in damage {
                for y in area.y()..area.bottom() {
                    for x in area.x()..area.right() {
                        let at = (usize::try_from(y).expect("y") * width
                            + usize::try_from(x).expect("x"))
                            * 4;
                        after[at..at + 4].copy_from_slice(&fresh[at..at + 4]);
                    }
                }
            }
            let mut partial = I420::default();
            partial.read_rgba(&before, width, height);
            partial.read_rgba_damage(&after, width, height, damage);
            let mut whole = I420::default();
            whole.read_rgba(&after, width, height);
            let size = format!("{width}x{height}");
            assert_eq!(partial.y(), whole.y(), "{size} luma");
            assert_eq!(partial.u(), whole.u(), "{size} Cb");
            assert_eq!(partial.v(), whole.v(), "{size} Cr");
        }
        // Adjacent odd/even dimensions share the same padded I420 size; partial
        // damage must fall back to full conversion so no stale stride remains.
        let mut resized = I420::default();
        for (seed, (width, height)) in [(200, (101, 75)), (201, (102, 76)), (202, (101, 75))] {
            let picture = noise(width, height, seed);
            resized.read_rgba_damage(&picture, width, height, &[rect(0, 0, 2, 2)]);
            let mut whole = I420::default();
            whole.read_rgba(&picture, width, height);
            assert_eq!(resized.y(), whole.y(), "{width}x{height} luma");
            assert_eq!(resized.u(), whole.u(), "{width}x{height} Cb");
            assert_eq!(resized.v(), whole.v(), "{width}x{height} Cr");
        }
        // An off-screen damage rect on an odd width leaves the cached planes intact.
        let before = noise(3, 3, 300);
        let after = noise(3, 3, 301);
        let mut intact = I420::default();
        intact.read_rgba(&before, 3, 3);
        let mut expected = I420::default();
        expected.read_rgba(&before, 3, 3);
        intact.read_rgba_damage(&after, 3, 3, &[rect(100, 0, 10, 10)]);
        assert_eq!(intact.y(), expected.y());
        assert_eq!(intact.u(), expected.u());
        assert_eq!(intact.v(), expected.v());
    }

    #[test]
    fn video_after_tiles_shows_what_the_tiles_changed() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(0, 0, 0, 255));
        let full = rect(0, 0, 64, 48);
        let luma_at = |frames: &[StreamFrame], decoder: &mut openh264::decoder::Decoder| {
            let [StreamFrame::Video { h264, .. }] = frames else {
                panic!("expected video, got {frames:?}");
            };
            let picture = decoder.decode(h264).expect("decodes").expect("a picture");
            picture.y()[8 * picture.strides().0 + 8]
        };
        let first = video
            .encode(frame(&screen, vec![full], start))
            .expect("encodes");
        assert!(luma_at(&first, &mut decoder) < 40, "black");
        // A small, rare change goes out as a tile.
        let corner = rect(0, 0, 16, 16);
        paint(
            &mut screen,
            corner,
            ColorU8::from_rgba(255, 255, 255, 255).premultiply(),
        );
        let later = start + Duration::from_secs(2);
        let tile = video
            .encode(frame(&screen, vec![corner], later))
            .expect("encodes");
        assert!(matches!(tile.as_slice(), [StreamFrame::Tile { .. }]));
        // Motion elsewhere: the video carries the tile's change too.
        let motion = rect(0, 24, 64, 24);
        paint(
            &mut screen,
            motion,
            ColorU8::from_rgba(90, 90, 90, 255).premultiply(),
        );
        let moved = video
            .encode(frame(&screen, vec![motion], later))
            .expect("encodes");
        assert!(luma_at(&moved, &mut decoder) > 200, "white");
    }

    #[test]
    fn double_density_motion_goes_out_at_half_size_averaged_and_tiles_stay_sharp() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        let mut screen = pixmap(128, 96, ColorU8::from_rgba(0, 0, 0, 255));
        let doubled = |screen: &Pixmap, damage: Vec<Rect>, at: Instant| VideoFrame {
            scale: 2,
            ..frame(screen, damage, at)
        };
        let picture = |frames: &[StreamFrame], decoder: &mut openh264::decoder::Decoder| {
            let [StreamFrame::Video { h264, .. }] = frames else {
                panic!("expected video, got {frames:?}");
            };
            let picture = decoder.decode(h264).expect("decodes").expect("a picture");
            let stride = picture.strides().0;
            let luma = |x: usize, y: usize| picture.y()[y * stride + x];
            (picture.dimensions(), luma(4, 4), luma(40, 30))
        };
        let full = rect(0, 0, 128, 96);
        let first = video
            .encode(doubled(&screen, vec![full], start))
            .expect("encodes");
        let (size, corner, middle) = picture(&first, &mut decoder);
        assert_eq!(size, (64, 48), "half the pixels each way");
        assert!(corner < 40 && middle < 40, "black");
        // Motion over part of the screen, from an odd row: only its
        // half-size area changes, a fine pattern averaging to grey.
        let moved = rect(0, 41, 128, 39);
        for y in moved.y()..moved.bottom() {
            for x in moved.x()..moved.right() {
                let white = (x + y) % 2 == 0;
                let level = if white { 255 } else { 0 };
                paint(
                    &mut screen,
                    rect(x, y, 1, 1),
                    ColorU8::from_rgba(level, level, level, 255).premultiply(),
                );
            }
        }
        let next = video
            .encode(doubled(&screen, vec![moved], start))
            .expect("encodes");
        let (_, corner, middle) = picture(&next, &mut decoder);
        assert!(corner < 40, "untouched stays black");
        assert!((100..160).contains(&middle), "averaged grey, got {middle}");
        // A small, rare change is a tile in the screen's own pixels.
        let later = start + Duration::from_secs(2);
        let tile = video
            .encode(doubled(&screen, vec![rect(2, 2, 6, 6)], later))
            .expect("encodes");
        let [StreamFrame::Tile { width, height, .. }] = tile.as_slice() else {
            panic!("expected a tile, got {tile:?}");
        };
        assert_eq!((*width, *height), (6, 6));
        // A screen whose sides don't halve evenly goes out whole.
        let odd = pixmap(129, 96, ColorU8::from_rgba(0, 0, 0, 255));
        let whole = video
            .encode(doubled(&odd, vec![rect(0, 0, 129, 96)], later))
            .expect("encodes");
        let mut fresh = openh264::decoder::Decoder::new().expect("decoder");
        assert_eq!(picture(&whole, &mut fresh).0, (130, 96));
    }

    #[test]
    fn i420_round_trips_through_a_bt709_decoder() {
        // Pairs of rows of flat colour, 6 wide, so chroma averaging
        // changes nothing.
        let colors = [[200, 30, 60], [20, 180, 90], [40, 70, 220], [128, 128, 128]];
        let rgba: Vec<u8> = colors
            .iter()
            .flat_map(|&[r, g, b]| [[r, g, b, 255]; 12].concat())
            .collect();
        let mut yuv = I420::default();
        yuv.read_rgba(&rgba, 6, 8);
        for (pair, [red, green, blue]) in colors.iter().enumerate() {
            let luma = f64::from(yuv.y()[pair * 12]) - 16.0;
            let cb = f64::from(yuv.u()[pair * 3]) - 128.0;
            let cr = f64::from(yuv.v()[pair * 3]) - 128.0;
            // BT.709 limited range, as a browser decodes it.
            let decoded = [
                1.164 * luma + 1.793 * cr,
                1.164 * luma - 0.213 * cb - 0.533 * cr,
                1.164 * luma + 2.112 * cb,
            ];
            for (got, want) in decoded.into_iter().zip([red, green, blue]) {
                assert!(
                    (got - f64::from(*want)).abs() <= 3.0,
                    "{decoded:?} vs {red} {green} {blue}"
                );
            }
        }
    }

    #[test]
    fn an_idle_encoder_lets_openh264_go_and_the_next_motion_starts_from_a_keyframe() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(30, 30, 30, 255));
        let full = rect(0, 0, 64, 48);
        let keyframe = |frames: &[StreamFrame]| match frames {
            [StreamFrame::Video { keyframe, .. }] => *keyframe,
            _ => panic!("expected video, got {frames:?}"),
        };
        // Nothing to let go before any video.
        assert_eq!(video.release_deadline(), None);

        assert!(keyframe(
            &video
                .encode(frame(&screen, vec![full], start))
                .expect("encodes")
        ));
        let moved = start + Duration::from_millis(16);
        let part = rect(0, 0, 40, 24);
        paint(
            &mut screen,
            part,
            ColorU8::from_rgba(90, 90, 90, 255).premultiply(),
        );
        assert!(!keyframe(
            &video
                .encode(frame(&screen, vec![part], moved))
                .expect("encodes")
        ));
        assert_eq!(video.release_deadline(), Some(moved + VIDEO_RELEASE));

        // Tiles alone don't keep it, nor make it go early.
        let corner = rect(0, 0, 4, 4);
        paint(
            &mut screen,
            corner,
            ColorU8::from_rgba(250, 250, 250, 255).premultiply(),
        );
        let typed = moved + Duration::from_secs(10);
        let tile = video
            .encode(frame(&screen, vec![corner], typed))
            .expect("encodes");
        assert!(matches!(tile.as_slice(), [StreamFrame::Tile { .. }]));
        let just_before = (moved + VIDEO_RELEASE)
            .checked_sub(Duration::from_millis(1))
            .expect("instant");
        video.release_idle(just_before);
        assert_eq!(video.release_deadline(), Some(moved + VIDEO_RELEASE));
        video.release_idle(moved + VIDEO_RELEASE);
        assert_eq!(video.release_deadline(), None);

        // The next motion starts a new encoder from a keyframe that a new
        // viewer's decoder shows on its own.
        let later = moved + VIDEO_RELEASE + Duration::from_secs(5);
        paint(
            &mut screen,
            full,
            ColorU8::from_rgba(200, 200, 200, 255).premultiply(),
        );
        let restarted = video
            .encode(frame(&screen, vec![full], later))
            .expect("encodes");
        assert!(keyframe(&restarted));
        let [StreamFrame::Video { h264, .. }] = restarted.as_slice() else {
            panic!("expected video");
        };
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        let picture = decoder.decode(h264).expect("decodes").expect("a picture");
        assert_eq!(picture.dimensions(), (64, 48));
        assert_eq!(video.release_deadline(), Some(later + VIDEO_RELEASE));
    }

    #[test]
    fn motion_switches_to_h264_and_a_crisp_tile_follows_when_it_stops() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        // Odd sizes are padded to even ones for 4:2:0.
        let (width, height) = (101, 75);
        let mut screen = pixmap(width, height, ColorU8::from_rgba(30, 30, 30, 255));
        let full = rect(0, 0, 101, 75);

        let first = video
            .encode(frame(&screen, vec![full], start))
            .expect("encodes");
        let [
            StreamFrame::Video {
                ts_us: first_ts,
                keyframe: true,
                h264,
            },
        ] = first.as_slice()
        else {
            panic!("expected a keyframe, got {first:?}");
        };
        assert!(h264.starts_with(&[0, 0, 0, 1]) || h264.starts_with(&[0, 0, 1]));
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        let picture = decoder.decode(h264).expect("decodes").expect("a picture");
        assert_eq!(picture.dimensions(), (102, 76));

        paint(
            &mut screen,
            rect(0, 0, 80, 40),
            ColorU8::from_rgba(250, 250, 250, 255).premultiply(),
        );
        let moved = start + Duration::from_millis(16);
        let second = video
            .encode(frame(&screen, vec![rect(0, 0, 80, 40)], moved))
            .expect("encodes");
        let [
            StreamFrame::Video {
                ts_us,
                keyframe: false,
                ..
            },
        ] = second.as_slice()
        else {
            panic!("expected a delta frame, got {second:?}");
        };
        assert!(ts_us > first_ts);

        assert_eq!(
            video
                .poll_idle_refresh(moved + IDLE_REFRESH / 2)
                .expect("polls"),
            []
        );
        let refresh = video
            .poll_idle_refresh(moved + IDLE_REFRESH)
            .expect("polls");
        let [
            StreamFrame::Tile {
                x: 0,
                y: 0,
                width: 101,
                height: 75,
                webp,
            },
        ] = refresh.as_slice()
        else {
            panic!("expected one full tile, got {refresh:?}");
        };
        assert_eq!(decode_webp(webp), straight(&screen, full));
        assert_eq!(
            video
                .poll_idle_refresh(moved + Duration::from_secs(1))
                .expect("polls"),
            []
        );
    }

    #[test]
    fn a_restart_during_motion_sends_a_keyframe_next() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(30, 30, 30, 255));
        let full = rect(0, 0, 64, 48);
        let keyframe = |frames: Vec<StreamFrame>| match frames.as_slice() {
            [StreamFrame::Video { keyframe, h264, .. }] => (*keyframe, h264.clone()),
            other => panic!("expected one video frame, got {other:?}"),
        };
        let mut at = start;
        let mut step = |screen: &mut Pixmap, restart: bool| {
            at += Duration::from_millis(16);
            let shade = u8::try_from(at.duration_since(start).as_millis() % 200).expect("shade");
            paint(
                screen,
                rect(0, 0, 40, 30),
                ColorU8::from_rgba(shade, 255 - shade, 90, 255).premultiply(),
            );
            VideoFrame {
                restart,
                ..frame(screen, vec![full], at)
            }
        };
        assert!(keyframe(video.encode(step(&mut screen, false)).expect("encodes")).0);
        for _ in 0..3 {
            let (key, _) = keyframe(video.encode(step(&mut screen, false)).expect("encodes"));
            assert!(!key, "motion goes on in deltas");
        }

        // A new viewer: the next frame stands alone and decodes alone.
        let (key, h264) = keyframe(video.encode(step(&mut screen, true)).expect("encodes"));
        assert!(key, "a restart must start at a keyframe");
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        assert!(decoder.decode(&h264).expect("decodes").is_some());
        let (key, _) = keyframe(video.encode(step(&mut screen, false)).expect("encodes"));
        assert!(!key, "deltas follow from there");
    }

    #[test]
    fn a_recorded_seat_sends_small_rare_changes_as_h264_and_then_a_crisp_tile() {
        let start = Instant::now();
        let mut recorded = VideoEncoder::new(start).expect("encoder");
        recorded.set_recording(true);
        let mut unrecorded = VideoEncoder::new(start).expect("encoder");
        let mut screen = pixmap(64, 48, ColorU8::from_rgba(240, 240, 240, 255));
        let full = rect(0, 0, 64, 48);
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder");
        for video in [&mut recorded, &mut unrecorded] {
            let first = video
                .encode(frame(&screen, vec![full], start))
                .expect("encodes");
            let [
                StreamFrame::Video {
                    keyframe: true,
                    h264,
                    ..
                },
            ] = first.as_slice()
            else {
                panic!("expected a keyframe, got {first:?}");
            };
            if video.recording {
                assert!(decoder.decode(h264).expect("decodes").is_some());
            }
        }

        // A keystroke's worth, seconds apart: neither large nor frequent.
        let mut at = start;
        for key in 0..3_u8 {
            at += Duration::from_secs(2);
            let typed = rect(4 + i32::from(key) * 6, 4, 5, 8);
            paint(
                &mut screen,
                typed,
                ColorU8::from_rgba(20, 20, 20, 255).premultiply(),
            );
            let small = unrecorded
                .encode(frame(&screen, vec![typed], at))
                .expect("encodes");
            assert!(
                matches!(small.as_slice(), [StreamFrame::Tile { .. }]),
                "an unrecorded Seat sends a tile: {small:?}"
            );
            let video = recorded
                .encode(frame(&screen, vec![typed], at))
                .expect("encodes");
            let [
                StreamFrame::Video {
                    keyframe: false,
                    h264,
                    ..
                },
            ] = video.as_slice()
            else {
                panic!("a recorded Seat sends an H.264 delta: {video:?}");
            };
            assert!(decoder.decode(h264).expect("decodes").is_some());
            // Viewers get the screen crisp again once it settles.
            assert_eq!(
                recorded
                    .poll_idle_refresh(at + IDLE_REFRESH / 2)
                    .expect("polls"),
                []
            );
            let refresh = recorded
                .poll_idle_refresh(at + IDLE_REFRESH)
                .expect("polls");
            let [StreamFrame::Tile { webp, .. }] = refresh.as_slice() else {
                panic!("expected one full tile, got {refresh:?}");
            };
            assert_eq!(decode_webp(webp), straight(&screen, full));
        }
    }

    #[test]
    fn recording_from_mid_stream_starts_at_a_keyframe() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let screen = pixmap(64, 48, ColorU8::from_rgba(1, 2, 3, 255));
        let full = rect(0, 0, 64, 48);
        let kinds: Vec<Option<bool>> = (0..4_u64)
            .map(|i| {
                if i == 2 {
                    video.set_recording(true);
                }
                let at = start + Duration::from_millis(16 * i);
                match video
                    .encode(frame(&screen, vec![full], at))
                    .expect("encodes")
                    .as_slice()
                {
                    [StreamFrame::Video { keyframe, .. }] => Some(*keyframe),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(kinds, [Some(true), Some(false), Some(true), Some(false)]);
    }

    #[test]
    fn screens_too_large_for_h264_or_webp_go_out_as_split_tiles() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let screen = pixmap(16_400, 2, ColorU8::from_rgba(1, 2, 3, 255));
        let frames = video
            .encode(frame(&screen, vec![rect(0, 0, 16_400, 2)], start))
            .expect("encodes");
        let mut spans: Vec<(u16, u16)> = frames
            .iter()
            .map(|frame| match frame {
                StreamFrame::Tile {
                    x,
                    width,
                    height: 2,
                    ..
                } => (*x, *width),
                other => panic!("expected tiles, got {other:?}"),
            })
            .collect();
        spans.sort_unstable();
        assert_eq!(spans, vec![(0, 8200), (8200, 8200)]);
    }

    /// 20 ms of a 440 Hz tone.
    fn tone() -> Vec<i16> {
        (0..AUDIO_FRAME_SAMPLES / 2)
            .flat_map(|frame| {
                let phase =
                    TAU * 440.0 * f32::from(u16::try_from(frame).expect("frame")) / 48_000.0;
                let sample = to_sample(phase.sin() * 8000.0);
                [sample, sample]
            })
            .collect()
    }

    /// The timestamp of an encoded audio chunk.
    fn audio_ts(encoded: Option<&StreamFrame>) -> u64 {
        let Some(StreamFrame::Audio { ts_us, .. }) = encoded else {
            panic!("expected audio, got {encoded:?}");
        };
        *ts_us
    }

    #[test]
    fn silence_sends_nothing_after_a_short_tail() {
        let start = Instant::now();
        let mut audio = AudioEncoder::new(start).expect("encoder");
        let silence = vec![0_i16; AUDIO_FRAME_SAMPLES];
        let chunk = |index: u64| start + Duration::from_micros(index * AUDIO_FRAME_US);

        assert_eq!(audio.encode(&silence, chunk(0)).expect("encodes"), None);
        let Some(StreamFrame::Audio { ts_us, opus }) =
            audio.encode(&tone(), chunk(1)).expect("encodes")
        else {
            panic!("expected audio");
        };
        assert_eq!(ts_us, AUDIO_FRAME_US);
        let mut decoder =
            mousiki::Decoder::new(AUDIO_SAMPLE_RATE, mousiki::Channels::Stereo).expect("decoder");
        let mut pcm = vec![0_i16; AUDIO_FRAME_SAMPLES * 3];
        assert_eq!(
            decoder.decode(&opus, &mut pcm, false).expect("decodes"),
            960
        );

        let tail = (2..)
            .take(usize::from(AUDIO_HANGOVER) + 1)
            .map(|index| {
                audio
                    .encode(&silence, chunk(index))
                    .expect("encodes")
                    .is_some()
            })
            .collect::<Vec<_>>();
        assert_eq!(tail, [true, true, true, true, true, false]);
        assert!(matches!(
            audio.encode(&silence[..10], chunk(8)),
            Err(EncodeError::PcmLength(10))
        ));
    }

    #[test]
    fn audio_timestamps_follow_capture_time_across_late_starts_and_drops() {
        let start = Instant::now();
        let mut audio = AudioEncoder::new(start).expect("encoder");
        let tone = tone();
        let silence = vec![0i16; AUDIO_FRAME_SAMPLES];
        let at = |ms: u64| start + Duration::from_millis(ms);

        // Skipped silent chunks never push future sound ahead of capture time.
        for _ in 0..5 {
            assert!(audio.encode(&silence, at(480)).expect("encodes").is_none());
        }
        // Sound that starts half a second into the stream is stamped there.
        assert_eq!(
            audio_ts(audio.encode(&tone, at(500)).expect("encodes").as_ref()),
            500_000
        );
        // Three chunks dropped: the next one keeps its own time.
        assert_eq!(
            audio_ts(audio.encode(&tone, at(580)).expect("encodes").as_ref()),
            580_000
        );
        // Chunks captured in a burst follow on, 20 ms apart.
        assert_eq!(
            audio_ts(audio.encode(&tone, at(581)).expect("encodes").as_ref()),
            600_000
        );
        assert_eq!(
            audio_ts(audio.encode(&tone, at(620)).expect("encodes").as_ref()),
            620_000
        );
        // After the 100 ms hangover tail, another silence burst leaves the
        // clock anchored to capture time when sound resumes.
        for i in 0..AUDIO_HANGOVER {
            let t = 640 + u64::from(i) * 20;
            assert!(audio.encode(&silence, at(t)).expect("encodes").is_some());
        }
        for _ in 0..5 {
            assert!(audio.encode(&silence, at(800)).expect("encodes").is_none());
        }
        assert_eq!(
            audio_ts(audio.encode(&tone, at(820)).expect("encodes").as_ref()),
            820_000
        );
        // Timestamps before the epoch saturate cleanly to 0 on a fresh encoder.
        let mut fresh = AudioEncoder::new(at(50)).expect("encoder");
        assert_eq!(
            audio_ts(fresh.encode(&tone, start).expect("encodes").as_ref()),
            0
        );
    }

    #[test]
    fn the_pipeline_stamps_audio_by_capture_time_on_the_video_clock() {
        let start = Instant::now();
        let (pipeline, output) = EncoderPipeline::spawn(start).expect("pipeline");
        let at = |ms: u64| start + Duration::from_millis(ms);
        // A chunk after a late start, then one after four were dropped.
        for ms in [1000, 1100] {
            assert!(pipeline.try_submit_audio_at(tone(), at(ms)));
            let frame = output.recv_timeout(Duration::from_secs(5)).expect("audio");
            assert_eq!(audio_ts(Some(&frame)), ms * 1000);
        }
    }

    /// Paints every tile `output` yields until it goes quiet onto `viewer`.
    fn apply_tiles(viewer: &mut Pixmap, output: &Receiver<StreamFrame>) {
        while let Ok(frame) = output.recv_timeout(Duration::from_millis(500)) {
            let StreamFrame::Tile {
                x,
                y,
                width,
                height,
                webp,
            } = frame
            else {
                panic!("expected tiles, got {frame:?}");
            };
            let area = rect(
                i32::from(x),
                i32::from(y),
                i32::from(width),
                i32::from(height),
            );
            let rgba = decode_webp(&webp);
            for (index, pixel) in (0..).zip(rgba.as_chunks::<4>().0) {
                let at = rect(
                    area.x() + index % area.width(),
                    area.y() + index / area.width(),
                    1,
                    1,
                );
                let color =
                    ColorU8::from_rgba(pixel[0], pixel[1], pixel[2], pixel[3]).premultiply();
                paint(viewer, at, color);
            }
        }
    }

    #[test]
    fn screens_too_small_for_h264_go_out_as_tiles() {
        let start = Instant::now();
        let mut video = VideoEncoder::new(start).expect("encoder");
        let screen = pixmap(13, 40, ColorU8::from_rgba(9, 9, 9, 255));
        for i in 0..10 {
            let at = start + Duration::from_millis(10 * i);
            let frames = video
                .encode(frame(&screen, vec![rect(0, 0, 13, 40)], at))
                .expect("encodes");
            assert!(
                matches!(frames.as_slice(), [StreamFrame::Tile { .. }]),
                "{frames:?}"
            );
        }
    }

    #[test]
    fn dropping_the_stream_stops_the_pipeline() {
        let start = Instant::now();
        let (pipeline, output) = EncoderPipeline::spawn(start).expect("pipeline");
        drop(output);
        let screen = pixmap(16, 16, ColorU8::from_rgba(1, 1, 1, 255));
        let stopped = (0..200u64).any(|i| {
            let at = start + Duration::from_secs(i);
            let submitted = pipeline.try_submit(frame(&screen, vec![rect(0, 0, 4, 4)], at));
            thread::sleep(Duration::from_millis(10));
            submitted == Submitted::Stopped
        });
        assert!(stopped, "the pipeline must report its thread stopped");
    }

    /// A frame of a new size that replaces a stale one of the old size
    /// repaints all of itself, whatever its own damage.
    #[test]
    fn a_resize_while_stalled_repaints_the_whole_new_screen() {
        let start = Instant::now();
        let (pipeline, output) = EncoderPipeline::spawn(start).expect("pipeline");
        let white = pixmap(64, 64, ColorU8::from_rgba(255, 255, 255, 255));
        // 16 separate cells make 16 tiles a frame: a few fill the output.
        let cells: Vec<Rect> = (0..16)
            .map(|i| rect(i % 4 * 16, i / 4 * 16, 2, 2))
            .collect();
        // Stalled: the output is full and frames wait behind the thread.
        let mut second = 0;
        loop {
            assert!(second < 200, "the thread never stalled");
            let at = start + Duration::from_secs(second);
            let submitted = pipeline.try_submit(frame(&white, cells.clone(), at));
            second += 1;
            if output.is_full() && submitted == Submitted::ReplacedStale {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Let the thread settle, blocked handing over output.
        thread::sleep(Duration::from_millis(100));
        let corner = vec![rect(40, 40, 4, 4)];
        for _ in 0..FRAME_QUEUE {
            second += 1;
            let at = start + Duration::from_secs(second);
            let _ = pipeline.try_submit(frame(&white, corner.clone(), at));
        }
        let red = pixmap(14, 14, ColorU8::from_rgba(255, 0, 0, 255));
        let at = start + Duration::from_secs(second + 1);
        assert_eq!(
            pipeline.try_submit(frame(&red, vec![rect(0, 0, 1, 1)], at)),
            Submitted::ReplacedStale
        );

        let mut viewer = pixmap(64, 64, ColorU8::from_rgba(0, 0, 0, 255));
        apply_tiles(&mut viewer, &output);
        let whole = rect(0, 0, 14, 14);
        assert_eq!(straight(&viewer, whole), straight(&red, whole));
    }

    /// The test never reads the output, so the encoder thread stalls and
    /// later frames replace stale ones. A viewer applying every tile still
    /// ends with every change.
    #[test]
    fn a_stalled_consumer_drops_stale_frames_but_never_their_damage() {
        let start = Instant::now();
        let (pipeline, output) = EncoderPipeline::spawn(start).expect("pipeline");
        let background = ColorU8::from_rgba(255, 255, 255, 255);
        // Wide enough that merged damage never reaches the motion share.
        let mut screen = pixmap(512, 64, background);
        let cells: Vec<(Rect, PremultipliedColorU8)> = (0..64u8)
            .map(|i| {
                let (column, row) = (i32::from(i % 8), i32::from(i / 8));
                let color = ColorU8::from_rgba(i * 4, 255 - i * 4, 128, 255).premultiply();
                (rect(column * 8, row * 8, 4, 4), color)
            })
            .collect();

        let mut replaced = 0;
        for (index, &(cell, color)) in (0u64..).zip(&cells) {
            paint(&mut screen, cell, color);
            // A second apart: updates too rare to count as motion.
            let at = start + Duration::from_secs(index);
            if pipeline.try_submit(frame(&screen, vec![cell], at)) == Submitted::ReplacedStale {
                replaced += 1;
            }
        }
        assert!(replaced > 0, "a stalled thread must make frames give way");

        let mut viewer = pixmap(512, 64, ColorU8::from_rgba(0, 0, 0, 255));
        apply_tiles(&mut viewer, &output);
        for (cell, _) in cells {
            assert_eq!(straight(&viewer, cell), straight(&screen, cell), "{cell:?}");
        }
    }
}
