//! Health-check runner (docs/media-adaptation.md §B2.2).
//!
//! The shell-agnostic half of the seam: sample the live session's network
//! signals over a check window and emit `idfon_media::health::Progress` JSON
//! through a callback. Shells own progress presentation and action buttons;
//! this module only traces.
//!
//! Process-wide, not per call: one attachment and one per-call record, which
//! follow the newest call whose leg attached (call handles grow). A folded
//! record is kept by its call's handle until the shell takes it
//! (`media_health_call_report`, or `media_health_last_report` for the call
//! that ended last), and what it reads of the call itself (codecs, incoming
//! video, LiquidCodec timings) is that call's. A newer call's attach folds an older call's record (cut
//! short, logged) and starts its own; an older call's leg re-attaching does
//! not take them back. A call's stop folds its record (the record so far,
//! which the shell reads at the hang-up); its close ends the sampler and
//! clears what was attached. A stop is not always the hang-up: a republish on
//! the same handle (stereo, an audio route that changes the channel count)
//! stops first, so the sampler runs on until the close, and the republish
//! continues the same record. A closed call never attaches again, nor one
//! whose record was folded and that has not published since. So nothing a
//! call leaves behind carries into the next call (a leg that attached after
//! its stop once left a sampler the next call's record continued), and a
//! republish neither loses health nor splits the record. Per-call health is
//! a follow-up.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use safer_ffi::prelude::*;
use tokio::sync::{watch, Semaphore};

use idfon_media::health::{
    decimate, AudioArrival, CallRecord, CodecClock, Context, Leg, LiquidTiming, NetPoint, PacketCounts, PathSwitch,
    Progress, Report, Sample, VideoRateRecord, TIMELINE_CAP,
};

/// The health-check ALPN: one request, one `Leg` reply, on the call's own
/// endpoint (docs/media-adaptation.md §B2.2).
pub const HEALTH_ALPN: &[u8] = idfon_core::alpn::HEALTH;

/// One reading of the link a subscription plays over, in the shape the
/// health record, the status line and the audio rendition policy read.
///
/// The old `moq_media::net::NetworkSignals` is gone upstream; this mirrors its
/// fields from iroh-live's per-link `NetworkSample` (`Subscription::serving_link`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct NetworkSignals {
    pub rtt: Duration,
    pub min_rtt: Duration,
    pub loss_rate: f64,
    pub goodput_bps: Option<u64>,
    pub delivery_bps: Option<u64>,
}

impl From<iroh_live::NetworkSample> for NetworkSignals {
    fn from(sample: iroh_live::NetworkSample) -> Self {
        Self {
            rtt: sample.rtt.unwrap_or_default(),
            min_rtt: sample.min_rtt.or(sample.rtt).unwrap_or_default(),
            loss_rate: sample.loss.unwrap_or(0.0),
            goodput_bps: sample.throughput,
            delivery_bps: sample.delivery,
        }
    }
}

/// How often [`signals_of`] reads the serving link.
const SIGNAL_PERIOD: Duration = Duration::from_millis(250);

/// A watch of `subscription`'s serving link, refreshed every [`SIGNAL_PERIOD`]
/// until the subscription closes or every receiver is gone.
pub(crate) fn signals_of(subscription: &iroh_live::Subscription) -> watch::Receiver<NetworkSignals> {
    let initial = subscription
        .serving_link()
        .map(|link| NetworkSignals::from(link.sample))
        .unwrap_or_default();
    let (tx, rx) = watch::channel(initial);
    let subscription = subscription.clone();
    crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut tick = tokio::time::interval(SIGNAL_PERIOD);
        loop {
            tokio::select! {
                _ = subscription.closed() => break,
                _ = tx.closed() => break,
                _ = tick.tick() => {
                    if let Some(link) = subscription.serving_link() {
                        let next = NetworkSignals::from(link.sample);
                        tx.send_if_modified(|current| {
                            let changed = *current != next;
                            *current = next;
                            changed
                        });
                    }
                }
            }
        }
    });
    rx
}

// What is attached belongs to the call [`OWNER`] names, and goes when that
// call closes or another call takes over ([`finish_call_sampling`],
// [`attach`]). So does its sampler ([`CALL`]), which a stop folds but leaves
// running.
// carried-state: scope=call, ends=clear_sources(): finish_call_sampling at the owning call's close,
// or attach_leg when another call takes over
static SIGNALS: Mutex<Option<watch::Receiver<NetworkSignals>>> = Mutex::new(None);
/// Prefer the dedicated video subscription when measuring video admission;
/// the parallel audio subscription can otherwise overwrite its signals.
// carried-state: scope=call, ends=clear_sources(), as SIGNALS
static VIDEO_SIGNALS: Mutex<Option<watch::Receiver<NetworkSignals>>> = Mutex::new(None);
/// The owning call's received channel count (1 when unknown).
// carried-state: scope=call, ends=clear_sources() sets it back to 1, as SIGNALS
static CHANNELS: AtomicU64 = AtomicU64::new(1);
/// The endpoint of the attached session: where a merged check dials out.
// carried-state: scope=call, ends=clear_sources(), as SIGNALS
static ENDPOINT: Mutex<Option<Endpoint>> = Mutex::new(None);
/// The attached session's connection: what the per-call record reads path
/// state (direct/relay, path switches) from.
// carried-state: scope=call, ends=clear_sources(), as SIGNALS
static CONN: Mutex<Option<Connection>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Serve the health ALPN on a call session's router, alongside MoQ
/// (`media::plane` mounts it once on the media plane's own endpoint).
pub(crate) fn serve(router: iroh::protocol::RouterBuilder) -> iroh::protocol::RouterBuilder {
    router.accept(HEALTH_ALPN, Arc::new(HealthProtocol))
}

/// The call (media handle) the attachment and the record follow; 0 = none.
/// Taken before [`CALL`] by everything that takes both.
// carried-state: scope=call, ends=finish_call_sampling sets it to 0 at the owning call's close;
// a newer call's attach_leg replaces it
static OWNER: Mutex<u64> = Mutex::new(0);

/// Attach call `call`'s live session connection and signals so checks and
/// the per-call record can sample them. Call it when a subscription is
/// established; the last one wins, and a re-attach (the re-subscribe loop)
/// keeps the record accumulating rather than starting a new one. A call older
/// than the one attached is ignored (health follows the newest call); a newer
/// one folds the older call's record and starts its own. A call that is
/// unknown, closed, or whose record was folded at its stop (and that has not
/// published again since) is refused. Returns whether it attached.
pub(crate) fn attach(
    call: &crate::media::MediaCall,
    endpoint: &Endpoint,
    conn: &Connection,
    signals: watch::Receiver<NetworkSignals>,
) -> bool {
    attach_leg(call, endpoint, conn, signals, false)
}

/// Attach the video leg separately so an audio resubscribe cannot replace the
/// goodput source that gates video admission. Refused as [`attach`] is.
pub(crate) fn attach_video(
    call: &crate::media::MediaCall,
    endpoint: &Endpoint,
    conn: &Connection,
    signals: watch::Receiver<NetworkSignals>,
) -> bool {
    attach_leg(call, endpoint, conn, signals, true)
}

