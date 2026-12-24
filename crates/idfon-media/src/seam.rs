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

/// Whether this side opens an audio track offered at this rate and channel
/// count. The offer is the sender's word and the decoder resamples whatever
/// rate it names, so a rate no audio has would size its buffers. Calls send
/// 24 or 48 kHz, one or two channels.
pub fn opens_audio(sample_rate: u32, channels: u32) -> bool {
    (8_000..=192_000).contains(&sample_rate) && (1..=8).contains(&channels)
}

/// Capture side: produces the [`AudioSource`] a publisher ingests.
pub trait AudioCapture: Send {
    fn into_source(self: Box<Self>) -> AudioSource;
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
    /// woke late, and the chunk the sink had in reserve ([`HAND_AHEAD`]) ran out.
    pub late_emits: u64,
    /// Quiet audio skipped to bring a standing queue back to the target
    /// ([`CatchUp`]).
    pub caught_up: Duration,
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
/// overflow the oldest audio drops back to the current target, and a queue
/// that stands over the target skips quiet chunks until it is back
/// ([`CatchUp`]), so latency cannot ratchet after a burst. The sink is kept
/// one chunk ahead ([`HAND_AHEAD`]).
pub struct PacedPlayback {
    input: AudioInput,
    shared: Arc<PacedState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct PacedState {
    // carried-state: scope=leg, ends=the pacing thread drains it as it plays; write() trims it past PLAYOUT_MAX;
    // drops with the PacedPlayback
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
    /// When the chunk last handed over was due, if it went early
    /// ([`HAND_AHEAD`]): until then it counts as buffered. Written under
    /// `queue`.
    early_until: std::sync::Mutex<Option<std::time::Instant>>,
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
/// How long before it is due a full chunk goes to the sink: the first two
/// chunks after a pause go together, and one stays in reserve from then on.
///
/// WARNING: Regression Zone. Until 2026-12-23 each chunk went when it was due,
/// the moment the one before it ended. A sink that plays what it is given at
/// once (an `AVAudioPlayerNode`) then had only its device's phase to spare,
/// and lost it at every pause: it left holes of 1-20 ms in 13-96% of words, by
/// the device's buffer size, with nothing late and nothing counted. Only a
/// full chunk goes early. A short queue keeps to the due time, so playout runs
/// dry, and prebuffers again, no sooner than it did; the reserve comes out of
/// the prebuffer, so only [`SINK_LEAD`] adds delay. Check:
/// `a_sink_has_a_chunk_in_reserve_from_the_first_one`.
const HAND_AHEAD: Duration = PLAYOUT_CHUNK;
/// Silence handed over before the first chunk after a pause, so the sink runs
/// this far behind the due times. Whether playout has run dry is known only
/// when the next chunk is due, and by then a sink without this has played its
/// last sample: the fade that ends a dropout ([`EDGE_FADE`]) came after it in
/// 30-90% of words, a click and then a 5 ms blip. (Before [`HAND_AHEAD`] the
/// holes themselves put the sink behind.) After a dropout that refills at
/// once the sink is still behind, so only what is missing goes: a full lead
/// each time would pile up in audio that never pauses. Check:
/// `a_quick_refill_adds_no_second_lead`.
const SINK_LEAD: Duration = Duration::from_millis(10);
/// Queue ceiling: after a stall plus a burst, drop the oldest audio back to
/// `PLAYOUT_TARGET` instead of playing it seconds late. Must stay above the
/// target ceiling or the trim undoes the buffer a burst just earned.
const PLAYOUT_MAX: Duration = Duration::from_millis(400);
/// How long the queue's low point is watched before what it stood over the
/// target is skipped ([`CatchUp`]).
const CATCH_UP_WINDOW: Duration = Duration::from_secs(1);
/// A chunk whose every sample is under this (about -40 dBFS) is quiet: a
/// pause between words, or a room's hiss. Only quiet chunks are skipped.
const QUIET_PEAK: f32 = 0.01;
/// A skipped chunk's start crossfades into the next chunk's over this long,
/// so the splice does not click.
const SPLICE: Duration = Duration::from_millis(5);
/// When playout runs dry, what played last runs on this long, mirrored and
/// fading to silence, and the first audio after it fades in over as long. A
/// dropout used to start and end with a step in the waveform, which clicks:
/// the app's player goes from the last sample straight to silence and back.
const EDGE_FADE: Duration = Duration::from_millis(5);

/// Brings a queue that stands over the playout target back down to it.
///
/// WARNING: Regression Zone. Until 2026-12-17 only the overflow trim
/// shrank the queue, and only above [`PLAYOUT_MAX`]: after a stall's burst
/// it stood anywhere up to 400 ms until the talker's next pause emptied it,
/// a third of a second of extra delay mid-conversation (a real call's p90
/// went from 230 to 400 ms). Here the queue's low point over each
/// [`CATCH_UP_WINDOW`] is what stood: that much over the target is skipped,
/// a [`QUIET_PEAK`] chunk at a time, spliced over [`SPLICE`]. A burst that
/// drains within the window skips nothing; speech is never cut; a codec's
/// packet-sized swing (LiquidCodec: 80 ms) keeps its low point under the
/// target, which its floor holds. Check: `a_standing_queue_skips_quiet_audio_back_to_the_target`,
/// `loud_audio_is_never_skipped`, and on a device call's record, a
/// `caught_up_ms` that stays small on a clean call.
struct CatchUp {
    since: std::time::Instant,
    /// The fewest bytes queued after an emit since `since`.
    low: usize,
    /// Bytes still to skip, from the last window.
    budget: usize,
}

impl CatchUp {
    fn new(now: std::time::Instant) -> Self {
        Self {
            since: now,
            low: usize::MAX,
            budget: 0,
        }
    }

    /// After an emit at `now`, `queued` bytes remain against a target of
    /// `target` bytes.
    fn observe(&mut self, now: std::time::Instant, queued: usize, target: usize) {
        self.low = self.low.min(queued);
        if now.saturating_duration_since(self.since) >= CATCH_UP_WINDOW {
            self.budget = self.low.saturating_sub(target);
            self.low = usize::MAX;
            self.since = now;
        }
    }

    /// Whether to skip the `chunk` bytes just taken: they are `quiet`, the
    /// budget covers them, and the queue holds the next chunk to play.
    fn skip(&mut self, quiet: bool, queued: usize, chunk: usize) -> bool {
        if !quiet || self.budget < chunk || queued < chunk {
            return false;
        }
        self.budget -= chunk;
        true
    }
}

/// What plays after `last` when playout runs dry: `last`'s frames in
/// reverse, fading to silence, so the waveform turns back from where it
/// stopped instead of stepping to zero. `frame` bytes per sample frame.
fn fade_tail(last: &[u8], frame: usize) -> Vec<u8> {
    let frames = last.len() / frame;
    let mut tail = Vec::with_capacity(frames * frame);
    for index in 0..frames {
        let gain = 1.0 - (index + 1) as f32 / (frames + 1) as f32;
        let from = (frames - 1 - index) * frame;
        for sample in last[from..from + frame].as_chunks::<4>().0 {
            tail.extend_from_slice(&(f32::from_le_bytes(*sample) * gain).to_le_bytes());
        }
    }
    tail
}

/// Fades the first `len` bytes of `pcm` in from silence, one gain per
/// `frame` bytes so interleaved channels move together.
fn fade_in(pcm: &mut [u8], len: usize, frame: usize) {
    let frames = len.min(pcm.len()) / frame;
    for index in 0..frames {
        let gain = (index + 1) as f32 / (frames + 1) as f32;
        for sample in pcm[index * frame..(index + 1) * frame].as_chunks_mut::<4>().0 {
            *sample = (f32::from_le_bytes(*sample) * gain).to_le_bytes();
        }
    }
}

/// Whether every f32 sample of `pcm` is under [`QUIET_PEAK`].
fn quiet(pcm: &[u8]) -> bool {
    pcm.as_chunks::<4>()
        .0
        .iter()
        .all(|sample| f32::from_le_bytes(*sample).abs() < QUIET_PEAK)
}

/// Crossfades the start of `skipped` into the start of `next` over `len`
/// bytes (whole f32 samples; interleaved channels line up), so playout runs
/// on from where `skipped` began without a step.
fn splice(skipped: &[u8], next: &mut [u8], len: usize) {
    let samples = len.min(skipped.len()).min(next.len()) / 4;
    for index in 0..samples {
        let at = index * 4..index * 4 + 4;
        let weight = (index + 1) as f32 / (samples + 1) as f32;
        let from = f32::from_le_bytes(skipped[at.clone()].try_into().unwrap_or_default());
        let into = f32::from_le_bytes(next[at.clone()].try_into().unwrap_or_default());
        next[at].copy_from_slice(&(from * (1.0 - weight) + into * weight).to_le_bytes());
    }
}

/// Recent arrival jitter of [`PacedPlayback::write`] calls: how far each
/// write's wall-clock spacing drifted from its media spacing. The p95 is the
/// lead playout needs to stop that jitter from draining the queue dry.
struct ArrivalJitter {
    /// Deviation samples in microseconds; the target's memory (~10 s of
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
            early_until: std::sync::Mutex::new(None),
            trouble: std::sync::Mutex::new(PlayoutTrouble::default()),
            dry_counter: std::sync::OnceLock::new(),
            emit,
        });
        let thread_shared = shared.clone();
        let bytes_per_ms = Self::bytes_per_ms(input);
        let frame = 4 * (input.channels as usize).max(1);
        let thread = std::thread::spawn(move || Self::drain(&thread_shared, bytes_per_ms, frame));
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

