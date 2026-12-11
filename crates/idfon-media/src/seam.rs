//! Platform adapter seam for media capture and rendering.
//!
//! idfon code depends on these traits and constructors. Only this module (and
//! the concrete adapter impls) references upstream `moq-ext-sources`/`moq_audio`
//! source types, so a moq change lands here instead of in every shell.
//!
//! Capture adapters are constructed once and consumed into a source; render
//! adapters are live sinks invoked per decoded frame.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use iroh_live::media::{AudioFormat, AudioSource, FileEnd, VideoFormat, VideoSource};
use moq_audio::{Format, Frame as AudioFrame};
use moq_video::Frame as VideoFrame;
use n0_future::{boxed::BoxStream, StreamExt as _};

/// Audio format the capture side produces / the playback side consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInput {
    pub format: Format,
    pub sample_rate: u32,
    pub channels: u32,
}

/// Capture side: produces the [`AudioSource`] a publisher ingests.
pub trait AudioCapture: Send {
    fn into_source(self: Box<Self>) -> AudioSource;
}

/// Capture side: produces the [`VideoSource`] a publisher ingests.
pub trait VideoCapture: Send {
    fn into_source(self: Box<Self>) -> VideoSource;
}

/// Decoded video sink: platform renderer, disk artifact, or test double.
pub trait VideoRender: Send + Sync {
    fn present(&self, frame: VideoFrame);
    /// No live frames are available any more (peer camera off / track ended).
    fn clear(&self) {}
}

/// Decoded-audio sink: platform playback or the bundled device engine.
///
/// `write` takes interleaved PCM in `input()`'s layout, already gain-applied
/// by the caller. `buffered` is the sink's lead over the speaker (zero for
/// sinks that pace themselves).
pub trait AudioPlayback: Send {
    fn input(&self) -> AudioInput;
    fn write(&mut self, pcm: &[u8], pts_us: u64) -> anyhow::Result<()>;
    fn buffered(&self) -> Duration {
        Duration::ZERO
    }
    fn set_volume(&mut self, volume: f32) {
        let _ = volume;
    }
    /// The sender declared a pause (a voice encode withholds silence) or ended
    /// it: playout running dry during a pause is the silence it stands for,
    /// not a dropout.
    fn set_paused(&self, paused: bool) {
        let _ = paused;
    }
    /// Playout trouble since the last call (sinks that do not pace themselves
    /// see none).
    fn take_trouble(&self) -> PlayoutTrouble {
        PlayoutTrouble::default()
    }
}

/// What went wrong at the speaker end of [`PacedPlayback`]: the audible
/// dropouts the arrival counters cannot see.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayoutTrouble {
    /// Each time playout ran dry outside a declared pause: when it ran dry,
    /// and how long the listener heard nothing before it resumed.
    pub starvations: Vec<(std::time::Instant, Duration)>,
    /// Chunks handed to the sink more than one chunk late: the pacing thread
    /// woke late, so a sink that keeps one chunk ahead ran dry.
    pub late_emits: u64,
}

/// Where [`PacedPlayback`] hands each paced chunk of interleaved PCM: called
/// on the pacing thread with a borrowed buffer; copy before returning.
pub type PcmSink = Box<dyn Fn(&[u8]) + Send + Sync>;