fn attach_leg(
    call: &crate::media::MediaCall,
    endpoint: &Endpoint,
    conn: &Connection,
    signals: watch::Receiver<NetworkSignals>,
    video: bool,
) -> bool {
    // A handle no open call has: nothing would ever fold its record.
    if crate::media::lookup(call.id).is_none() {
        return false;
    }
    let mut owner = lock(&OWNER);
    // Read under OWNER, which a close's fold takes after it marks the call:
    // either this sees the mark, or the fold sees this attachment and clears
    // it. Either way nothing outlives the call.
    if call.closed() || call.record_folded() || *owner > call.id {
        return false;
    }
    // Another call's record (an older call this one replaces) folds before
    // its sources go, so it reads its own connection.
    let other = {
        let mut slot = lock(&CALL);
        slot.take_if(|sampler| sampler.call != call.id)
    };
    if let Some(other) = other {
        // A call that stopped (or closed) has had its record; its sampler
        // only waited for a republish.
        match crate::media::lookup(other.call).filter(|media| !media.closed() && !media.record_folded()) {
            Some(media) => {
                tracing::info!(
                    target: "quality",
                    call = call.id,
                    replaced = other.call,
                    "health: another call's record folded; following this call"
                );
                fold(other, Seen::of(&media));
            }
            None => {
                other.stop.store(true, Ordering::Relaxed);
                tracing::info!(
                    target: "quality",
                    call = call.id,
                    replaced = other.call,
                    "health: a stopped call's sampler ends; following this call"
                );
            }
        }
    }
    if *owner != call.id {
        // Nothing the previous call attached carries into this one.
        clear_sources();
    }
    *owner = call.id;
    *lock(&ENDPOINT) = Some(endpoint.clone());
    *lock(&CONN) = Some(conn.clone());
    if video {
        *lock(&VIDEO_SIGNALS) = Some(signals.clone());
    }
    *lock(&SIGNALS) = Some(signals);
    start_call_sampling(call);
    drop(owner);
    true
}

/// What a record reads of its call itself, rather than of what is attached:
/// the received codecs (for the tags) and its incoming video. Read from the
/// call: on a close it has already left the open-call map.
struct Seen {
    codecs: crate::media::Codecs,
    /// Frames the call's watches presented so far (`crate::video::frames_presented`).
    video_frames: u64,
    /// The rendition its video plays, and how long since its last frame (ms).
    video: (Option<String>, Option<u64>),
}

impl Seen {
    fn of(media: &crate::media::MediaCall) -> Self {
        Self {
            codecs: crate::media::incoming_codecs(media),
            video_frames: crate::video::frames_presented(&media.video),
            video: crate::video::health_view(&media.video),
        }
    }
}

/// The call health follows, while it is open.
fn owner_call() -> Option<Arc<crate::media::MediaCall>> {
    let owner = *lock(&OWNER);
    (owner != 0).then(|| crate::media::lookup(owner)).flatten()
}

/// Frames `call`'s watches presented so far; 0 without a call.
fn frames_of(call: Option<&crate::media::MediaCall>) -> u64 {
    call.map_or(0, |call| crate::video::frames_presented(&call.video))
}

/// Forget what is attached (under [`OWNER`]): the owning call closed, or
/// another call took over.
fn clear_sources() {
    *lock(&ENDPOINT) = None;
    *lock(&CONN) = None;
    *lock(&SIGNALS) = None;
    *lock(&VIDEO_SIGNALS) = None;
    *lock(&PATH_LOSS) = PathLoss::default();
    CHANNELS.store(1, Ordering::Relaxed);
}

/// The video leg's signals while its subscription lives, else the audio
/// leg's. A redial ends the video subscription while its player follows the
/// broadcast onto the new session, and never attaches again; a watch whose
/// sender is gone keeps its last value, so the record repeated one sample for
/// the rest of the call (2026-12-11). The audio leg attaches on every attempt.
fn current_signals() -> Option<watch::Receiver<NetworkSignals>> {
    let video = VIDEO_SIGNALS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let audio = SIGNALS.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    pick_signals(video, audio)
}

fn pick_signals(
    video: Option<watch::Receiver<NetworkSignals>>,
    audio: Option<watch::Receiver<NetworkSignals>>,
) -> Option<watch::Receiver<NetworkSignals>> {
    match video {
        // `has_changed` fails once the sender is gone.
        Some(video) if video.has_changed().is_ok() => Some(video),
        video => audio.or(video),
    }
}

/// Call `call`'s received channel count, for the mono/stereo tips. No-op
/// unless health follows `call`.
pub(crate) fn set_channels(call: u64, channels: u64) {
    let owner = lock(&OWNER);
    if *owner == call {
        CHANNELS.store(channels.max(1), Ordering::Relaxed);
    }
}

fn take_sample(signals: &watch::Receiver<NetworkSignals>) -> Sample {
    let loss = path_loss();
    let signals = signals.borrow();
    Sample {
        rtt_ms: signals.rtt.as_millis() as u64,
        min_rtt_ms: signals.min_rtt.as_millis() as u64,
        loss_pct: loss.unwrap_or(signals.loss_rate) * 100.0,
        goodput_kbps: signals.goodput_bps.map(|bps| bps / 1_000),
        delivery_bps: signals.delivery_bps,
    }
}

/// The span loss is read over, as iroh-live's link sampler reads it.
const LOSS_WINDOW: Duration = Duration::from_secs(2);
/// The fewest packets a window needs for a loss rate; under it, none.
const LOSS_MIN_PACKETS: u64 = 20;

/// Running counts of one path, read over time, for a loss rate that leaves
/// out what was not lost. iroh-live's link sampler counts every loss noq
/// declares, and noq declares packets that arrive late or out of order lost
/// first and takes them back later (our fork's `spurious_lost_packets`): on a
/// real call (2026-12-13) a phone sending over Wi-Fi to one on cellular
/// declared 1,827 packets lost, 1,717 of them spurious, so its record read
/// 3.5% loss for 0.2%, and the verdict told its user to turn the video off.
/// The video rate has read the counts this way since 2026-12-04.
#[derive(Debug, Default)]
struct PathLoss {
    /// (when, which path, sent, lost), oldest first.
    readings: std::collections::VecDeque<(Instant, (usize, iroh::endpoint::PathId), u64, u64)>,
}

impl PathLoss {
    /// Folds in path `path`'s running counts at `now`: packets sent, and
    /// lost less those acknowledged after all. Returns the share lost over
    /// the last [`LOSS_WINDOW`]: zero until the path has one with
    /// [`LOSS_MIN_PACKETS`] sent. A new path starts over.
    fn read(&mut self, now: Instant, path: (usize, iroh::endpoint::PathId), sent: u64, lost: u64) -> f64 {
        if self.readings.back().is_some_and(|reading| reading.1 != path) {
            self.readings.clear();
        }
        self.readings.push_back((now, path, sent, lost));
        // Keep the newest reading at least a window old, and what follows.
        while self
            .readings
            .get(1)
            .is_some_and(|next| now.saturating_duration_since(next.0) >= LOSS_WINDOW)
        {
            self.readings.pop_front();
        }
        let Some(&(at, _, base_sent, base_lost)) = self.readings.front() else {
            return 0.0;
        };
        let sent = sent.saturating_sub(base_sent);
        if now.saturating_duration_since(at) < LOSS_WINDOW || sent < LOSS_MIN_PACKETS {
            return 0.0;
        }
        (lost.saturating_sub(base_lost) as f64 / sent as f64).min(1.0)
    }
}

// carried-state: scope=call+network, ends=clear_sources() resets it; read() starts over on a new path,
// drops readings past LOSS_WINDOW
static PATH_LOSS: Mutex<PathLoss> = Mutex::new(PathLoss {
    readings: std::collections::VecDeque::new(),
});

