//! The Seat's speaker: 20 ms chunks of 48 kHz stereo PCM from a capture
//! stream into the encoder.
//!
//! [`AudioPump`] reads raw `s16le` PCM from any [`Read`]: the virtual
//! speaker's monitor on Linux ([`Speaker`]), a FIFO, or a test's bytes.
//! It plays each chunk at the [`AudioControl`]'s volume, read afresh for
//! every chunk. Muted or at zero, while nobody watches the stream, or
//! silent past the encoder's tail, it still reads every chunk, so the
//! stream never backs up, but hands the encoder none. Chunks reuse the
//! buffers the encoder is done with.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use crate::encoder::{AUDIO_FRAME_SAMPLES, AUDIO_HANGOVER, EncoderPipeline, is_silent};

/// Bytes in one 20 ms chunk of 48 kHz stereo `s16le`.
pub const CHUNK_BYTES: usize = AUDIO_FRAME_SAMPLES * 2;

const CHUNK_DURATION: Duration = Duration::from_millis(20);

/// The loudest volume, at which samples pass as they are.
pub const MAX_VOLUME: u8 = 100;

/// The Seat's sound as the shell sets it, shared with the pump without a
/// lock: whether it is muted, and its volume from 0 to [`MAX_VOLUME`].
/// Both live in one byte, so a chunk never reads one changed and the
/// other not.
#[derive(Debug)]
pub struct AudioControl {
    /// [`MUTED`] or not, with the volume in the bits below it.
    state: AtomicU8,
}

/// The bit of [`AudioControl`]'s byte that mutes it, above every volume.
const MUTED: u8 = 1 << 7;
const _: () = assert!(MAX_VOLUME < MUTED);

impl Default for AudioControl {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(MAX_VOLUME),
        }
    }
}

impl AudioControl {
    /// Mutes the sound, or turns it back on, at `volume`, from the next
    /// chunk on.
    pub fn set(&self, muted: bool, volume: u8) {
        let muted = if muted { MUTED } else { 0 };
        self.state
            .store(muted | volume.min(MAX_VOLUME), Ordering::Release);
    }

    /// Whether the sound is muted, and its volume.
    fn get(&self) -> (bool, u8) {
        let state = self.state.load(Ordering::Acquire);
        (state & MUTED != 0, state & !MUTED)
    }

    /// Whether the sound is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.get().0
    }

    /// The volume, from 0 to [`MAX_VOLUME`].
    #[must_use]
    pub fn volume(&self) -> u8 {
        self.get().1
    }

    /// The gain a chunk is played at now.
    fn level(&self) -> Level {
        match self.get() {
            (true, _) | (false, 0) => Level::Silent,
            (false, MAX_VOLUME..) => Level::Full,
            // Perceptual: the square of its share of the loudest.
            (false, volume) => Level::Scaled(u32::from(volume) * u32::from(volume)),
        }
    }
}

/// The gain a chunk is played at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// Not played: nothing is encoded.
    Silent,
    /// As captured.
    Full,
    /// Scaled by this many ten-thousandths, fewer than ten thousand.
    Scaled(u32),
}

/// Puts `bytes`, `s16le` samples, into `out` as samples at `level`; false,
/// leaving `out` as it was, when not played.
fn samples(bytes: &[u8], level: Level, out: &mut Vec<i16>) -> bool {
    let samples = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample));
    match level {
        Level::Silent => return false,
        Level::Full => {
            out.clear();
            out.extend(samples);
        }
        Level::Scaled(gain) => {
            out.clear();
            out.extend(samples.map(|sample| {
                // Rounded to the nearest, halves away from zero; never
                // louder than the sample, so it always fits.
                let scaled = i64::from(sample) * i64::from(gain);
                let rounded = (2 * scaled + scaled.signum() * 10_000) / 20_000;
                i16::try_from(rounded).unwrap_or(sample)
            }));
        }
    }
    true
}

/// Moves PCM from a capture stream into the encoder, chunk by chunk.
#[derive(Debug)]
pub struct AudioPump {
    encoder: Arc<EncoderPipeline>,
    stop: Arc<AtomicBool>,
    control: Arc<AudioControl>,
}

impl AudioPump {
    /// A pump into `encoder`, at `control`'s volume.
    #[must_use]
    pub fn new(encoder: Arc<EncoderPipeline>, control: Arc<AudioControl>) -> Self {
        Self {
            encoder,
            stop: Arc::new(AtomicBool::new(false)),
            control,
        }
    }

