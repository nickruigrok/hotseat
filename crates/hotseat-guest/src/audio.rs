//! The Seat's speaker: 20 ms chunks of 48 kHz stereo PCM from a capture
//! stream into the encoder.
//!
//! [`AudioPump`] reads raw `s16le` PCM from any [`Read`]: the virtual
//! speaker's monitor on Linux ([`Speaker`]), a FIFO, or a test's bytes.
//! Muted, it still reads every chunk, so the stream never backs up, but
//! encodes none.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::encoder::{AUDIO_FRAME_SAMPLES, EncoderPipeline};

/// Bytes in one 20 ms chunk of 48 kHz stereo `s16le`.
pub const CHUNK_BYTES: usize = AUDIO_FRAME_SAMPLES * 2;

const CHUNK_DURATION: Duration = Duration::from_millis(20);

/// Moves PCM from a capture stream into the encoder, chunk by chunk.
#[derive(Debug)]
pub struct AudioPump {
    encoder: Arc<EncoderPipeline>,
    stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
}

impl AudioPump {
    /// A pump into `encoder`, silent while `muted` is set.
    #[must_use]
    pub fn new(encoder: Arc<EncoderPipeline>, muted: Arc<AtomicBool>) -> Self {
        Self {
            encoder,
            stop: Arc::new(AtomicBool::new(false)),
            muted,
        }
    }

    /// Set it to stop the pump after the chunk it is reading.
    #[must_use]
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    /// Reads chunks from `source` until it ends or the pump is stopped,
    /// submitting each with the time its first sample was captured, unless
    /// muted. A chunk the encoder has no room for is dropped, leaving a gap
    /// rather than lag. Returns how many whole chunks were read.
    ///
    /// # Errors
    ///
    /// When reading fails.
    pub fn run(&self, mut source: impl Read) -> io::Result<u64> {
        let mut bytes = vec![0; CHUNK_BYTES];
        let mut chunks = 0;
        while !self.stop.load(Ordering::Acquire) {
            if !read_chunk(&mut source, &mut bytes)? {
                break;
            }
            chunks += 1;
            if self.muted.load(Ordering::Acquire) {
                continue;
            }
            let now = Instant::now();
            let at = now.checked_sub(CHUNK_DURATION).unwrap_or(now);
            let pcm = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample))
                .collect();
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

    use super::AudioPump;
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
    /// monitor `parec` captures into an [`AudioPump`], silent while its
    /// mute flag is set. Dropping it stops both.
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

        /// Starts the speaker on its own thread, silent while `muted` is
        /// set. When `pulseaudio` or `parec` is missing, it logs that and
        /// the Seat stays silent.
        #[must_use]
        pub fn start(
            encoder: Arc<EncoderPipeline>,
            muted: Arc<AtomicBool>,
            runtime_dir: &Path,
            home: &Path,
            user: Option<SeatUser>,
        ) -> Self {
            let pump = AudioPump::new(encoder, muted);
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
        let pump = AudioPump::new(Arc::new(pipeline), Arc::new(AtomicBool::new(false)));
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
    fn a_muted_pump_reads_every_chunk_but_encodes_none_until_unmuted() {
        let (pipeline, output) = EncoderPipeline::spawn(Instant::now()).expect("encoder");
        let muted = Arc::new(AtomicBool::new(true));
        let pump = AudioPump::new(Arc::new(pipeline), Arc::clone(&muted));
        let chunks = (0..4).map(tone_chunk).collect();
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 4, "drained");
        assert!(
            output.recv_timeout(Duration::from_millis(200)).is_err(),
            "nothing encoded"
        );

        muted.store(false, Ordering::Release);
        let chunks = (0..3).map(tone_chunk).collect();
        assert_eq!(pump.run(Paced { chunks }).expect("pumps"), 3);
        assert_eq!(audio_frames(&output, 3).len(), 3);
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