/// The share of packets lost on the attached connection's selected path over
/// the last [`LOSS_WINDOW`], less MTU probes and less the losses acknowledged
/// after all ([`PathLoss`]); `None` without a connection or a selected path.
fn path_loss() -> Option<f64> {
    let conn = CONN.lock().unwrap_or_else(|poison| poison.into_inner()).clone()?;
    let paths = conn.paths();
    let path = paths.iter().find(|path| path.is_selected())?;
    let stats = path.stats();
    let sent = stats.sent_packets.saturating_sub(stats.sent_plpmtud_probes);
    let lost = stats
        .lost_packets
        .saturating_sub(stats.lost_plpmtud_probes)
        .saturating_sub(stats.spurious_lost_packets);
    let mut loss = PATH_LOSS.lock().unwrap_or_else(|poison| poison.into_inner());
    // The clock read under the lock: readers on other threads stay in order.
    Some(loss.read(Instant::now(), (conn.stable_id(), path.id()), sent, lost))
}

// --- Per-call quality record (docs/media-adaptation.md §C1) --------------

/// Each call's folded record as JSON (`idfon_media::health::CallRecord`), by
/// call handle, until the shell takes it to ship to `Diag` at the hang-up
/// ([`media_health_call_report`], [`media_health_last_report`]). Keyed by
/// call: one record, kept process-wide and unread (a call whose record a
/// newer call folded early, a close the shell read nothing after), shipped
/// at a later hang-up as that call's own.
// carried-state: scope=call, ends=media_health_call_report / media_health_last_report take a call's;
// resume_call_sampling withdraws its call's; past REPORTS_KEPT the oldest call's goes
static REPORTS: Mutex<std::collections::BTreeMap<u64, String>> = Mutex::new(std::collections::BTreeMap::new());
/// Unread records kept at most: an app takes each at its call's hang-up, so
/// more are calls nobody will ask for.
const REPORTS_KEPT: usize = 8;
/// The call that stopped or closed last: the one whose record
/// [`media_health_last_report`] takes. 0 = none yet.
// carried-state: scope=call, ends=the next stop or close (finish_call_sampling) replaces it; it only
// names a record in REPORTS, which its call's own read takes
static LAST_ENDED: AtomicU64 = AtomicU64::new(0);

/// What one call accumulates between [`start_call_sampling`] and
/// [`finish_call_sampling`].
struct CallSampler {
    /// The call (media handle) the record is of: only its notes fold in.
    call: u64,
    stop: std::sync::Arc<AtomicBool>,
    started: Instant,
    started_wall_ms: u64,
    timeline: std::sync::Arc<Mutex<Vec<NetPoint>>>,
    switches: std::sync::Arc<Mutex<Vec<PathSwitch>>>,
    audio: std::sync::Arc<Mutex<AudioArrival>>,
    /// Liquid's per-frame time: encode, decode.
    liquid: Mutex<(CodecClock, CodecClock)>,
    /// What the outgoing video rate did, added up from its driver's ticks.
    video_rate: Mutex<Option<idfon_adapt::video_rate::RateStats>>,
    /// How late each incoming video frame arrived, by its sender's rate.
    frame_waits: Mutex<idfon_adapt::forward_delay::FrameWaits>,
    /// A group call's tile budget changes (crate::tiles).
    // carried-state: scope=call, ends=drops with its CallSampler (see CALL); capped at 256 steps
    tiles: Mutex<Vec<idfon_media::health::TileStep>>,
    video_seen: std::sync::Arc<AtomicBool>,
    underruns_at_start: u64,
    mic_gaps_at_start: crate::media::MicCounts,
    video_frames_at_start: u64,
}

// carried-state: scope=call, ends=finish_call_sampling takes it at its call's close;
// attach_leg takes an older call's when a newer attaches
static CALL: Mutex<Option<CallSampler>> = Mutex::new(None);

/// Snapshot decoded-audio gap counters for the bounded health-check window.
fn audio_arrival_snapshot() -> Option<AudioArrival> {
    let audio = CALL
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_ref()?
        .audio
        .clone();
    let snapshot = *audio.lock().unwrap_or_else(|poison| poison.into_inner());
    Some(snapshot)
}

fn audio_window_counts(before: Option<AudioArrival>) -> (u64, u64, u64) {
    match (before, audio_arrival_snapshot()) {
        (Some(before), Some(after)) => after.window_counts_since(&before),
        _ => (0, 0, 0),
    }
}

/// The attached connection's selected path: id and relay flag.
/// The attached connection's selected path: id, relay flag, and the addresses
/// that identify *which* network it runs on (a `PathId` alone cannot).
fn selected_path() -> Option<(String, bool, String, String)> {
    let conn = CONN.lock().unwrap_or_else(|poison| poison.into_inner()).clone()?;
    let paths = conn.paths();
    let selected = paths.iter().find(|p| p.is_selected())?;
    Some((
        format!("{:?}", selected.id()),
        selected.is_relay(),
        local_label(&format!("{:?}", selected.local_addr())),
        selected.remote_addr().to_string(),
    ))
}

/// The local interface IP from a path's local address, for the record and the
/// shell's "which network is this call on" line. `LocalTransportAddr`'s
/// variants are not public, so this reads its debug form (`Ip(Some(addr))`);
/// anything else (relay, unknown) is reported as-is.
fn local_label(local: &str) -> String {
    local
        .strip_prefix("Ip(Some(")
        .and_then(|rest| rest.strip_suffix("))"))
        .unwrap_or(local)
        .to_string()
}

/// The path and its signals for the status line.
pub(crate) struct NetworkSummary {
    pub relay: bool,
    pub rtt_ms: Option<u64>,
    pub loss_pct: f64,
    pub delivery_bps: Option<u64>,
}

/// Call `call`'s path and signals for its status line; `None` unless health
/// follows `call` (what is attached is another call's then, or a dead one's).
pub(crate) fn network_summary(call: u64) -> Option<NetworkSummary> {
    let owner = lock(&OWNER);
    if *owner != call {
        return None;
    }
    drop(owner);
    let (_, relay, _, _) = selected_path()?;
    let signals = current_signals();
    let sample = signals.as_ref().map(take_sample);
    Some(NetworkSummary {
        relay,
        rtt_ms: sample.as_ref().map(|s| s.rtt_ms).filter(|ms| *ms > 0),
        loss_pct: sample.as_ref().map_or(0.0, |s| s.loss_pct),
        delivery_bps: sample.and_then(|s| s.delivery_bps),
    })
}