/// A frame-stream audio source (shell push or file decode).
/// Jitter-buffered playout in front of a raw emit closure — the "real jitter
/// buffer" a shell playback adapter needs (docs/media-adapter-seam.md): the
/// per-frame adapter that was tried and reverted handed frames to the shell as
/// they arrived, and arrival jitter crackled.
///
/// `write` queues interleaved PCM; a pacing thread emits it to `emit` in
/// `PLAYOUT_CHUNK`-sized pieces at media rate after a prebuffer that adapts
/// to recent arrival jitter between [`PLAYOUT_TARGET_MIN`] and
/// [`PLAYOUT_TARGET_MAX`] (starting at [`PLAYOUT_TARGET`]). The target follows
/// the *worst* recent arrival, not a percentile: a jitter buffer exists to
/// survive the rare 100–350 ms burst, and a p95 says nothing about it.
/// `buffered` reports the queue so the caller can trim after a stall. On
/// overflow the oldest audio drops back to the current target, so latency
/// cannot ratchet after a burst.
pub struct PacedPlayback {
    input: AudioInput,
    shared: Arc<PacedState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct PacedState {
    queue: std::sync::Mutex<VecDeque<u8>>,
    wake: std::sync::Condvar,
    done: std::sync::atomic::AtomicBool,
    /// f32 bits; applied at emit so `set_volume` is safe mid-stream.
    volume: std::sync::atomic::AtomicU32,
    /// Arrival jitter behind the adaptive prebuffer target.
    jitter: std::sync::Mutex<ArrivalJitter>,
    /// Adaptive prebuffer target in microseconds: the write side computes it,
    /// the pacing thread reads it at each (re)prebuffer.
    target_us: std::sync::atomic::AtomicU64,
    /// Codec floor under the adaptive target, in microseconds: a codec whose
    /// packets carry more than one chunk (LiquidCodec: 80 ms) must keep at
    /// least a packet plus slack queued, or playout runs dry between packets.
    floor_us: std::sync::atomic::AtomicU64,
    /// The sender's declared pause is on ([`AudioPlayback::set_paused`]).
    paused: std::sync::atomic::AtomicBool,
    /// Bumped by each declared pause, so a pause that began while playout was
    /// already dry still excuses it.
    pause_epoch: std::sync::atomic::AtomicU64,
    /// Starvations and late emits not yet taken.
    trouble: std::sync::Mutex<PlayoutTrouble>,
    /// Bumped the moment playout runs dry outside a declared pause
    /// ([`PacedPlayback::count_dry_into`]).
    dry_counter: std::sync::OnceLock<Arc<std::sync::atomic::AtomicU64>>,
    emit: PcmSink,
}

/// Prebuffer before the first emit (and after an underrun): three 20 ms
/// frames, the smallest target that survived the cellular-hiccup tests.
pub const PLAYOUT_TARGET_MS: u64 = 60;
/// Starting value; [`ArrivalJitter`] grows it when arrivals show more jitter
/// (docs/media-adaptation.md §C8). The FFI startup gate uses the same value.
const PLAYOUT_TARGET: Duration = Duration::from_millis(PLAYOUT_TARGET_MS);
/// Adaptive target floor: a 20 ms frame needs room for a burst, and 30 ms
/// (the old floor) underran on every 100 ms cellular hiccup.
const PLAYOUT_TARGET_MIN: Duration = Duration::from_millis(PLAYOUT_TARGET_MS);
/// Adaptive target ceiling: past this, latency costs more than the jitter.
const PLAYOUT_TARGET_MAX: Duration = Duration::from_millis(200);
/// How much audio one emit carries; the pacing granularity.
const PLAYOUT_CHUNK: Duration = Duration::from_millis(20);
/// Queue ceiling: after a stall plus a burst, drop the oldest audio back to
/// `PLAYOUT_TARGET` instead of playing it seconds late. Must stay above the
/// target ceiling or the trim undoes the buffer a burst just earned.
const PLAYOUT_MAX: Duration = Duration::from_millis(400);

/// Recent arrival jitter of [`PacedPlayback::write`] calls: how far each
/// write's wall-clock spacing drifted from its media spacing. The p95 is the
/// lead playout needs to stop that jitter from draining the queue dry.
struct ArrivalJitter {
    /// Deviation samples in microseconds; the percentile's memory (~2.5 s of
    /// 20 ms frames).
    samples: std::collections::VecDeque<u64>,
    /// Previous write's arrival and media stamp.
    last: Option<(std::time::Instant, u64)>,
}

impl ArrivalJitter {
    /// ~10 s of 20 ms frames: long enough that one burst is still remembered
    /// when the next one lands, short enough that the target decays.
    const WINDOW: usize = 512;

    fn new() -> Self {
        Self {
            samples: std::collections::VecDeque::new(),
            last: None,
        }
    }