    /// Set it to stop the pump after the chunk it is reading.
    #[must_use]
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Reads chunks from `source` until it ends or the pump is stopped,
    /// submitting each at the volume set then, with the time its first
    /// sample was captured, unless muted or at zero. A chunk the encoder
    /// has no room for is dropped, leaving a gap rather than lag. Returns
    /// how many whole chunks were read.
    ///
    /// # Errors
    ///
    /// When reading fails.
    pub fn run(&self, mut source: impl Read) -> io::Result<u64> {
        let mut bytes = vec![0; CHUNK_BYTES];
        let mut chunks = 0;
        // A buffer kept from a chunk not handed over, for the next.
        let mut kept: Option<Vec<i16>> = None;
        // Silent chunks in a row: past the encoder's tail, it would send
        // none of them.
        let mut quiet = u8::MAX;
        while !self.stop.load(Ordering::Acquire) {
            if !read_chunk(&mut source, &mut bytes)? {
                break;
            }
            chunks += 1;
            if !self.encoder.is_watched() {
                continue;
            }
            let mut pcm = kept.take().unwrap_or_else(|| self.encoder.pcm_buffer());
            if !samples(&bytes, self.control.level(), &mut pcm) {
                kept = Some(pcm);
                continue;
            }
            quiet = if is_silent(&pcm) {
                quiet.saturating_add(1)
            } else {
                0
            };
            if quiet > AUDIO_HANGOVER {
                kept = Some(pcm);
                continue;
            }
            let now = Instant::now();
            let at = now.checked_sub(CHUNK_DURATION).unwrap_or(now);
            // A full queue drops the chunk: the encoder is behind.
            let _ = self.encoder.try_submit_audio_at(pcm, at);
        }
        Ok(chunks)
    }
}