/// Sample the attached session for the length of call `call`. Starts with
/// [`attach`] (which folds another call's record first); the record is
/// produced by [`finish_call_sampling`]. A re-attach (the re-subscribe loop)
/// keeps the same record accumulating.
fn start_call_sampling(media: &crate::media::MediaCall) {
    let call = media.id;
    let mut slot = lock(&CALL);
    if slot.is_some() {
        return;
    }
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let timeline = std::sync::Arc::new(Mutex::new(Vec::new()));
    let switches = std::sync::Arc::new(Mutex::new(Vec::new()));
    let last_path = std::sync::Arc::new(Mutex::new(None));
    let audio = std::sync::Arc::new(Mutex::new(AudioArrival::new()));
    let video_seen = std::sync::Arc::new(AtomicBool::new(false));
    let video_frames_at_start = crate::video::frames_presented(&media.video);
    let thread_stop = stop.clone();
    let thread_timeline = timeline.clone();
    let thread_switches = switches.clone();
    let thread_last_path = last_path.clone();
    let thread_video = video_seen.clone();
    let started = Instant::now();
    std::thread::spawn(move || {
        // Every `stride`-th tick is kept (`thin`).
        let (mut tick, mut stride) = (0u64, 1u64);
        while !thread_stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(500));
            // Sources are re-read each tick: a return-leg re-invite swaps the
            // subscription (and with it SIGNALS/CONN) mid-call.
            let Some(signals) = current_signals() else {
                continue;
            };
            let sample = take_sample(&signals);
            let t_ms = started.elapsed().as_millis() as u64;
            if crate::media::sends_video(call) {
                thread_video.store(true, Ordering::Relaxed);
            }
            // Path state comes from the connection each tick: a path switch
            // mid-call is a timeline event (#22's handover evidence).
            let path = selected_path();
            let relay = path
                .as_ref()
                .or(thread_last_path.lock().unwrap_or_else(|p| p.into_inner()).as_ref())
                .map(|(_, relay, _, _)| *relay)
                .unwrap_or(false);
            if let Some(path) = path {
                let mut last = thread_last_path.lock().unwrap_or_else(|p| p.into_inner());
                if last.as_ref() != Some(&path) {
                    let mut switches = thread_switches.lock().unwrap_or_else(|p| p.into_inner());
                    switches.push(PathSwitch {
                        t_ms,
                        path: path.0.clone(),
                        relay: path.1,
                        local_addr: path.2.clone(),
                        remote_addr: path.3.clone(),
                    });
                    let excess = switches.len().saturating_sub(SWITCHES_KEEP);
                    switches.drain(..excess);
                    *last = Some(path);
                }
            }
            tick += 1;
            if tick % stride != 0 {
                continue;
            }
            let mut timeline = thread_timeline.lock().unwrap_or_else(|poison| poison.into_inner());
            timeline.push(NetPoint {
                t_ms,
                rtt_ms: sample.rtt_ms,
                min_rtt_ms: sample.min_rtt_ms,
                loss_pct: sample.loss_pct,
                goodput_kbps: sample.goodput_kbps,
                delivery_bps: sample.delivery_bps,
                relay,
            });
            thin(&mut timeline, &mut stride);
        }
    });
    *slot = Some(CallSampler {
        call,
        stop,
        started,
        started_wall_ms: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_millis() as u64)
            .unwrap_or(0),
        timeline,
        switches,
        audio,
        liquid: Mutex::new((CodecClock::new(), CodecClock::new())),
        video_rate: Mutex::new(None),
        frame_waits: Mutex::new(Default::default()),
        tiles: Mutex::new(Vec::new()),
        video_seen,
        underruns_at_start: crate::media::underruns(),
        mic_gaps_at_start: crate::media::mic_counts(),
        video_frames_at_start,
    });
}

/// Add what call `call`'s outgoing video rate did since it last said, for its
/// record (crate::video_rate, every tick). No-op unless `call` is the call
/// health follows ([`attach`]) and it is sampling.
pub(crate) fn note_video_rate(call: u64, stats: idfon_adapt::video_rate::RateStats) {
    if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == call) {
        sampler
            .video_rate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get_or_insert_default()
            .add(&stats);
    }
}

/// A video frame of call `call` arrived `wait` later than the fastest recent
/// one while its sender sent at `sender_bps`, for the record (crate::video,
/// every frame). No-op unless `call` is the call health follows and it is
/// sampling.
pub(crate) fn note_frame_wait(call: u64, wait: Duration, sender_bps: Option<u64>) {
    if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == call) {
        sampler
            .frame_waits
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record(wait, sender_bps);
    }
}

/// Call `call`'s tile budget went `from` → `to` for `reason` with `showing`
/// tile watches up, for the record (crate::tiles). Kept to the first 256
/// changes. No-op unless `call` is the call health follows and it is
/// sampling.
pub(crate) fn note_tiles(call: u64, from: usize, to: usize, reason: &str, showing: usize) {
    if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == call) {
        let mut tiles = sampler.tiles.lock().unwrap_or_else(|poison| poison.into_inner());
        if tiles.len() < 256 {
            tiles.push(idfon_media::health::TileStep {
                at_ms: sampler.started.elapsed().as_millis() as u64,
                from: from as u8,
                to: to as u8,
                reason: reason.to_owned(),
                showing: showing as u8,
            });
        }
    }
}

/// Which way a Liquid frame went through the codec.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LiquidWay {
    Encode,
    Decode,
}

/// When the last slow-Liquid line was logged (ms since the epoch), so a
/// struggling phone logs one line every few seconds, not one per frame.
// carried-state: scope=process, ends=never reset: a log throttle (one line per 5 s), steers no media
static LIQUID_SLOW_LOGGED_MS: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    /// The call whose listen leg runs the current task ([`in_call`]): the
    /// LiquidCodec decodes in it are that call's.
    // carried-state: scope=leg, ends=in_call's scope: set only while one leg attempt runs
    static LIQUID_CALL: u64;
}

/// Runs `leg`, a listen leg's attempt of call `call`, with the LiquidCodec
/// decodes in it counted as that call's ([`note_liquid`]).
pub(crate) async fn in_call<F: std::future::Future>(call: u64, leg: F) -> F::Output {
    LIQUID_CALL.scope(call, leg).await
}

/// One Liquid frame took `took`, folded into the record of the call it
/// belongs to when health samples that call: a decode belongs to the call
/// whose leg ran it ([`in_call`]); an encode, which runs in the publisher's
/// own tasks, to the one call that sends LiquidCodec, and to none while
/// several do. A frame slower than its own 80 ms is also logged (at most
/// every 5 s), so a call's log lines it up against `audio starved`.
pub(crate) fn note_liquid(way: LiquidWay, took: Duration) {
    let us = took.as_micros() as u64;
    let of = match way {
        LiquidWay::Encode => crate::media::sole_liquid_sender(),
        LiquidWay::Decode => LIQUID_CALL.try_with(|call| *call).ok(),
    };
    if let Some(of) = of {
        let call = CALL.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(call) = call.as_ref().filter(|sampler| sampler.call == of) {
            let mut clocks = call.liquid.lock().unwrap_or_else(|poison| poison.into_inner());
            match way {
                LiquidWay::Encode => clocks.0.record(us),
                LiquidWay::Decode => clocks.1.record(us),
            }
        }
    }
    if us > 80_000 {
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_millis() as u64)
            .unwrap_or(0);
        let last = LIQUID_SLOW_LOGGED_MS.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) >= 5_000
            && LIQUID_SLOW_LOGGED_MS
                .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            tracing::info!(target: "quality", ?way, took_ms = us / 1_000, "liquid frame slower than real time");
        }
    }
}

// The audio notes below fold into call `call`'s record only: another call's
// legs (call waiting, glare) never land in it.

/// Feed one decoded frame of call `call` into its record's audio fold (the
/// decode loop's pts observations). Time runs from the record's own start,
/// so a second subscribe leg (return-leg re-invite) keeps one timeline.
pub(crate) fn note_frame(call: u64, pts_us: u64, pts_gap_us: u64) {
    if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == call) {
        let arrival_us = sampler.started.elapsed().as_micros() as u64;
        lock(&sampler.audio).record(arrival_us, pts_us, pts_gap_us);
    }
}

/// One playback write of call `call` left `depth` of audio buffered ahead of
/// the speaker: folded into its record's playout depth.
pub(crate) fn note_playout(call: u64, depth: std::time::Duration) {
    with_audio(call, |audio| audio.record_playout(depth.as_micros() as u64));
}