    /// One write's arrival. Writes without media spacing (`pts_us` of 0 or a
    /// repeat) say nothing about jitter and are skipped.
    fn record(&mut self, now: std::time::Instant, pts_us: u64) {
        if let Some((last_now, last_pts)) = self.last {
            let media_us = pts_us.saturating_sub(last_pts);
            if media_us > 0 {
                let wall_us = now.duration_since(last_now).as_micros().min(u128::from(u64::MAX)) as u64;
                self.samples.push_back(wall_us.abs_diff(media_us).min(1_000_000));
                if self.samples.len() > Self::WINDOW {
                    self.samples.pop_front();
                }
            }
        }
        self.last = Some((now, pts_us));
    }

    /// The prebuffer the worst recent arrival needs, clamped. The default
    /// until there is a meaningful sample set. Worst-case, not p95: a
    /// percentile hides exactly the sparse long gaps that click.
    fn target(&self) -> Duration {
        if self.samples.len() < 16 {
            return PLAYOUT_TARGET;
        }
        let worst = self.samples.iter().copied().max().unwrap_or(0);
        Duration::from_micros(worst).clamp(PLAYOUT_TARGET_MIN, PLAYOUT_TARGET_MAX)
    }
}

impl PacedPlayback {
    /// `emit` is called on the pacing thread with borrowed interleaved PCM;
    /// copy before returning.
    pub fn new(input: AudioInput, emit: PcmSink) -> Self {
        let shared = Arc::new(PacedState {
            queue: std::sync::Mutex::new(VecDeque::new()),
            wake: std::sync::Condvar::new(),
            done: std::sync::atomic::AtomicBool::new(false),
            volume: std::sync::atomic::AtomicU32::new(1f32.to_bits()),
            jitter: std::sync::Mutex::new(ArrivalJitter::new()),
            target_us: std::sync::atomic::AtomicU64::new(PLAYOUT_TARGET.as_micros() as u64),
            floor_us: std::sync::atomic::AtomicU64::new(0),
            paused: std::sync::atomic::AtomicBool::new(false),
            pause_epoch: std::sync::atomic::AtomicU64::new(0),
            trouble: std::sync::Mutex::new(PlayoutTrouble::default()),
            dry_counter: std::sync::OnceLock::new(),
            emit,
        });
        let thread_shared = shared.clone();
        let bytes_per_ms = Self::bytes_per_ms(input);
        let thread = std::thread::spawn(move || Self::drain(&thread_shared, bytes_per_ms));
        Self {
            input,
            shared,
            thread: Some(thread),
        }
    }

    /// Keep at least `floor` queued before (re)starting playout, whatever the
    /// measured jitter (see [`PacedState::floor_us`]). Takes effect at once.
    pub fn set_target_floor(&self, floor: Duration) {
        let floor_us = floor.as_micros().min(u128::from(u64::MAX)) as u64;
        self.shared
            .floor_us
            .store(floor_us, std::sync::atomic::Ordering::Relaxed);
        self.shared
            .target_us
            .fetch_max(floor_us, std::sync::atomic::Ordering::Relaxed);
    }

    /// Bump `counter` the moment playout runs dry outside a declared pause, on
    /// the pacing thread. A starvation is only known once it ends, and no
    /// frame arrives while it lasts; this tells a watcher (the call's video
    /// rung choice) while the listener is still hearing nothing. Set once.
    pub fn count_dry_into(&self, counter: Arc<std::sync::atomic::AtomicU64>) {
        let _ = self.shared.dry_counter.set(counter);
    }

    /// A handle that reads the target and changes the floor (a mid-call codec
    /// switch) after the playback has been boxed.
    pub fn handle(&self) -> PlayoutHandle {
        PlayoutHandle(self.shared.clone())
    }

    /// Interleaved f32 PCM, matching [`AudioInput::format`] (the only layout
    /// the decode loop produces).
    fn bytes_per_ms(input: AudioInput) -> usize {
        input.sample_rate as usize * input.channels as usize * 4 / 1000
    }