/// Fills `chunk`; `false` at the end of the stream, where a partial chunk
/// is dropped.
fn read_chunk(source: &mut impl Read, chunk: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < chunk.len() {
        match source.read(&mut chunk[filled..]) {
            Ok(0) => return Ok(false),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
pub use speaker::Speaker;

#[cfg(target_os = "linux")]
mod speaker {
    use std::path::{Path, PathBuf};
    use std::process::{ChildStdout, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{AudioControl, AudioPump};
    use crate::encoder::EncoderPipeline;
    use crate::init::{OwnedChild, SeatUser};

    /// The null sink apps play into.
    const SINK: &str = "hotseat_sink";
    /// How long the sound server gets to open its socket.
    const STARTUP_TRIES: u32 = 100;
    const STARTUP_POLL: Duration = Duration::from_millis(20);

    /// The speaker's processes. Owned children are killed only while
    /// still theirs, never after PID 1's reaper collected them, so a
    /// recycled PID is never signalled.
    type Children = Mutex<Vec<OwnedChild>>;

    /// A virtual speaker: a `PulseAudio` server with one null sink, whose
    /// monitor `parec` captures into an [`AudioPump`], at its
    /// [`AudioControl`]'s volume. Dropping it stops both.
    #[derive(Debug)]
    pub struct Speaker {
        stop: Arc<AtomicBool>,
        children: Arc<Children>,
        thread: Option<JoinHandle<()>>,
    }

    impl Speaker {
        /// The socket apps reach the speaker on, as `PULSE_SERVER` names
        /// it.
        #[must_use]
        pub fn server(runtime_dir: &Path) -> String {
            format!("unix:{}", socket(runtime_dir).display())
        }

        /// Starts the speaker on its own thread, at `control`'s volume.
        /// When `pulseaudio` or `parec` is missing, it logs that and
        /// the Seat stays silent.
        #[must_use]
        pub fn start(
            encoder: Arc<EncoderPipeline>,
            control: Arc<AudioControl>,
            runtime_dir: &Path,
            home: &Path,
            user: Option<SeatUser>,
        ) -> Self {
            let pump = AudioPump::new(encoder, control);
            let stop = pump.stop_flag();
            let children = Arc::new(Mutex::new(Vec::new()));
            let spawned = Arc::clone(&children);
            let runtime_dir = runtime_dir.to_path_buf();
            let home = home.to_path_buf();
            let thread = thread::Builder::new()
                .name("hotseat-audio".to_owned())
                .spawn(move || {
                    run(&pump, &runtime_dir, &home, user, &spawned);
                    // However the speaker ended, nothing it started is
                    // left running: a sound server without its capture
                    // is of no use.
                    stop_children(&spawned);
                })
                .map_err(|error| tracing::warn!(%error, "the audio thread couldn't start"))
                .ok();
            Self {
                stop,
                children,
                thread,
            }
        }
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // Killing `parec` ends the pump's read.
            stop_children(&self.children);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn stop_children(children: &Children) {
        let stopped = std::mem::take(&mut *children.lock().unwrap_or_else(PoisonError::into_inner));
        for child in stopped {
            if let Err(error) = child.stop() {
                tracing::warn!(%error, "a speaker process couldn't be stopped");
            }
        }
    }

    fn socket(runtime_dir: &Path) -> PathBuf {
        runtime_dir.join("pulse").join("native")
    }

    pub(super) fn server_command(runtime_dir: &Path, home: &Path) -> Command {
        let socket = socket(runtime_dir);
        let mut server = Command::new("pulseaudio");
        server
            .args([
                "--daemonize=no",
                "--exit-idle-time=-1",
                "--disallow-exit",
                "-n",
            ])
            .arg(format!("--load=module-null-sink sink_name={SINK}"))
            .arg(format!(
                "--load=module-native-protocol-unix socket={} auth-anonymous=1",
                socket.display()
            ))
            // `pulseaudio` aborts if `HOME` points to root's 0700 home after
            // dropping privileges to `seat`.
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        server
    }

    pub(super) fn capture_command(runtime_dir: &Path, home: &Path) -> Command {
        let mut capture = Command::new("parec");
        capture
            .arg(format!("--server={}", Speaker::server(runtime_dir)))
            .args([
                "--raw",
                "--rate=48000",
                "--channels=2",
                "--format=s16le",
                "--latency-msec=20",
                "-d",
            ])
            .arg(format!("{SINK}.monitor"))
            .env("HOME", home)
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        capture
    }

    fn run(
        pump: &AudioPump,
        runtime_dir: &Path,
        home: &Path,
        user: Option<SeatUser>,
        children: &Children,
    ) {
        let socket = socket(runtime_dir);
        let _ = std::fs::remove_file(&socket);

        let mut server = server_command(runtime_dir, home);
        if spawn_owned(&mut server, user, pump, children).is_err() {
            return;
        }
        let mut tries = 0;
        while !socket.exists() {
            tries += 1;
            if tries > STARTUP_TRIES || pump.stop_flag().load(Ordering::Acquire) {
                tracing::warn!("the sound server didn't open its socket; the Seat stays silent");
                return;
            }
            thread::sleep(STARTUP_POLL);
        }

        let mut capture = capture_command(runtime_dir, home);
        let Ok(Some(stdout)) = spawn_owned(&mut capture, user, pump, children) else {
            return;
        };
        match pump.run(stdout) {
            Ok(_) => tracing::debug!("the speaker's capture ended"),
            Err(error) => tracing::warn!(%error, "reading the speaker failed"),
        }
    }

    /// A child that couldn't start, or wasn't started as the speaker
    /// stops.
    struct NotStarted;

    /// Spawns a child the speaker owns, returning its piped stdout, if
    /// any.
    fn spawn_owned(
        command: &mut Command,
        user: Option<SeatUser>,
        pump: &AudioPump,
        children: &Children,
    ) -> Result<Option<ChildStdout>, NotStarted> {
        if let Some(user) = user {
            user.apply(command);
        }
        // Holding the lock while spawning means `Drop` stops every child
        // it can see, and none starts after it.
        let mut list = children.lock().unwrap_or_else(PoisonError::into_inner);
        if pump.stop_flag().load(Ordering::Acquire) {
            return Err(NotStarted);
        }
        match OwnedChild::spawn(command) {
            Ok(mut child) => {
                let stdout = child.take_stdout();
                list.push(child);
                Ok(stdout)
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    program = ?command.get_program(),
                    "the speaker couldn't start; the Seat stays silent"
                );
                Err(NotStarted)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::thread;

    use crossbeam_channel::Receiver;
    use hotseat_proto::StreamFrame;

    use super::*;

    /// Hands out one chunk per read, paced so the encoder keeps up, like
    /// a real capture stream.
    struct Paced {
        chunks: Vec<Vec<u8>>,
    }

    impl Read for Paced {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.chunks.is_empty() {
                return Ok(0);
            }
            thread::sleep(Duration::from_millis(5));
            let chunk = self.chunks.remove(0);
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the tone stays within the i16 range"
    )]
    fn tone_chunk(index: usize) -> Vec<u8> {
        (0..AUDIO_FRAME_SAMPLES / 2)
            .flat_map(|frame| {
                #[expect(clippy::cast_precision_loss, reason = "sample indices are small")]
                let t = (index * AUDIO_FRAME_SAMPLES / 2 + frame) as f32 / 48_000.0;
                let sample = ((t * 440.0 * TAU).sin() * 8000.0).round() as i16;
                // Left and right.
                [sample, sample]
            })
            .flat_map(i16::to_le_bytes)
            .collect()
    }

    fn pump() -> (AudioPump, Receiver<StreamFrame>) {
        let (pipeline, output) = EncoderPipeline::spawn(Instant::now()).expect("encoder");
        let pump = AudioPump::new(Arc::new(pipeline), Arc::default());
        (pump, output)
    }

    /// The audio frames the encoder made of `count` chunks, waiting for
    /// each.
    fn audio_frames(output: &Receiver<StreamFrame>, count: usize) -> Vec<u64> {
        let mut timestamps = Vec::new();
        while timestamps.len() < count {
            match output
                .recv_timeout(Duration::from_secs(5))
                .expect("audio frame")
            {
                StreamFrame::Audio { ts_us, opus } => {
                    assert_ne!(opus, [] as [u8; 0]);
                    timestamps.push(ts_us);
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        timestamps
    }

    #[test]
    fn pcm_chunks_become_opus_frames_until_the_stream_ends() {
        let (pump, output) = pump();
        let mut chunks: Vec<Vec<u8>> = (0..5).map(tone_chunk).collect();
        // A trailing partial chunk is not audio.
        chunks.push(vec![0; CHUNK_BYTES / 2]);
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 5);

        let timestamps = audio_frames(&output, 5);
        assert!(
            timestamps
                .windows(2)
                .all(|pair| pair[1] >= pair[0] + 20_000)
        );
    }

    #[test]
    fn a_muted_silent_or_unwatched_pump_reads_every_chunk_but_encodes_none_until_heard() {
        let (pipeline, output) = EncoderPipeline::spawn(Instant::now()).expect("encoder");
        let pipeline = Arc::new(pipeline);
        let control = Arc::new(AudioControl::default());
        let pump = AudioPump::new(Arc::clone(&pipeline), Arc::clone(&control));
        for (muted, volume, watched) in [
            (true, MAX_VOLUME, true),
            (false, 0, true),
            (false, MAX_VOLUME, false),
        ] {
            control.set(muted, volume);
            pipeline.set_watched(watched);
            let chunks = (0..4).map(tone_chunk).collect();
            assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 4, "drained");
            assert!(
                output.recv_timeout(Duration::from_millis(200)).is_err(),
                "nothing encoded muted {muted} at {volume}, watched {watched}"
            );
        }
        pipeline.set_watched(true);

        // Silence past the encoder's tail is never handed over.
        control.set(false, MAX_VOLUME);
        let chunks = (0..4).map(|_| vec![0; CHUNK_BYTES]).collect();
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 4);
        assert!(output.recv_timeout(Duration::from_millis(200)).is_err());

        control.set(false, 40);
        let chunks = (0..3).map(tone_chunk).collect();
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 3);
        assert_eq!(audio_frames(&output, 3).len(), 3);
    }

    #[test]
    fn the_volume_scales_samples_by_its_square_and_full_passes_them_as_they_are() {
        let bytes: Vec<u8> = [10_000_i16, -10_000, i16::MAX, i16::MIN, 1, 0]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let played = |control: &AudioControl| {
            let mut out = Vec::new();
            samples(&bytes, control.level(), &mut out).then_some(out)
        };
        let at = |volume: u8| {
            let control = AudioControl::default();
            control.set(false, volume);
            played(&control)
        };
        assert_eq!(
            at(MAX_VOLUME),
            Some(vec![10_000, -10_000, i16::MAX, i16::MIN, 1, 0])
        );
        // Half the volume is a quarter of the amplitude, rounded.
        assert_eq!(at(50), Some(vec![2_500, -2_500, 8_192, -8_192, 0, 0]));
        assert_eq!(at(10), Some(vec![100, -100, 328, -328, 0, 0]));
        assert_eq!(at(0), None);
        let control = AudioControl::default();
        control.set(true, 80);
        assert_eq!(played(&control), None);
        assert_eq!(control.volume(), 80, "muting keeps the volume");
    }

    #[test]
    fn a_stopped_pump_reads_nothing_more() {
        let (pump, _output) = pump();
        pump.stop_flag().store(true, Ordering::Release);
        let chunks = vec![tone_chunk(0)];
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn speaker_commands_set_seat_home_and_runtime_dir() {
        use std::ffi::OsStr;
        use std::path::Path;

        let runtime = Path::new("/run/hotseat");
        let home = Path::new("/home/seat");
        for command in [
            speaker::server_command(runtime, home),
            speaker::capture_command(runtime, home),
        ] {
            let envs: Vec<_> = command.get_envs().collect();
            assert!(
                envs.contains(&(OsStr::new("HOME"), Some(home.as_os_str()))),
                "missing HOME in {envs:?}"
            );
            assert!(
                envs.contains(&(OsStr::new("XDG_RUNTIME_DIR"), Some(runtime.as_os_str()))),
                "missing XDG_RUNTIME_DIR in {envs:?}"
            );
        }
        let capture = speaker::capture_command(runtime, home);
        let args: Vec<_> = capture.get_args().collect();
        assert!(
            args.contains(&OsStr::new("--latency-msec=20")),
            "missing low-latency capture flag in {args:?}"
        );
    }
}