/// Lost packets call `call`'s decoder rebuilt or concealed, and holes too
/// long to bridge, since the last note, folded into its record.
pub(crate) fn note_losses(call: u64, recovered: u64, concealed: u64, unbridged: u64) {
    if recovered == 0 && concealed == 0 && unbridged == 0 {
        return;
    }
    with_audio(call, |audio| audio.record_losses(recovered, concealed, unbridged));
}

/// Call `call`'s sender declared a pause (a silent talker): the quiet before
/// its next frame is not a stall.
pub(crate) fn note_pause(call: u64) {
    with_audio(call, AudioArrival::record_pause);
}

/// Playout trouble a leg of call `call` saw, folded into its record.
pub(crate) fn note_playout_trouble(call: u64, trouble: &idfon_media::seam::PlayoutTrouble) {
    if trouble.starvations.is_empty() && trouble.late_emits == 0 && trouble.caught_up.is_zero() {
        return;
    }
    with_audio(call, |audio| {
        for (_, quiet) in &trouble.starvations {
            audio.record_starvation(quiet.as_micros() as u64);
        }
        audio.record_late_emits(trouble.late_emits);
        audio.record_caught_up(trouble.caught_up.as_micros() as u64);
    });
}

/// Runs `f` on call `call`'s audio fold. No-op unless `call` is sampling.
fn with_audio(call: u64, f: impl FnOnce(&mut AudioArrival)) {
    if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == call) {
        f(&mut lock(&sampler.audio));
    }
}

/// Points a running call keeps. Past this, every other point goes and the
/// sampling stride doubles, so the timeline stays uniform and bounded (the
/// record decimates to `TIMELINE_CAP` anyway). Unbounded, a 10 h group call
/// held ~72k points and cloned them for every report.
const TIMELINE_KEEP: usize = 4 * TIMELINE_CAP;
/// Path switches a running call keeps: the newest.
const SWITCHES_KEEP: usize = 256;

fn thin(timeline: &mut Vec<NetPoint>, stride: &mut u64) {
    if timeline.len() > TIMELINE_KEEP {
        let mut keep = false;
        timeline.retain(|_| {
            keep = !keep;
            keep
        });
        *stride *= 2;
    }
}

/// Fold the call's accumulators into the record (the same shape whether the
/// call is still running or just ended), with what `seen` read of the call.
fn build_record(call: &CallSampler, seen: Seen) -> CallRecord {
    let underruns = crate::media::underruns().saturating_sub(call.underruns_at_start);
    let points = call
        .timeline
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let samples: Vec<Sample> = points
        .iter()
        .map(|p| Sample {
            rtt_ms: p.rtt_ms,
            min_rtt_ms: p.min_rtt_ms,
            loss_pct: p.loss_pct,
            goodput_kbps: p.goodput_kbps,
            delivery_bps: p.delivery_bps,
        })
        .collect();
    let context = Context {
        video_on: call.video_seen.load(Ordering::Relaxed),
        stereo: CHANNELS.load(Ordering::Relaxed) > 1,
    };
    let audio = call
        .audio
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .stats(underruns);
    let video_frames = seen.video_frames.saturating_sub(call.video_frames_at_start);
    let mut leg = Leg::fold_with_media(
        &samples,
        underruns,
        audio.stalls_over_100ms,
        audio.missing_frames,
        video_frames,
    );
    leg.audio_starvations = audio.starvations;
    set_mic_gaps(&mut leg, call.mic_gaps_at_start);
    (leg.video_rendition, leg.video_frame_age_ms) = seen.video;
    leg.window_ms = call.started.elapsed().as_millis() as u64;
    let report = Report::one_sided(leg, context);
    // One snapshot: a guard held across the literal would deadlock `tags`.
    let conn = CONN.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    CallRecord {
        started_ms: call.started_wall_ms,
        duration_ms: call.started.elapsed().as_millis() as u64,
        context,
        audio,
        report,
        timeline: decimate(&points, TIMELINE_CAP),
        path_switches: call
            .switches
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone(),
        packets: conn.as_ref().map(packet_counts),
        tags: tags(conn.as_ref(), context, seen.codecs),
        liquid: liquid_timing(call),
        video_rate: video_rate(call),
        frame_waits: frame_waits(call),
        tiles: call.tiles.lock().unwrap_or_else(|poison| poison.into_inner()).clone(),
    }
}

/// The record's frame waits: each sender rate band that saw a frame, with
/// its bins.
fn frame_waits(call: &CallSampler) -> std::collections::BTreeMap<String, Vec<u32>> {
    let waits = *call.frame_waits.lock().unwrap_or_else(|poison| poison.into_inner());
    waits
        .bands()
        .map(|(band, bins)| (band.to_string(), bins.to_vec()))
        .collect()
}

/// The record's video rate block, when a driver followed a viewer.
fn video_rate(call: &CallSampler) -> Option<VideoRateRecord> {
    let stats = (*call.video_rate.lock().unwrap_or_else(|poison| poison.into_inner()))?;
    Some(VideoRateRecord {
        ticks: stats.ticks,
        climbed: stats.climbed,
        climbed_over_floor: stats.climbed_over_floor,
        climb_capped: stats.climb_capped,
        returned: stats.returned,
        held_queue: stats.held_queue,
        held_drop: stats.held_drop,
        held_settling: stats.held_settling,
        no_video: stats.no_video,
        capped: stats.capped,
        dropped_queue: stats.dropped_queue,
        dropped_loss: stats.dropped_loss,
        queue_bands: stats.queue_bands,
        floor_max_ms: stats.floor_max_ms,
        viewer_readings: stats.viewer_readings,
    })
}

/// The record's Liquid timing, when either direction ran Liquid.
fn liquid_timing(call: &CallSampler) -> Option<LiquidTiming> {
    let (encode, decode) = *call.liquid.lock().unwrap_or_else(|poison| poison.into_inner());
    (encode.frames() > 0 || decode.frames() > 0).then(|| LiquidTiming {
        encode: encode.timing(),
        decode: decode.timing(),
    })
}

/// The record's badges ([`CallRecord::tags`]): the key exchange of the
/// attached connection, then the call's received codecs.
fn tags(conn: Option<&Connection>, context: Context, (audio, video): crate::media::Codecs) -> Vec<String> {
    let post_quantum = conn
        .and_then(idfon_core::tls::negotiated_group)
        .is_some_and(idfon_core::tls::is_post_quantum);
    badges(post_quantum, audio.as_deref(), video.as_deref(), context)
}

/// The badges for a call: `PQC`, the video codec on a video call
/// ([`crate::video::codec_name`]), the audio codec,
/// `Stereo`. Codecs it does not name get no badge.
fn badges(post_quantum: bool, audio: Option<&str>, video: Option<&str>, context: Context) -> Vec<String> {
    let video = video.filter(|_| context.video_on).and_then(crate::video::codec_name);
    let audio = audio.and_then(|codec| match codec {
        "liquid" => Some("Liquid"),
        "opus" => Some("Opus"),
        _ => None,
    });
    [
        post_quantum.then_some("PQC"),
        video,
        audio,
        context.stereo.then_some("Stereo"),
    ]
    .into_iter()
    .flatten()
    .map(str::to_string)
    .collect()
}