    /// `frame` is one sample frame's bytes, every channel's sample.
    fn drain(shared: &PacedState, bytes_per_ms: usize, frame: usize) {
        let chunk = PLAYOUT_CHUNK.as_millis() as usize * bytes_per_ms;
        let mut started = false;
        let mut next = std::time::Instant::now();
        // When the queue last ran short outside a declared pause, and the pause
        // epoch then: a starvation once playout resumes, unless a pause began
        // in between.
        let mut dry: Option<(std::time::Instant, u64)> = None;
        let mut catch_up = CatchUp::new(next);
        let splice_len = SPLICE.as_millis() as usize * bytes_per_ms;
        let fade_len = EDGE_FADE.as_millis() as usize * bytes_per_ms;
        // The last `fade_len` bytes emitted since playout last faded out, and
        // whether it has faded out since: the next audio fades in.
        let mut last: Vec<u8> = Vec::with_capacity(2 * fade_len);
        let mut faded = false;
        // Runs `last` out to silence, once per dry spell; the next tail mirrors
        // only audio played after this one.
        // Returns whether it did.
        let fade_out = |last: &mut Vec<u8>, faded: &mut bool| {
            let fades = !std::mem::replace(faded, true) && !last.is_empty();
            if fades {
                (shared.emit)(&fade_tail(last, frame));
            }
            last.clear();
            fades
        };
        // Reused for every chunk.
        let mut data: Vec<u8> = Vec::with_capacity(chunk);
        let mut skipped: Vec<u8> = Vec::with_capacity(chunk);
        // Goes before the first chunk since playout (re)started.
        let lead = vec![0u8; SINK_LEAD.as_millis() as usize * bytes_per_ms];
        let mut fresh = false;
        // When the sink has played all it got before playout last ran dry.
        let mut runs_out = next;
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
                catch_up = CatchUp::new(next);
                fresh = true;
            }
            if shared.done.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            started = true;
            let now = std::time::Instant::now();
            let ahead = if queue.len() >= chunk {
                HAND_AHEAD
            } else {
                Duration::ZERO
            };
            if now + ahead < next {
                // Wakes early on new data or shutdown; the deadline is re-checked.
                let (guard, _) = shared.wake.wait_timeout(queue, next - now - ahead).unwrap();
                queue = guard;
                continue;
            }
            let take = queue.len().min(chunk);
            data.clear();
            data.extend(queue.drain(..take));
            let early = now < next;
            *shared.early_until.lock().unwrap() = early.then_some(next);
            let mut caught_up = false;
            if take == chunk {
                let target =
                    (shared.target_us.load(std::sync::atomic::Ordering::Relaxed) as usize * bytes_per_ms) / 1000;
                // A chunk that went early still stands in the listener's delay.
                catch_up.observe(now, queue.len() + if early { chunk } else { 0 }, target);
                if catch_up.skip(quiet(&data), queue.len(), chunk) {
                    std::mem::swap(&mut data, &mut skipped);
                    data.clear();
                    data.extend(queue.drain(..chunk));
                    splice(&skipped, &mut data, splice_len);
                    caught_up = true;
                }
            }
            drop(queue);
            if caught_up {
                shared.trouble.lock().unwrap().caught_up += PLAYOUT_CHUNK;
            }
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
                if fade_out(&mut last, &mut faded) {
                    runs_out = now + SINK_LEAD + EDGE_FADE;
                }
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
            if std::mem::take(&mut faded) {
                fade_in(&mut data, fade_len, frame);
            }
            let volume = f32::from_bits(shared.volume.load(std::sync::atomic::Ordering::Relaxed));
            if volume != 1.0 {
                for sample in data.as_chunks_mut::<4>().0 {
                    *sample = (f32::from_le_bytes(*sample) * volume).to_le_bytes();
                }
            }
            if std::mem::take(&mut fresh) {
                let short = SINK_LEAD.saturating_sub(runs_out.saturating_duration_since(now));
                let len = short.as_micros() as usize * bytes_per_ms / 1_000;
                if len >= frame {
                    (shared.emit)(&lead[..len - len % frame]);
                }
            }
            (shared.emit)(&data);
            last.extend_from_slice(&data[data.len().saturating_sub(fade_len)..]);
            last.drain(..last.len().saturating_sub(fade_len));
            // Short: the queue ran dry inside this chunk, so quiet follows it.
            if take < chunk && fade_out(&mut last, &mut faded) {
                let plays = Duration::from_micros((take * 1_000 / bytes_per_ms.max(1)) as u64);
                runs_out = now + plays + SINK_LEAD + EDGE_FADE;
            }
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
        let queue = self.shared.queue.lock().unwrap();
        let per_ms = Self::bytes_per_ms(self.input).max(1);
        let queued = Duration::from_millis((queue.len() / per_ms) as u64);
        // A chunk that went early is still to play: the video waits for it too.
        let early = self.shared.early_until.lock().unwrap();
        match *early {
            Some(due) if std::time::Instant::now() < due => queued + PLAYOUT_CHUNK,
            _ => queued,
        }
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
    video_frames_with_demand(format, frames).0
}

/// [`video_frames`], and whether an encoder wants the frames now: true while
/// someone watches one of the rungs the source feeds (a rung nobody watches
/// is not encoded), so a camera can idle while nobody watches.
pub fn video_frames_with_demand(
    format: VideoFormat,
    frames: BoxStream<VideoFrame>,
) -> (VideoSource, tokio::sync::watch::Receiver<bool>) {
    let (sender, source) = VideoSource::push(format);
    let demand = sender.demand();
    tokio::spawn(async move {
        let mut frames = frames;
        while let Some(frame) = frames.next().await {
            if sender.push(frame).is_err() {
                break;
            }
        }
    });
    (source, demand)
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
        let written = std::time::Instant::now();
        sink.write(&pcm, 0).unwrap();
        // The burst must park as lead, not play at once. The second chunk goes
        // to the sink with the first, but is still to play until it is due.
        while emitted.lock().unwrap().len() < LEAD_MONO + 2 * 20 * 192 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let buffered = sink.buffered();
        let due = PLAYOUT_CHUNK * (written.elapsed().as_millis() as u32 / 20 + 1);
        assert!(
            buffered + due >= Duration::from_millis(200),
            "buffered = {buffered:?}, {due:?} due"
        );
        // The adaptive prebuffer must not truncate the 200 ms burst; once it
        // runs dry, the 5 ms fade follows it.
        std::thread::sleep(Duration::from_millis(600));
        let out = emitted.lock().unwrap();
        assert_eq!(out[LEAD_MONO..][..pcm.len()], pcm[..]);
        assert_eq!(out.len(), LEAD_MONO + pcm.len() + FADE_MONO);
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
            // What played, less the silence before it and the fade that follows
            // it once the queue ran dry.
            let played = &out[LEAD_MONO * channels as usize..out.len() - FADE_MONO * channels as usize];
            let samples: Vec<f32> = played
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

    /// Writes `ms` of `value` (f32 mono, 48 kHz).
    fn pcm(ms: usize, value: f32) -> Vec<u8> {
        value.to_le_bytes().iter().copied().cycle().take(ms * 48 * 4).collect()
    }

    /// Feeds 20 ms of `value` every 20 ms for `seconds` after a 380 ms
    /// burst, as a stall's backlog lands and the stream runs on at its media
    /// rate, and returns what the queue held at the end and what was skipped.
    fn run_after_burst(value: f32, seconds: u64) -> (Duration, Duration) {
        let burst = Duration::from_millis(380);
        let mut sink = PacedPlayback::new(f32_mono(), Box::new(|_| {}));
        sink.write(&pcm(burst.as_millis() as usize, value), 0).unwrap();
        let start = std::time::Instant::now();
        let mut written = burst;
        while start.elapsed() < Duration::from_secs(seconds) {
            while written < start.elapsed() + burst {
                sink.write(&pcm(20, value), written.as_micros() as u64).unwrap();
                written += Duration::from_millis(20);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let buffered = sink.buffered();
        (buffered, sink.take_trouble().caught_up)
    }

    /// After a stall's burst the queue stood over the target until the
    /// talker paused: quiet chunks now bring it back. The burst itself keeps
    /// the jitter target at its 200 ms ceiling for a while, so that is where
    /// it lands first.
    #[test]
    fn a_standing_queue_skips_quiet_audio_back_to_the_target() {
        let (buffered, caught_up) = run_after_burst(0.001, 4);
        assert!(
            buffered <= Duration::from_millis(260),
            "buffered = {buffered:?}, caught up {caught_up:?}"
        );
        assert!(caught_up >= Duration::from_millis(120), "caught up {caught_up:?}");
    }

    #[test]
    fn loud_audio_is_never_skipped() {
        let (buffered, caught_up) = run_after_burst(0.5, 3);
        assert_eq!(caught_up, Duration::ZERO);
        assert!(buffered >= Duration::from_millis(300), "buffered = {buffered:?}");
    }

    #[test]
    fn catch_up_skips_what_stood_over_the_target_for_a_window() {
        let t0 = std::time::Instant::now();
        let ms = |ms: u64| Duration::from_millis(ms);
        let (chunk, target) = (20, 60);
        let mut catch_up = CatchUp::new(t0);
        // A burst that drains within the window stood nothing.
        catch_up.observe(t0 + ms(100), 300, target);
        catch_up.observe(t0 + ms(1_000), 40, target);
        assert!(!catch_up.skip(true, 100, chunk), "nothing stood");
        // A queue that stays at 200 over a window stood 140 over the target.
        catch_up.observe(t0 + ms(1_500), 200, target);
        catch_up.observe(t0 + ms(2_000), 200, target);
        assert!(!catch_up.skip(false, 200, chunk), "loud audio stays");
        let skips = (0..10).filter(|_| catch_up.skip(true, 200, chunk)).count();
        assert_eq!(skips, 7, "140 over the target, 20 at a time");
        // The next chunk must be queued.
        let mut catch_up = CatchUp::new(t0);
        catch_up.observe(t0 + ms(1_000), 200, target);
        assert!(!catch_up.skip(true, 10, chunk));
    }

    #[test]
    fn a_splice_runs_on_from_the_skipped_chunk() {
        let skipped: Vec<u8> = [0.4f32; 8].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut next: Vec<u8> = [-0.4f32; 8].iter().flat_map(|v| v.to_le_bytes()).collect();
        splice(&skipped, &mut next, 4 * 4);
        let out: Vec<f32> = next.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        assert!(out[0] > 0.2, "starts near the skipped audio: {out:?}");
        assert!(out.windows(2).take(4).all(|w| w[1] < w[0]), "then fades: {out:?}");
        assert_eq!(&out[4..], &[-0.4; 4], "and is the next chunk after it");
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
        assert_eq!(out.len(), LEAD_MONO + pcm.len() + FADE_MONO);
        let first = f32::from_le_bytes(out[LEAD_MONO..][..4].try_into().unwrap());
        assert_eq!(first, 0.5);
    }

    /// The 5 ms fade after the queue runs dry, in bytes of f32 mono @ 48 kHz.
    const FADE_MONO: usize = 5 * 48 * 4;
    /// The silence before the first chunk ([`SINK_LEAD`]), in the same bytes.
    const LEAD_MONO: usize = 10 * 48 * 4;

    /// A dropout fades out from the last audio, and the audio after it fades
    /// back in: neither edge steps, which clicks. Whether the queue runs dry
    /// on a chunk boundary (100 ms) or inside a chunk (90 ms).
    #[test]
    fn a_dropout_fades_out_and_back_in() {
        for ms in [100, 90] {
            let emits = Arc::new(std::sync::Mutex::new(Vec::<Vec<f32>>::new()));
            let sink_out = emits.clone();
            let mut sink = PacedPlayback::new(
                f32_mono(),
                Box::new(move |data: &[u8]| {
                    let samples = data.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                    sink_out.lock().unwrap().push(samples);
                }),
            );
            sink.write(&pcm(ms, 0.5), 0).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            sink.write(&pcm(200, 0.5), 100_000).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            let emits = emits.lock().unwrap();
            let tails: Vec<usize> = (0..emits.len()).filter(|&i| emits[i].len() == FADE_MONO / 4).collect();
            assert_eq!(tails.len(), 1, "{ms} ms: one fade per dropout");
            let tail = &emits[tails[0]];
            assert!(
                (tail[0] - 0.5).abs() < 0.01,
                "{ms} ms: runs on from the last sample: {}",
                tail[0]
            );
            assert!(tail.windows(2).all(|w| w[1] <= w[0]), "{ms} ms: falls");
            assert!(*tail.last().unwrap() < 0.01, "{ms} ms: to silence");
            assert!(
                emits[tails[0] + 1].iter().all(|v| *v == 0.0),
                "{ms} ms: the sink's lead"
            );
            let resumed = &emits[tails[0] + 2];
            assert!(resumed[0] < 0.01, "{ms} ms: comes back from silence: {}", resumed[0]);
            assert!(resumed.windows(2).take(239).all(|w| w[1] >= w[0]), "{ms} ms: rises");
            assert!(
                resumed[240..].iter().all(|v| *v == 0.5),
                "{ms} ms: then plays as written"
            );
        }
    }

    /// A sink that plays what it is given at once never runs out inside a word,
    /// also after a pause: every chunk is there well before the audio ahead of
    /// it has played, and so is the fade at the word's end. No audio is lost.
    #[test]
    fn a_sink_has_a_chunk_in_reserve_from_the_first_one() {
        let emits = Arc::new(std::sync::Mutex::new(Vec::<(std::time::Instant, usize)>::new()));
        let sink_out = emits.clone();
        let mut sink = PacedPlayback::new(
            f32_mono(),
            Box::new(move |data: &[u8]| {
                let len = Duration::from_micros(data.len() as u64 / 4 * 1_000 / 48);
                sink_out
                    .lock()
                    .unwrap()
                    .push((std::time::Instant::now(), len.as_millis() as usize));
            }),
        );
        let (mut chunks, mut fades) = (Vec::new(), Vec::new());
        for word in 0..3u64 {
            emits.lock().unwrap().clear();
            sink.write(&pcm(300, 0.5), word * 800_000).unwrap();
            sink.set_paused(true);
            std::thread::sleep(Duration::from_millis(500));
            let emits = emits.lock().unwrap();
            let lens: Vec<usize> = emits.iter().map(|(_, ms)| *ms).collect();
            // The lead, the word, the fade.
            assert_eq!((lens[0], lens.last()), (10, Some(&5)), "word {word}: {lens:?}");
            assert_eq!(lens[1..lens.len() - 1], [20; 15], "word {word}");
            let mut plays_until = emits[0].0;
            for (index, (at, ms)) in emits.iter().enumerate() {
                let spare = plays_until.saturating_duration_since(*at);
                match (index, ms) {
                    // The first chunk goes with the lead.
                    (0 | 1, _) => {}
                    (_, 5) => fades.push(spare),
                    _ => chunks.push(spare),
                }
                plays_until += Duration::from_millis(*ms as u64);
            }
            sink.set_paused(false);
        }
        // Medians: a busy machine wakes the thread late now and then.
        chunks.sort();
        fades.sort();
        let (chunk, fade) = (chunks[chunks.len() / 2], fades[fades.len() / 2]);
        // More than the lead alone leaves, and no more than both.
        assert!(chunk > SINK_LEAD + Duration::from_millis(5), "{chunk:?} in reserve");
        assert!(
            chunk < HAND_AHEAD + SINK_LEAD + Duration::from_millis(5),
            "{chunk:?} in reserve"
        );
        assert!(
            fade > Duration::from_millis(1),
            "the fade comes {fade:?} before it is needed"
        );
        assert!(sink.take_trouble().starvations.is_empty());
    }

    /// Audio that comes right after a dropout began finds the sink still
    /// behind: a second full lead would add its length to the delay each time.
    #[test]
    fn a_quick_refill_adds_no_second_lead() {
        let emits = Arc::new(std::sync::Mutex::new(Vec::<(std::time::Instant, Vec<u8>)>::new()));
        let sink_out = emits.clone();
        let mut sink = PacedPlayback::new(
            f32_mono(),
            Box::new(move |data: &[u8]| {
                sink_out
                    .lock()
                    .unwrap()
                    .push((std::time::Instant::now(), data.to_vec()))
            }),
        );
        sink.write(&pcm(100, 0.5), 0).unwrap();
        let faded =
            |emits: &Vec<(std::time::Instant, Vec<u8>)>| emits.iter().position(|(_, pcm)| pcm.len() == FADE_MONO);
        while faded(&emits.lock().unwrap()).is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        sink.write(&pcm(200, 0.5), 100_000).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let emits = emits.lock().unwrap();
        let fade = faded(&emits).unwrap();
        let (at, next) = &emits[fade + 1];
        let lead = if next.iter().all(|byte| *byte == 0) {
            next.len()
        } else {
            0
        };
        // The sink had 15 ms left: 10 of lead, 5 of fade.
        let missing = at.duration_since(emits[fade].0).saturating_sub(EDGE_FADE);
        assert!(
            lead <= (missing.as_micros() as usize + 1_000) * 192 / 1_000,
            "{lead} bytes of lead, {missing:?} missing"
        );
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