    fn drain(shared: &PacedState, bytes_per_ms: usize) {
        let chunk = PLAYOUT_CHUNK.as_millis() as usize * bytes_per_ms;
        let mut started = false;
        let mut next = std::time::Instant::now();
        // When the queue last ran short outside a declared pause, and the pause
        // epoch then: a starvation once playout resumes, unless a pause began
        // in between.
        let mut dry: Option<(std::time::Instant, u64)> = None;
        // Reused for every chunk.
        let mut data: Vec<u8> = Vec::with_capacity(chunk);
        loop {
            let mut queue = shared.queue.lock().unwrap();
            if !started {
                loop {
                    if shared.done.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    // The target adapts on the write side; re-read it each wait so
                    // a grown prebuffer takes effect at the next (re)prebuffer.
                    let target =
                        (shared.target_us.load(std::sync::atomic::Ordering::Relaxed) as usize * bytes_per_ms) / 1000;
                    if queue.len() >= target {
                        break;
                    }
                    queue = shared.wake.wait(queue).unwrap();
                }
                // Playout (re)starts now: the old deadline would read as a late emit.
                next = std::time::Instant::now();
            }
            if shared.done.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            started = true;
            let now = std::time::Instant::now();
            if now < next {
                // Wakes early on new data or shutdown; the deadline is re-checked.
                let (guard, _) = shared.wake.wait_timeout(queue, next - now).unwrap();
                queue = guard;
                continue;
            }
            let take = queue.len().min(chunk);
            data.clear();
            data.extend(queue.drain(..take));
            drop(queue);
            if take < chunk && dry.is_none() && !shared.paused.load(std::sync::atomic::Ordering::Relaxed) {
                // What is taken still plays; the quiet starts after it.
                let plays = Duration::from_micros((take * 1_000 / bytes_per_ms.max(1)) as u64);
                let epoch = shared.pause_epoch.load(std::sync::atomic::Ordering::Relaxed);
                dry = Some((now + plays, epoch));
                if let Some(counter) = shared.dry_counter.get() {
                    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            if take == 0 {
                // Underrun: re-prebuffer instead of burst-catching-up.
                started = false;
                next = std::time::Instant::now();
                continue;
            }
            // A full chunk again: the dry spell is over.
            if let Some((since, epoch)) = dry.filter(|_| take == chunk) {
                dry = None;
                let paused = shared.paused.load(std::sync::atomic::Ordering::Relaxed)
                    || shared.pause_epoch.load(std::sync::atomic::Ordering::Relaxed) != epoch;
                let quiet = now.saturating_duration_since(since);
                if !paused && !quiet.is_zero() {
                    shared.trouble.lock().unwrap().starvations.push((since, quiet));
                }
            }
            if now.saturating_duration_since(next) > PLAYOUT_CHUNK {
                shared.trouble.lock().unwrap().late_emits += 1;
            }
            next += PLAYOUT_CHUNK;
            if next < std::time::Instant::now() {
                next = std::time::Instant::now();
            }
            let volume = f32::from_bits(shared.volume.load(std::sync::atomic::Ordering::Relaxed));
            if volume != 1.0 {
                for sample in data.as_chunks_mut::<4>().0 {
                    *sample = (f32::from_le_bytes(*sample) * volume).to_le_bytes();
                }
            }
            (shared.emit)(&data);
        }
    }
}

/// See [`PacedPlayback::handle`].
pub struct PlayoutHandle(Arc<PacedState>);

impl PlayoutHandle {
    /// The adaptive prebuffer target right now (codec floor included): how
    /// much audio playout holds before it runs dry. The decoder's wait for a
    /// lost packet must end inside it.
    pub fn target(&self) -> Duration {
        Duration::from_micros(self.0.target_us.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Same as [`PacedPlayback::set_target_floor`]; `Duration::ZERO` removes the floor.
    pub fn set_floor(&self, floor: Duration) {
        let floor_us = floor.as_micros().min(u128::from(u64::MAX)) as u64;
        self.0.floor_us.store(floor_us, std::sync::atomic::Ordering::Relaxed);
        self.0
            .target_us
            .fetch_max(floor_us, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for PacedPlayback {
    fn drop(&mut self) {
        // Set under the queue lock: the pacing thread checks `done` and then
        // waits holding it, so a flag set (and notified) between the two was
        // a lost wakeup, and this drop then blocked on `join` for good (seen
        // as a hung test, 2026-12-03).
        {
            let _queue = self.shared.queue.lock().unwrap_or_else(|poison| poison.into_inner());
            self.shared.done.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl AudioPlayback for PacedPlayback {
    fn input(&self) -> AudioInput {
        self.input
    }

    fn write(&mut self, pcm: &[u8], pts_us: u64) -> anyhow::Result<()> {
        {
            let mut jitter = self.shared.jitter.lock().unwrap();
            jitter.record(std::time::Instant::now(), pts_us);
            let target = (jitter.target().as_micros() as u64)
                .max(self.shared.floor_us.load(std::sync::atomic::Ordering::Relaxed));
            self.shared
                .target_us
                .store(target, std::sync::atomic::Ordering::Relaxed);
        }
        let mut queue = self.shared.queue.lock().unwrap();
        queue.extend(pcm.iter().copied());
        let per_ms = Self::bytes_per_ms(self.input);
        let max = PLAYOUT_MAX.as_millis() as usize * per_ms;
        if queue.len() > max {
            let keep = (self.shared.target_us.load(std::sync::atomic::Ordering::Relaxed) as usize * per_ms) / 1000;
            // Whole frames only. The target is in microseconds, so `keep` is
            // any number of bytes: a cut inside a sample (4 bytes, times the
            // channels) shifted every byte after it, and the rest of the
            // call played as static.
            let frame = 4 * (self.input.channels as usize).max(1);
            let excess = queue.len().saturating_sub(keep);
            queue.drain(..excess - excess % frame);
        }
        drop(queue);
        self.shared.wake.notify_one();
        Ok(())
    }

    fn buffered(&self) -> Duration {
        let queued = self.shared.queue.lock().unwrap().len();
        let per_ms = Self::bytes_per_ms(self.input).max(1);
        Duration::from_millis((queued / per_ms) as u64)
    }

    fn set_volume(&mut self, volume: f32) {
        self.shared
            .volume
            .store(volume.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    fn set_paused(&self, paused: bool) {
        let was = self.shared.paused.swap(paused, std::sync::atomic::Ordering::Relaxed);
        if paused && !was {
            self.shared
                .pause_epoch
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn take_trouble(&self) -> PlayoutTrouble {
        std::mem::take(&mut *self.shared.trouble.lock().unwrap())
    }
}

/// A frame-stream audio source (shell push or a decoded file).
///
/// Upstream push sources take interleaved f32; S16 input is converted here.
/// Other formats are refused at runtime by dropping the stream (the source
/// then ends at once). Must be called inside a Tokio runtime: a task pumps
/// `frames` into the source.
pub fn audio_frames(input: AudioInput, frames: BoxStream<AudioFrame>) -> AudioSource {
    // shortcut: channels outside 1..=8 label as Mono instead of erroring at
    // encode open; upgrade audio_frames to Result if a caller needs the error.
    let layout = moq_audio::Layout::from_channels(input.channels).unwrap_or(moq_audio::Layout::Mono);
    let (sender, source) = AudioSource::push(AudioFormat {
        sample_rate: input.sample_rate,
        layout,
    });
    let format = input.format;
    tokio::spawn(async move {
        let mut frames = frames;
        while let Some(mut frame) = frames.next().await {
            match format {
                Format::F32 => {}
                Format::S16 => frame.data = s16_to_f32(&frame.data),
                other => {
                    tracing_warn(&format!("audio_frames: unsupported input format {other:?}"));
                    break;
                }
            }
            if sender.push(frame).is_err() {
                break;
            }
        }
    });
    source
}

fn tracing_warn(message: &str) {
    eprintln!("[idfon-media] {message}");
}

/// Interleaved s16le to interleaved f32le.
pub fn s16_to_f32(data: &[u8]) -> bytes::Bytes {
    let mut out = Vec::with_capacity(data.len() * 2);
    for pair in data.as_chunks::<2>().0 {
        let value = f32::from(i16::from_le_bytes(*pair)) / 32768.0;
        out.extend_from_slice(&value.to_le_bytes());
    }
    bytes::Bytes::from(out)
}

/// A frame-stream video source (shell push). `format` is the size and cadence
/// the shell will push; frames of another size are scaled.
pub fn video_frames(format: VideoFormat, frames: BoxStream<VideoFrame>) -> VideoSource {
    let (sender, source) = VideoSource::push(format);
    tokio::spawn(async move {
        let mut frames = frames;
        while let Some(frame) = frames.next().await {
            if sender.push(frame).is_err() {
                break;
            }
        }
    });
    source
}

/// Bundled fallback: a decoded audio file (WAV/MP3) as a capture source.
///
/// Upstream's file source decodes WAV and MP3; FLAC (supported by the old
/// symphonia-based reader) is not.
pub struct FileAudioCapture {
    source: AudioSource,
}

impl FileAudioCapture {
    pub async fn open(path: &Path, loop_playback: bool) -> anyhow::Result<Self> {
        let at_end = if loop_playback { FileEnd::Restart } else { FileEnd::Stop };
        let source = AudioSource::file(path, at_end)
            .await
            .map_err(|err| anyhow::anyhow!("cannot open {}: {err}", path.display()))?;
        Ok(Self { source })
    }
}

impl AudioCapture for FileAudioCapture {
    fn into_source(self: Box<Self>) -> AudioSource {
        self.source
    }
}

/// Bundled fallback: pre-encoded Annex-B H.264, published as-is (one rendition,
/// no transcode) through `LocalBroadcast::set_encoded_video`.
pub struct FileVideoCapture {
    data: bytes::Bytes,
}

impl FileVideoCapture {
    pub fn annexb(path: &Path) -> anyhow::Result<Self> {
        let data = std::fs::read(path).map_err(|err| anyhow::anyhow!("cannot read {}: {err}", path.display()))?;
        if !data.windows(4).any(|w| w == [0, 0, 0, 1]) {
            anyhow::bail!("video source must be Annex-B H.264 or a supported container");
        }
        Ok(Self {
            data: bytes::Bytes::from(data),
        })
    }

    /// The Annex-B byte stream, for `LocalBroadcast::set_encoded_video`.
    pub fn into_annexb_stream(self) -> BoxStream<bytes::Bytes> {
        Box::pin(n0_future::stream::iter([self.data]))
    }
}

/// Bundled fallback: the platform default microphone via device capture.
pub struct DeviceAudioCapture {
    device: Option<String>,
}

impl DeviceAudioCapture {
    pub fn new(device: Option<String>) -> Self {
        Self { device }
    }
}

impl AudioCapture for DeviceAudioCapture {
    fn into_source(self: Box<Self>) -> AudioSource {
        let mut config = moq_audio::capture::Config::default();
        config.source = moq_audio::capture::Source::Microphone(self.device);
        AudioSource::microphone_unchecked(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_capture_keeps_the_stream() {
        let dir = std::env::temp_dir().join("idfon-seam-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.h264");
        std::fs::write(&path, [0u8, 0, 0, 1, 0x67, 0x42]).unwrap();
        let capture = FileVideoCapture::annexb(&path).unwrap();
        let chunks: Vec<bytes::Bytes> = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(capture.into_annexb_stream().collect());
        assert_eq!(chunks.concat(), vec![0u8, 0, 0, 1, 0x67, 0x42]);
    }

    #[test]
    fn s16_converts_to_f32() {
        let out = s16_to_f32(&[0x00, 0x40, 0x00, 0xC0]);
        let a = f32::from_le_bytes(out[0..4].try_into().unwrap());
        let b = f32::from_le_bytes(out[4..8].try_into().unwrap());
        assert_eq!((a, b), (0.5, -0.5));
    }

    #[test]
    fn rejects_non_annexb() {
        let dir = std::env::temp_dir().join("idfon-seam-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nope.bin");
        std::fs::write(&path, b"not video").unwrap();
        assert!(FileVideoCapture::annexb(&path).is_err());
    }

    fn f32_mono() -> AudioInput {
        AudioInput {
            format: Format::F32,
            sample_rate: 48_000,
            channels: 1,
        }
    }

    #[test]
    fn paced_playback_drains_in_order_with_lead() {
        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_out = emitted.clone();
        let mut sink = PacedPlayback::new(
            f32_mono(),
            Box::new(move |data| sink_out.lock().unwrap().extend_from_slice(data)),
        );
        // 200 ms of f32 mono @ 48 kHz, in one burst.
        let pcm = vec![7u8; 38_400];
        sink.write(&pcm, 0).unwrap();
        // The burst must park as lead, not play at once.
        assert!(
            sink.buffered() >= Duration::from_millis(150),
            "buffered = {:?}",
            sink.buffered()
        );
        // The adaptive prebuffer must not truncate the 200 ms burst.
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(*emitted.lock().unwrap(), pcm);
        assert!(
            sink.buffered() <= Duration::from_millis(20),
            "buffered = {:?}",
            sink.buffered()
        );
    }

    /// The overflow trim drops whole frames, whatever the target: a cut
    /// inside a sample turned everything after it into static.
    #[test]
    fn paced_playback_trims_overflow_on_frame_boundaries() {
        for channels in [1u32, 2] {
            let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink_out = emitted.clone();
            let mut sink = PacedPlayback::new(
                AudioInput {
                    format: Format::F32,
                    sample_rate: 48_000,
                    channels,
                },
                Box::new(move |data| sink_out.lock().unwrap().extend_from_slice(data)),
            );
            // A target no frame size divides (the adaptive one is any
            // number of microseconds).
            sink.set_target_floor(Duration::from_micros(87_431));
            // 500 ms at once, past the ceiling: frame `i` holds `i` on every
            // channel, plus half the channel number.
            let pcm: Vec<u8> = (0..24_000u32)
                .flat_map(|frame| (0..channels).map(move |channel| frame as f32 + channel as f32 * 0.5))
                .flat_map(f32::to_le_bytes)
                .collect();
            sink.write(&pcm, 0).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            let out = emitted.lock().unwrap();
            let samples: Vec<f32> = out
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect();
            assert!(!samples.is_empty() && out.len() < pcm.len(), "trimmed, then played");
            assert_eq!(out.len() % (4 * channels as usize), 0, "{channels} ch: whole frames");
            let first = samples[0];
            assert_eq!(first.fract(), 0.0, "{channels} ch: starts on a frame, not inside one");
            for (index, sample) in samples.iter().enumerate() {
                let (frame, channel) = (index / channels as usize, index % channels as usize);
                assert_eq!(
                    *sample,
                    first + frame as f32 + channel as f32 * 0.5,
                    "{channels} ch: sample {index}"
                );
            }
            assert_eq!(
                *samples.last().unwrap() as u32,
                23_999,
                "the newest audio is what was kept"
            );
        }
    }

    #[test]
    fn paced_playback_applies_volume() {
        let emitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_out = emitted.clone();
        let mut sink = PacedPlayback::new(
            f32_mono(),
            Box::new(move |data| sink_out.lock().unwrap().extend_from_slice(data)),
        );
        sink.set_volume(0.5);
        // 100 ms of 1.0 samples.
        let pcm: Vec<u8> = 1.0f32.to_le_bytes().iter().copied().cycle().take(38_400 / 2).collect();
        sink.write(&pcm, 0).unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let out = emitted.lock().unwrap();
        assert_eq!(out.len(), pcm.len());
        let first = f32::from_le_bytes(out[0..4].try_into().unwrap());
        assert_eq!(first, 0.5);
    }

    /// 100 ms of f32 mono @ 48 kHz.
    const PCM_100MS: usize = 19_200;

    #[test]
    fn paced_playback_reports_a_stall_as_a_starvation() {
        let sink = PacedPlayback::new(f32_mono(), Box::new(|_| {}));
        let dry = Arc::new(std::sync::atomic::AtomicU64::new(0));
        sink.count_dry_into(dry.clone());
        let mut sink: Box<dyn AudioPlayback> = Box::new(sink);
        sink.write(&vec![0u8; PCM_100MS], 0).unwrap();
        // Plays out by ~100 ms; nothing arrives for another ~300 ms.
        std::thread::sleep(Duration::from_millis(400));
        // 200 ms, so it still plays when the counts are read.
        sink.write(&vec![0u8; 2 * PCM_100MS], 100_000).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let trouble = sink.take_trouble();
        assert_eq!(trouble.starvations.len(), 1, "{trouble:?}");
        let quiet = trouble.starvations[0].1;
        assert!(
            quiet >= Duration::from_millis(250) && quiet <= Duration::from_millis(400),
            "{quiet:?}"
        );
        assert_eq!(dry.load(std::sync::atomic::Ordering::Relaxed), 1, "told as it ran dry");
        // Taken: the next call starts empty.
        assert_eq!(sink.take_trouble(), PlayoutTrouble::default());
    }

    #[test]
    fn paced_playback_does_not_count_a_declared_pause() {
        let sink = PacedPlayback::new(f32_mono(), Box::new(|_| {}));
        let dry = Arc::new(std::sync::atomic::AtomicU64::new(0));
        sink.count_dry_into(dry.clone());
        let mut sink: Box<dyn AudioPlayback> = Box::new(sink);
        sink.write(&vec![0u8; PCM_100MS], 0).unwrap();
        sink.set_paused(true);
        std::thread::sleep(Duration::from_millis(400));
        sink.set_paused(false);
        sink.write(&vec![0u8; 2 * PCM_100MS], 500_000).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // Read while the second burst still plays: once it runs out with no
        // pause declared, that is a dropout starting.
        assert_eq!(dry.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(sink.take_trouble().starvations.is_empty());
    }

    #[test]
    fn paced_playback_excuses_a_pause_declared_after_it_ran_dry() {
        let sink = PacedPlayback::new(f32_mono(), Box::new(|_| {}));
        let mut sink: Box<dyn AudioPlayback> = Box::new(sink);
        sink.write(&vec![0u8; PCM_100MS], 0).unwrap();
        // Dry at ~100 ms; the pause marker lands late.
        std::thread::sleep(Duration::from_millis(200));
        sink.set_paused(true);
        std::thread::sleep(Duration::from_millis(200));
        sink.set_paused(false);
        sink.write(&vec![0u8; PCM_100MS], 500_000).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(sink.take_trouble().starvations.is_empty());
    }

    /// The prebuffer target tracks recent arrival jitter (docs/media-
    /// adaptation.md §C8): the default while warming up, the floor for
    /// perfect arrivals, following a jittery tail toward the ceiling.
    #[test]
    fn initial_target_is_the_tested_latency_floor() {
        assert_eq!(PLAYOUT_TARGET_MS, 60);
        assert_eq!(PLAYOUT_TARGET, PLAYOUT_TARGET_MIN);
    }

    #[test]
    fn arrival_jitter_drives_the_paced_target() {
        let mut jitter = ArrivalJitter::new();
        let start = std::time::Instant::now();

        // Too few samples to judge: the default.
        for i in 0..4 {
            jitter.record(start + Duration::from_millis(i * 20), i * 20_000);
        }
        assert_eq!(jitter.target(), PLAYOUT_TARGET);

        // Writes without media spacing (pts 0 or a repeat) say nothing.
        jitter.record(start + Duration::from_millis(100), 0);
        assert_eq!(jitter.target(), PLAYOUT_TARGET);

        // Steady arrivals at exactly media rate: the floor. A fresh window,
        // because the worst-case target deliberately remembers the 100 ms
        // pts jump above for the whole window.
        let mut jitter = ArrivalJitter::new();
        for i in 0..64u64 {
            jitter.record(start + Duration::from_millis(1_000 + i * 20), 1_000_000 + i * 20_000);
        }
        assert_eq!(jitter.target(), PLAYOUT_TARGET_MIN);

        // One 300 ms burst among steady frames: the target must cover it (a
        // p95 would have stayed near the floor and clicked).
        let mut jitter = ArrivalJitter::new();
        for i in 0..64u64 {
            let gap = if i == 32 { 300 } else { 0 };
            jitter.record(
                start + Duration::from_millis(2_000 + i * 20 + gap),
                2_000_000 + i * 20_000,
            );
        }
        assert_eq!(jitter.target(), PLAYOUT_TARGET_MAX);

        // Slips past the ceiling clamp at the ceiling.
        let mut jitter = ArrivalJitter::new();
        for i in 0..64u64 {
            jitter.record(
                start + Duration::from_millis(3_000 + i * 20 + (i % 2) * 400),
                3_000_000 + i * 20_000,
            );
        }
        assert_eq!(jitter.target(), PLAYOUT_TARGET_MAX);
    }
}