/// What this side sent and lost on `conn`: over every path, and on the one
/// selected now.
fn packet_counts(conn: &Connection) -> PacketCounts {
    let stats = conn.stats();
    let mut counts = PacketCounts {
        sent: stats.sent_packets,
        lost: stats.lost_packets,
        ..PacketCounts::default()
    };
    let paths = conn.paths();
    counts.open_paths = paths.iter().count() as u32;
    if let Some(path) = paths.iter().find(|path| path.is_selected()) {
        let path = path.stats();
        counts.path_sent = path.sent_packets;
        counts.path_lost = path.lost_packets;
        counts.path_spurious = path.spurious_lost_packets;
        counts.path_mtu_probes = path.lost_plpmtud_probes;
    }
    counts
}

/// Produce the per-call quality record at call `call`'s stop: fold the
/// call's timeline, path switches and audio stats; log it (telemetry); keep
/// it for [`media_health_last_report`] so the shell can ship it to `Diag`.
/// No-op, past marking the call's record folded, unless health follows
/// `media`. Reads the codecs from `media` itself: on a close the call has
/// already left the open-call map.
///
/// A stop is not always the end: a republish on the same handle (stereo, an
/// audio route that changes the channel count) stops first. So the stop
/// folds the record so far without ending the sampler, and an open call
/// keeps what it attached: a republish continues the same record
/// ([`resume_call_sampling`]), and the hang-up's stop folds the whole call.
/// The close (which stops the call again) ends the sampler and clears what
/// was attached, folding the record only if no stop did since the last
/// publish: a stale second record would read as the next call's.
pub(crate) fn finish_call_sampling(media: &crate::media::MediaCall) {
    let mut owner = lock(&OWNER);
    LAST_ENDED.store(media.id, Ordering::Relaxed);
    // Under OWNER, as `attach` reads it: from here no leg or watch of this
    // call attaches until it publishes again.
    let folded = media.fold_record();
    if *owner != media.id {
        return;
    }
    if !folded {
        // Before the sources go: the record reads the call's connection.
        let seen = Seen::of(media);
        if let Some(sampler) = lock(&CALL).as_ref().filter(|sampler| sampler.call == media.id) {
            record(sampler, seen);
        }
    }
    if media.closed() {
        *owner = 0;
        if let Some(sampler) = lock(&CALL).take_if(|sampler| sampler.call == media.id) {
            sampler.stop.store(true, Ordering::Relaxed);
        }
        clear_sources();
    }
    drop(owner);
}

/// Call `media` published again on its handle after a stop. Its legs and
/// watches may attach again, and if health still follows it, its record
/// continues: the one its stop folded was the call so far, and is withdrawn
/// unless already read, so the hang-up ships the whole call once.
pub(crate) fn resume_call_sampling(media: &crate::media::MediaCall) {
    let owner = lock(&OWNER);
    if !media.unfold_record() || *owner != media.id || media.closed() {
        return;
    }
    let kept = lock(&CALL).as_ref().is_some_and(|sampler| sampler.call == media.id);
    let withdrawn = kept && lock(&REPORTS).remove(&media.id).is_some();
    if !kept && lock(&SIGNALS).is_some() {
        start_call_sampling(media);
    }
    tracing::info!(
        target: "quality",
        call = media.id,
        continued = kept,
        withdrawn,
        "health: call published again; its record continues"
    );
    drop(owner);
}

/// Stop `sampler` and fold its record: logged, and kept for
/// [`media_health_last_report`].
fn fold(sampler: CallSampler, seen: Seen) {
    sampler.stop.store(true, Ordering::Relaxed);
    record(&sampler, seen);
}

/// Fold `sampler`'s record so far, leaving it running: logged, and kept for
/// [`media_health_last_report`].
fn record(sampler: &CallSampler, seen: Seen) {
    let json = serde_json::to_string(&build_record(sampler, seen)).unwrap_or_default();
    tracing::info!(target: "quality", call = sampler.call, "per-call record: {json}");
    eprintln!("[health] per-call record: {json}");
    let mut reports = lock(&REPORTS);
    reports.insert(sampler.call, json);
    while reports.len() > REPORTS_KEPT {
        if let Some((call, _)) = reports.pop_first() {
            tracing::info!(target: "quality", call, "health: an unread call record dropped");
        }
    }
}

/// The running call's record so far (`idfon_media::health::CallRecord`), read
/// without stopping the sampler — what `/health-check` shows mid-call. Empty
/// when no call is being sampled, or the call stopped (its sampler waits for
/// a republish or the close). Same shape as [`media_health_last_report`].
#[ffi_export]
pub fn media_health_live_report() -> char_p::Box {
    let sampling = lock(&CALL).as_ref().map(|sampler| sampler.call);
    let media = sampling
        .and_then(crate::media::lookup)
        .filter(|media| !media.record_folded());
    let seen = media.as_deref().map(Seen::of);
    let call = lock(&CALL);
    match call
        .as_ref()
        .filter(|call| media.as_ref().is_some_and(|media| media.id == call.call))
        .zip(seen)
    {
        Some((call, seen)) => serde_json::to_string(&build_record(call, seen))
            .unwrap_or_default()
            .try_into()
            .unwrap(),
        None => String::new().try_into().unwrap(),
    }
}

/// Call `call`'s record JSON (`idfon_media::health::CallRecord`), taken (and
/// cleared) so one record ships exactly once: the one its stop or close
/// folded, or a newer call's attach folded early. Empty when it has none, or
/// it was taken. Read it after `media_live_stop(call)` or
/// `media_call_close(call)`.
#[ffi_export]
pub fn media_health_call_report(call: u64) -> char_p::Box {
    lock(&REPORTS).remove(&call).unwrap_or_default().try_into().unwrap()
}

/// The record of the call that stopped or closed last
/// ([`media_health_call_report`] of that call): read right after a hang-up's
/// `media_live_stop` or `media_call_close`, it is that call's, and never an
/// earlier call's left unread. Taken (and cleared) so one record ships
/// exactly once. Empty when that call has none.
#[ffi_export]
pub fn media_health_last_report() -> char_p::Box {
    media_health_call_report(LAST_ENDED.load(Ordering::Relaxed))
}

/// One probe request: sample for `probe_ms` and answer with one `Leg`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Probe {
    probe_ms: u64,
}

#[derive(Debug)]
pub(crate) struct HealthProtocol;

impl ProtocolHandler for HealthProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        static PROBES: Semaphore = Semaphore::const_new(PROBES_AT_ONCE);
        // Before it takes a turn: anyone who knows the endpoint id may dial
        // while a call runs, and neither the call's quality nor the far
        // end's turn is theirs.
        let remote = connection.remote_id();
        if !owner_call().is_some_and(|call| call.peers().contains(&remote)) {
            connection.close(1u8.into(), b"not in this call");
            return Ok(());
        }
        answer_probe(connection, &PROBES, PROBE_WAIT).await
    }
}

/// Probes answered at once; more are closed.
const PROBES_AT_ONCE: usize = 4;

/// How long a probe may take to say what it wants, and to take its answer.
const PROBE_WAIT: Duration = Duration::from_secs(10);

async fn answer_probe(connection: Connection, turns: &Semaphore, wait: Duration) -> Result<(), AcceptError> {
    let Ok(_turn) = turns.try_acquire() else {
        connection.close(1u8.into(), b"health busy");
        return Ok(());
    };
    let asked = tokio::time::timeout(wait, async {
        let (send, mut recv) = connection.accept_bi().await.map_err(AcceptError::from_err)?;
        let request = recv.read_to_end(4_096).await.map_err(AcceptError::from_err)?;
        Ok::<_, AcceptError>((send, request))
    });
    let (mut send, request) = asked.await.map_err(AcceptError::from_err)??;
    let probe: Probe = serde_json::from_slice(&request).map_err(AcceptError::from_err)?;
    let leg = sample_leg(Duration::from_millis(probe.probe_ms.clamp(1, 60_000))).await;
    let json = serde_json::to_vec(&leg).map_err(AcceptError::from_err)?;
    tokio::time::timeout(wait, send.write_all(&json))
        .await
        .map_err(AcceptError::from_err)?
        .map_err(AcceptError::from_err)?;
    send.finish().map_err(AcceptError::from_err)?;
    // Until the asker has it and hangs up: dropping the connection closes it,
    // and takes back an answer still on its way.
    let _ = tokio::time::timeout(wait, connection.closed()).await;
    Ok(())
}

/// The mic gaps the send pumps sent, and the mic audio their queues trimmed,
/// since `at_start` ([`crate::media::mic_counts`]).
fn set_mic_gaps(leg: &mut Leg, at_start: crate::media::MicCounts) {
    let now = crate::media::mic_counts();
    leg.audio_mic_gaps = now.gaps.saturating_sub(at_start.gaps);
    leg.audio_mic_gap_ms = now.gap_us.saturating_sub(at_start.gap_us) / 1_000;
    leg.audio_mic_trims = now.trims.saturating_sub(at_start.trims);
    leg.audio_mic_trim_ms = now.trim_us.saturating_sub(at_start.trim_us) / 1_000;
    leg.audio_pump_late_wakes = now.late_wakes.saturating_sub(at_start.late_wakes);
    leg.audio_pump_late_ms = now.late_us.saturating_sub(at_start.late_us) / 1_000;
}

/// Sample this endpoint's downlink over `window`, the responder half.
async fn sample_leg(window: Duration) -> Leg {
    let Some(signals) = current_signals() else {
        return Leg::default();
    };
    // The video is the call health follows, as the signals are.
    let media = owner_call();
    let start = Instant::now();
    let underruns_at_start = crate::media::underruns();
    let mic_gaps_at_start = crate::media::mic_counts();
    let video_frames_at_start = frames_of(media.as_deref());
    let audio_at_start = audio_arrival_snapshot();
    let mut samples = Vec::new();
    while start.elapsed() < window {
        tokio::time::sleep(Duration::from_millis(250).min(window)).await;
        samples.push(take_sample(&signals));
    }
    let underruns = crate::media::underruns().saturating_sub(underruns_at_start);
    let video_frames = frames_of(media.as_deref()).saturating_sub(video_frames_at_start);
    let (stalls, missing, starvations) = audio_window_counts(audio_at_start);
    let mut leg = Leg::fold_with_media(&samples, underruns, stalls, missing, video_frames);
    leg.audio_starvations = starvations;
    set_mic_gaps(&mut leg, mic_gaps_at_start);
    (leg.video_rendition, leg.video_frame_age_ms) = media
        .as_deref()
        .map_or((None, None), |media| crate::video::health_view(&media.video));
    leg.window_ms = start.elapsed().as_millis() as u64;
    leg
}

/// Ask the far end for its leg over the health ALPN, on the session endpoint.
pub(crate) async fn fetch_remote_leg(endpoint: Endpoint, addr: EndpointAddr, probe_ms: u64) -> Option<Leg> {
    let connection = endpoint.connect(addr, HEALTH_ALPN).await.ok()?;
    let (mut send, mut recv) = connection.open_bi().await.ok()?;
    let request = serde_json::to_vec(&Probe { probe_ms }).ok()?;
    send.write_all(&request).await.ok()?;
    send.finish().ok()?;
    let json = recv.read_to_end(16_384).await.ok()?;
    serde_json::from_slice(&json).ok()
}

fn session_endpoint() -> Option<Endpoint> {
    ENDPOINT.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
}

/// Run a health check over the live session and report through `cb`.
///
/// `cb` receives JSON (`idfon_media::health::Progress`): `sampling` events
/// while the window runs, then one `done` event carrying the report. The last
/// argument tells them apart (1 = done). Returns 0 when the check started,
/// 1 when no live session is attached.
#[ffi_export]
pub fn media_health_check(
    ctx: *const c_void,
    cb: unsafe extern "C" fn(*const c_void, *const u8, usize, u8),
    duration_ms: u64,
) -> u8 {
    run_check(ctx, cb, duration_ms, None)
}

/// The bi-directional check: like [`media_health_check`], and the far end,
/// named by its `LiveTicket` (what call setup already holds), samples its own
/// downlink over the same window on the health ALPN. The `done` report merges
/// both legs. Returns 0 when started, 1 when no live session is attached, 2
/// when the ticket does not parse.
#[ffi_export]
pub fn media_health_check_ticket(
    ctx: *const c_void,
    cb: unsafe extern "C" fn(*const c_void, *const u8, usize, u8),
    duration_ms: u64,
    peer_ticket: char_p::Ref<'_>,
) -> u8 {
    let Some(endpoint) = session_endpoint() else {
        return 1;
    };
    let Ok(ticket) = peer_ticket.to_str().parse::<iroh_live::BroadcastTicket>() else {
        return 2;
    };
    // A ticket names the peer only; the endpoint already holds the call's
    // connection to it, so the dial finds its addresses there.
    run_check(
        ctx,
        cb,
        duration_ms,
        Some((endpoint, EndpointAddr::from(ticket.peer()))),
    )
}

fn run_check(
    ctx: *const c_void,
    cb: unsafe extern "C" fn(*const c_void, *const u8, usize, u8),
    duration_ms: u64,
    remote: Option<(Endpoint, EndpointAddr)>,
) -> u8 {
    let Some(signals) = current_signals() else {
        return 1;
    };
    let ctx = ctx as usize;
    let duration = Duration::from_millis(duration_ms.clamp(1, 60_000));
    std::thread::spawn(move || {
        let emit = |progress: &Progress| {
            if let Ok(json) = serde_json::to_vec(progress) {
                let done = u8::from(matches!(progress, Progress::Done { .. }));
                // SAFETY: the shell owns the context and must keep it valid
                // for the duration of the check (documented contract).
                unsafe { cb(ctx as *const c_void, json.as_ptr(), json.len(), done) };
            }
        };
        // The far leg samples its own window on request; ask first, on the
        // shared runtime, so both windows run concurrently.
        let remote_leg = remote.map(|(endpoint, addr)| {
            crate::util::TOKIO_EXECUTOR.spawn(fetch_remote_leg(endpoint, addr, duration.as_millis() as u64))
        });
        // The video is the call health follows, as the signals are.
        let media = owner_call();
        let start = Instant::now();
        let underruns_at_start = crate::media::underruns();
        let mic_gaps_at_start = crate::media::mic_counts();
        let video_frames_at_start = frames_of(media.as_deref());
        let audio_at_start = audio_arrival_snapshot();
        let mut samples = Vec::new();
        while start.elapsed() < duration {
            std::thread::sleep(Duration::from_millis(250).min(duration));
            samples.push(take_sample(&signals));
            emit(&Progress::Sampling {
                elapsed_ms: start.elapsed().as_millis() as u64,
                total_ms: duration_ms,
            });
        }
        let underruns = crate::media::underruns().saturating_sub(underruns_at_start);
        let video_frames = frames_of(media.as_deref()).saturating_sub(video_frames_at_start);
        let (stalls, missing, starvations) = audio_window_counts(audio_at_start);
        let mut local = Leg::fold_with_media(&samples, underruns, stalls, missing, video_frames);
        local.audio_starvations = starvations;
        set_mic_gaps(&mut local, mic_gaps_at_start);
        (local.video_rendition, local.video_frame_age_ms) = media
            .as_deref()
            .map_or((None, None), |media| crate::video::health_view(&media.video));
        local.window_ms = start.elapsed().as_millis() as u64;
        let context = Context {
            video_on: media.as_ref().is_some_and(|media| crate::media::sends_video(media.id)),
            stereo: CHANNELS.load(Ordering::Relaxed) > 1,
        };
        let report = match remote_leg.map(crate::util::tokio_executor) {
            Some(Ok(Some(remote))) => Report::merged(local, remote, context),
            _ => Report::one_sided(local, context),
        };
        emit(&Progress::Done {
            report: Box::new(report),
        });
    });
    0
}

/// The call the running record is of, if one runs.
#[cfg(test)]
pub(crate) fn sampling_call() -> Option<u64> {
    lock(&CALL).as_ref().map(|sampler| sampler.call)
}

/// Whether anything is attached: a connection, an endpoint or signals.
#[cfg(test)]
pub(crate) fn attached() -> bool {
    lock(&CONN).is_some() || lock(&ENDPOINT).is_some() || lock(&SIGNALS).is_some() || lock(&VIDEO_SIGNALS).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handler whose probes have `turns` and `PATIENCE` of their own.
    #[derive(Debug)]
    struct Probes(Semaphore);

    const PATIENCE: Duration = Duration::from_secs(1);

    impl ProtocolHandler for Probes {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            answer_probe(connection, &self.0, PATIENCE).await
        }
    }

    /// A probe that never asked was waited on for as long as it stayed; now
    /// it is closed, more than a few at once are refused, and the next one is
    /// answered after.
    #[tokio::test(flavor = "multi_thread")]
    async fn probes_that_never_ask_are_closed() {
        idfon_core::relay::test_without_relay();
        let bind = || async { idfon_core::relay::endpoint_builder().unwrap().bind().await.unwrap() };
        let (phone, stranger, far) = (bind().await, bind().await, bind().await);
        let probes = Arc::new(Probes(Semaphore::new(2)));
        let _router = iroh::protocol::Router::builder(phone.clone())
            .accept(HEALTH_ALPN, probes.clone())
            .spawn();
        let mut silent = Vec::new();
        for _ in 0..2 {
            silent.push(stranger.connect(phone.addr(), HEALTH_ALPN).await.unwrap());
        }
        while probes.0.available_permits() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let soon = PATIENCE / 2;
        let refused = stranger.connect(phone.addr(), HEALTH_ALPN).await.unwrap();
        tokio::time::timeout(soon, refused.closed()).await.expect("refused");
        for connection in silent {
            tokio::time::timeout(PATIENCE * 3, connection.closed())
                .await
                .expect("closed");
        }
        for _ in 0..10 {
            assert!(fetch_remote_leg(far.clone(), phone.addr(), 1).await.is_some());
        }
        for endpoint in [phone, stranger, far] {
            endpoint.close().await;
        }
    }

    /// The counts already leave out the spurious losses ([`path_loss`]); the
    /// rate reads them over a window, starts over on a new path, and stays
    /// at zero while too few packets went out.
    #[test]
    fn path_loss_is_read_over_a_window_and_starts_over_on_a_new_path() {
        use iroh::endpoint::PathId;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let path = (1, PathId::ZERO);
        let mut loss = PathLoss::default();
        assert_eq!(loss.read(at(0), path, 0, 0), 0.0, "no window yet");
        assert_eq!(loss.read(at(1_000), path, 500, 5), 0.0, "no window yet");
        // 2 s in: 10 of 1,000 lost.
        assert_eq!(loss.read(at(2_000), path, 1_000, 10), 0.01);
        // The window moves on: 1,000 to 2,000 sent, 10 to 10 lost.
        assert_eq!(loss.read(at(4_000), path, 2_000, 10), 0.0);
        // A loss taken back (acknowledged after all) brings the count down.
        assert_eq!(loss.read(at(6_000), path, 3_000, 8), 0.0);
        // Too few packets for a rate.
        assert_eq!(loss.read(at(8_000), path, 3_010, 18), 0.0);
        // A new path starts over, whatever its counts.
        let moved = (2, PathId::ZERO);
        assert_eq!(loss.read(at(8_500), moved, 100, 50), 0.0);
        assert_eq!(loss.read(at(10_500), moved, 600, 55), 0.01);
    }

    /// After a redial the video leg's subscription is gone; the record must
    /// follow the audio leg's fresh signals, not repeat the video leg's last.
    #[test]
    fn signals_follow_the_audio_leg_once_the_video_subscription_ends() {
        let sample = |rtt_ms| NetworkSignals {
            rtt: Duration::from_millis(rtt_ms),
            ..NetworkSignals::default()
        };
        let (video_tx, video) = watch::channel(sample(9));
        let (_audio_tx, audio) = watch::channel(sample(15));
        let picked = pick_signals(Some(video.clone()), Some(audio.clone())).expect("signals");
        assert_eq!(picked.borrow().rtt, Duration::from_millis(9), "a live video leg wins");
        drop(video_tx);
        let picked = pick_signals(Some(video.clone()), Some(audio)).expect("signals");
        assert_eq!(
            picked.borrow().rtt,
            Duration::from_millis(15),
            "a dead video leg yields"
        );
        let picked = pick_signals(Some(video), None).expect("signals");
        assert_eq!(
            picked.borrow().rtt,
            Duration::from_millis(9),
            "with nothing else, the last value"
        );
    }

    #[test]
    fn badges_name_the_key_exchange_and_received_codecs() {
        let video = Context {
            video_on: true,
            stereo: true,
        };
        assert_eq!(
            badges(true, Some("liquid"), Some("hev1.1.6.L93.B0"), video),
            ["PQC", "HEVC", "Liquid", "Stereo"]
        );
        let audio_only = Context {
            video_on: false,
            stereo: false,
        };
        assert_eq!(badges(false, Some("opus"), Some("avc1.64001f"), audio_only), ["Opus"]);
        assert_eq!(badges(false, Some("pcm"), Some("vp8"), video), ["Stereo"]);
        assert!(badges(false, None, None, audio_only).is_empty());
    }

    /// Ten hours at the sampler's 2 Hz: the timeline stays bounded, spans
    /// the whole call and keeps an even spacing.
    #[test]
    fn a_long_call_keeps_a_bounded_even_timeline() {
        let (mut timeline, mut stride) = (Vec::new(), 1u64);
        let ticks = 10 * 3_600 * 2;
        for tick in 1..=ticks {
            if tick % stride != 0 {
                continue;
            }
            timeline.push(NetPoint {
                t_ms: tick * 500,
                rtt_ms: 0,
                min_rtt_ms: 0,
                loss_pct: 0.0,
                goodput_kbps: None,
                delivery_bps: None,
                relay: false,
            });
            thin(&mut timeline, &mut stride);
        }
        assert!(
            timeline.len() <= TIMELINE_KEEP && timeline.len() > TIMELINE_KEEP / 2,
            "{}",
            timeline.len()
        );
        assert!(timeline[0].t_ms <= 64_000, "starts near the call's start");
        assert!(timeline.last().unwrap().t_ms > (ticks - stride) * 500, "ends near now");
        let gaps: Vec<u64> = timeline.windows(2).map(|w| w[1].t_ms - w[0].t_ms).collect();
        let (min, max) = (gaps.iter().min().unwrap(), gaps.iter().max().unwrap());
        assert!(max <= &(2 * min), "even spacing: {min}..{max} ms");
    }
}
