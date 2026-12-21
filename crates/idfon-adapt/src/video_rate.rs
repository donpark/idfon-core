//! Outgoing video rate: follow what the path to the one viewer carries with
//! the bitrate of the stream itself (idfon-core docs/media-adaptation.md §C12).
//! iroh-c-ffi's `video_rate` drives it from the call's session and publisher.
//!
//! The viewer's [`SlideUp`](crate::video_rung::SlideUp) picks the rung (the picture
//! size); this picks the bitrate the rung encodes at, between
//! [`FLOOR_BPS`] and the rung's configured rate. A rung switch starts with a
//! keyframe, a burst several frames long that waits ahead of the call's audio
//! at the bottleneck: on a 500 kbps link every climb (2026-12-03) ran the
//! audio dry within 0.2-1.5 s. A retune changes the bitrate from the next
//! frame without one, so the rate can move in small steps, as FaceTime's
//! does, and an idle rung opens at the rate the path is carrying rather than
//! at its configured rate, so a climb starts small too.
//!
//! The signal is the queue the call's own media builds on the path, plus
//! loss. The viewer measures it ([`crate::forward_delay`]: how late every
//! video frame arrives beyond the fastest recent delivery) and reports it back; the
//! driver passes the report as [`Link::forward`]. A report that says the
//! viewer's path just changed ([`Link::settling`]) is no queue signal either
//! way: its baseline starts at the new path's delivery, queue and all, so
//! the rate neither climbs nor drops on the queue until it settles (loss
//! still drops it). Without a fresh report (a
//! peer that sends none, or none yet) the queue is the session's smoothed
//! round trip less the smallest one on the current path (the link sampler
//! starts that minimum over on a path change). The round trip misleads in a
//! two-way call: it carries the other side's uplink queue, and on a link that
//! delivers in batches it misses most of this side's (docs/media-adaptation.md
//! item 17), so in the harness one side's video went to the floor in every
//! call while the other's queue stood at 35-75 ms unseen.
//! A delivery-rate estimate cannot steer it: on a call's bursty,
//! application-limited media the window over the round trip read 100 Mbps
//! to 1 Tbps on a 500 kbps link, and BBR3's own `max_bw` read 100 Mbps, or
//! swung between 0.2 and 7 Mbps from one 2 s sample to the next.
//!
//! - A queue of [`OVERUSE`] or more drops the target to [`BACKOFF`] of
//!   itself, and a queue of [`SEVERE`] or more to [`SEVERE_BACKOFF`], at most
//!   once per [`DROP_GAP`], so the queue the last drop left can drain first.
//!   A link that lets bursts through (a token bucket, like a cellular
//!   policer) shows no queue until the bucket runs dry, and then a long one:
//!   on such a link (2026-12-03) the target climbed to 1.7 Mbps unseen, the
//!   queue reached 350 ms, and 15% steps took 5 s to come back down while the
//!   audio ran dry.
//! - Loss is counted over spans of [`LOSS_SPAN`] that do not overlap, so
//!   each lost packet counts once. A span that lost [`LOSSY`] or more drops
//!   the target by half the share it lost (WebRTC's loss rule): 20% lost, a
//!   10% drop. Until 2026-12-04 loss was read over the link sampler's 2 s
//!   window every tick, and every read of it dropped the target 15%: on a
//!   real LAN call one Wi-Fi burst of under half a second dropped it three
//!   times, 450 to 276 kbps, while the viewer saw no queue.
//! - A queue under [`UNDERUSE`], [`HOLD`] after the last drop, climbs
//!   [`CLIMB`] a second, and [`CLIMB_NEAR`] a second near the rate the link
//!   last pushed back at with a queue. A drop on loss alone does not mark
//!   that rate: a Wi-Fi burst says nothing about what the path carries, and
//!   marking it held the climb back at 2% a second, 184 to 241 kbps in 12 s
//!   on that call.
//! - In between, the target holds.
//! - In the simulator only ([`Tuning::floor_share`], off in calls): the
//!   climb threshold rises by the queue's floor, the reading that a quarter
//!   of the last [`FLOOR_SPAN`] stayed at or under ([`FLOOR_SHARE`]), by at
//!   most [`OVERUSE`] less [`UNDERUSE`], so a delay that stands whatever the
//!   rate does no longer holds the climb. Two real calls from a phone on
//!   cellular (2026-12-11, 2026-12-12) read 10-30 ms on nearly every tick, a
//!   level that did not move as the video went from 205 to 262 kbps, and
//!   with the climb threshold at 10 ms the video crept up 0.3-0.5% a second,
//!   from 326 to 394 kbps, while the other direction reached 2 Mbps. In the
//!   lab the floor let the video climb past such a delay (1.2 Mbps on 6 of 6
//!   sides, against 2 of 6), but on a capped link with the same delay audio
//!   starved 41% more: the hold the delay caused had kept the rate off that
//!   link's queue (docs/media-adaptation.md item 24). Off until real calls'
//!   records (`video_rate`) say which case the phones meet. Each source keeps
//!   its own readings (a report gap must not discard the viewer's), and a
//!   new path starts them over; the drops never move.
//! - While a rung encodes, the target never exceeds [`SENT_CAP`] times what
//!   that rung actually sends, so it says what the path has carried, not
//!   what it never tried: a rung capped below the target (the lowest) or a
//!   still picture would otherwise let it climb on no evidence, and the next
//!   rung up would open there, as a climb at its configured rate did. On a
//!   rung configured at or over [`SENT_CAP_FLOOR`] the cap never goes under
//!   it: a call starts there on no evidence anyway. Under that (the lowest
//!   rung, 200 kbps) the cap never goes under [`LOW_CAP_FLOOR`] times the
//!   rung's rate, just past where the viewer climbs off it
//!   ([`crate::slide_down::ROOM`]), not 450 kbps, or the top rung would open
//!   there whatever the link carried while the viewer watched the lowest.
//!   With the plain cap, a phone's lowest rung (VideoToolbox sends 55-70% of
//!   it) held the rate around the climb's threshold, and viewers stayed on
//!   it until hang-up (2026-12-17). Until 2026-12-13 it went down to the floor, and on
//!   phones, where VideoToolbox sends about half its target at low rates,
//!   twice what was sent was the target itself: on a real call from a phone
//!   on cellular 118 climbs that should have compounded to 6.6× moved the
//!   rate 2.8×, from 100 to 280 kbps in a minute ([`RateStats::climb_capped`]
//!   now counts such climbs).
//! - A climb returns at once to the highest target the rung sent enough for
//!   since the last drop, on the same rung and path, if it did so within
//!   [`CARRIED_SPAN`] ([`RateStats::returned`]); the cap still bounds it, so
//!   the target follows what the encoder sends back up, at most doubling
//!   with each [`SENT_SPAN`]. A still or dark picture sends less for a
//!   while, and the cap pulls the target down with it: on a real call
//!   (2026-12-13) camera flips took a phone's target from 2 Mbps to 846 kbps
//!   in 2.4 s with no queue, a dark picture from the back camera then to
//!   461 kbps, and the 8%-a-second climb took 50 s to get back (the flips'
//!   gaps in the frames no longer count: iroh-c-ffi's driver resets the
//!   sent average). Holding the target over the cap instead, as libwebrtc
//!   does while its encoder sends less, cost audio in the lab: on capped
//!   links the encoder sent the held rate again at once when the picture
//!   moved, and the viewer starved twice as long (docs/media-adaptation.md
//!   item 29).
//! - While no video goes out ([`Link::idle`]: the camera off, or stopped by
//!   iOS while its user is in another app) the target holds where it was:
//!   no drop and no climb. The path then carries none of our video, so its
//!   queue and loss say nothing about our rate, and the round trip read in
//!   place of the viewer's report carries the other side's queue. Until
//!   2026-12-13 the drops ran anyway: on a real call from a phone on
//!   cellular, round-trip spikes took the target to the floor during the 94
//!   s her camera was off, and on the other phone during the 14 s its user
//!   spent sharing a screenshot, so each camera came on at 100 kbps (a
//!   smeared 720p picture) and climbed 1-2% a second from there. The cost:
//!   a camera that comes back on a link that got worse meanwhile opens above
//!   it, until the first drops take it down.
//!
//! WARNING: Regression Zone. The thresholds set what calls look and sound
//! like on a weak link. Before and after changing one, run the checks listed
//! in crate::video_rung (`scripts/video-pair.sh` direct and capped) and
//! compare audio first; for the sent cap and [`CARRIED_SPAN`], the
//! simulator with `still:on` and the lab's capped cells with `--still 15:5`
//! and `--gaps 10:500` too (the lab's footage never stands still or stops
//! otherwise). Then the lab's checks against the base build
//! (`scripts/patchbay/video-call.sh check OUT --arm base=… --arm new=…
//! --seeds 3`): they run every cell, the wander cells included, and fail on
//! a broken contract (the record's counts, the viewer's report, the
//! encoder following a retune, drops draining, the climb on `wifi`) or on
//! audio starving more than the base build on any cell; the climb on
//! `lte-wander` is shown as a known gap. For the loss rule, run the lab's
//! fade cells paired (`--cond wifi-fades|slow-3g-fades|weak-4g-fades
//! --fade-seed N`, both builds on each seed, docs/media-adaptation.md item
//! 21): unpaired, two runs of the same build differed by up to 25% in audio
//! starved.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::link::LinkSample;

/// How often the driver reads the viewer's link (the link sampler refreshes
/// it every 200 ms).
pub const TICK: Duration = Duration::from_millis(200);
/// A queue this long or longer drops the target.
const OVERUSE: Duration = Duration::from_millis(30);
/// A queue shorter than this lets the target climb.
const UNDERUSE: Duration = Duration::from_millis(10);
/// A loss rate this high or higher over one [`LOSS_SPAN`] drops the target.
const LOSSY: f64 = 0.10;
/// The span loss is counted over. Spans do not overlap, so each lost packet
/// counts once. Not 1 s: on the lab's weak-4g link (2% random loss in runs
/// of 8 packets, no congestion) 1 s spans crossed [`LOSSY`] half again as
/// often as the old 2 s window did.
const LOSS_SPAN: Duration = Duration::from_secs(2);
/// The fewest packets a span needs for a loss rate; one with fewer runs on.
const LOSS_MIN_PACKETS: u64 = 20;
/// A drop takes the target to this fraction of itself.
const BACKOFF: f64 = 0.85;
/// A queue this long or longer drops the target harder.
const SEVERE: Duration = Duration::from_millis(100);
/// The fraction a [`SEVERE`] queue drops the target to.
const SEVERE_BACKOFF: f64 = 0.6;
/// The shortest gap between drops: the smoothed round trip takes a few
/// samples to show what a drop did.
const DROP_GAP: Duration = Duration::from_millis(600);
/// No climb for this long after a drop.
const HOLD: Duration = Duration::from_secs(1);
/// The climb, as a fraction of the target per second.
const CLIMB: f64 = 0.08;
/// The climb per second within [`NEAR`] of the rate the link last pushed back at.
const CLIMB_NEAR: f64 = 0.02;
/// How close to the rate of the last push-back counts as near it.
const NEAR: f64 = 0.9;
/// How far back the queue's floor is read.
const FLOOR_SPAN: Duration = Duration::from_secs(10);
/// The floor is the reading this share of the span stayed at or under. Not
/// the smallest: one lucky reading would undo it.
pub const FLOOR_SHARE: f64 = 0.25;
/// The fewest readings that make a floor (five seconds of ticks): a queue
/// that has just risen holds the climb for that long at least.
const FLOOR_MIN_READINGS: usize = 25;
/// The target stays at or under this multiple of what the encoding rung sends.
const SENT_CAP: f64 = 2.0;
/// The least [`SENT_CAP`] caps the target at, on a rung configured this high
/// or higher ([`Link::rung_bps`]): where a call starts.
const SENT_CAP_FLOOR: f64 = FIRST_START_BPS as f64;
/// The least [`SENT_CAP`] caps the target at on a rung configured under
/// [`SENT_CAP_FLOOR`], as a multiple of that rung's rate: the viewer's climb
/// threshold ([`crate::slide_down::ROOM`]) and a margin past [`HYSTERESIS`],
/// so a rate the link does not push back sits where the viewer climbs.
const LOW_CAP_FLOOR: f64 = crate::slide_down::ROOM * 1.1;
/// How long a climb may return to the highest target the encoding rung
/// sent enough to justify, from the last time it did: long enough for a few
/// camera flips or a still moment, short enough that the path has likely
/// not changed.
const CARRIED_SPAN: Duration = Duration::from_secs(30);
/// The span the encoding rung's rate is averaged over, and the least it must
/// have encoded before its rate caps the target (its first second carries
/// its keyframe).
pub const SENT_SPAN: Duration = Duration::from_secs(2);
/// A move smaller than this fraction of the applied rate is not applied,
/// unless it reaches the floor or the ceiling or is a drop.
const HYSTERESIS: f64 = 0.05;
/// The audio's share of what the path carries, for [`Tuning::delivered_backoff`].
const AUDIO_BPS: f64 = 50_000.0;
/// What an encoder sends of its target, roughly (VideoToolbox, 2026-12-03).
const ENCODER_YIELD: f64 = 0.65;
/// The least a rung is retuned to.
pub const FLOOR_BPS: u64 = 100_000;
/// No video frame out for this long reads as the camera off ([`Link::idle`]):
/// a camera sends 15-30 frames a second, and a rung switch has the next
/// encoder going well within it.
pub const VIDEO_IDLE: Duration = Duration::from_secs(1);

/// The thresholds, as one value the simulator can vary. `Default` is what
/// calls run (the constants above).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    pub overuse: Duration,
    pub severe: Duration,
    pub backoff: f64,
    pub severe_backoff: f64,
    pub drop_gap: Duration,
    pub climb: f64,
    pub climb_near: f64,
    /// The climb per second before the link has pushed back at all.
    pub climb_free: f64,
    pub sent_cap: f64,
    /// When set, a drop also goes no higher than this fraction of what the
    /// encoding rung sent: the encoder sends well under its target, so a cut
    /// of the target alone can leave the stream above the link.
    pub sent_backoff: Option<f64>,
    /// Which round trip the queue is read from.
    pub signal: QueueSignal,
    /// When set, a drop also goes no higher than this fraction of what the
    /// path delivered (acknowledged) while the queue stood, less the audio.
    pub delivered_backoff: Option<f64>,
    /// When set, the overuse threshold is at least this multiple of the
    /// round-trip variation, so jitter alone does not read as a queue.
    pub jitter_scaled: Option<f64>,
    /// When set, the climb threshold rises by the queue's floor: the reading
    /// this share of the last [`FLOOR_SPAN`] stayed at or under
    /// ([`FLOOR_SHARE`] is the one tried). `None`, the fixed threshold, is
    /// what calls run.
    pub floor_share: Option<f64>,
}

/// Which round trip, less the path's minimum, counts as the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueSignal {
    /// The smoothed round trip (what calls read).
    Smoothed,
    /// The larger of the smoothed and the latest round trip.
    Latest,
    /// The smallest round trip since the last sample: jitter moves it
    /// little, a standing queue moves it all.
    RecentMin,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            overuse: OVERUSE,
            severe: SEVERE,
            backoff: BACKOFF,
            severe_backoff: SEVERE_BACKOFF,
            drop_gap: DROP_GAP,
            climb: CLIMB,
            climb_near: CLIMB_NEAR,
            climb_free: CLIMB,
            sent_cap: SENT_CAP,
            sent_backoff: None,
            signal: QueueSignal::Smoothed,
            delivered_backoff: None,
            jitter_scaled: None,
            floor_share: None,
        }
    }
}

/// What one sample of the viewer's link says.
#[derive(Debug, Clone, Copy, Default)]
pub struct Link {
    pub rtt: Option<Duration>,
    /// The latest round trip, unsmoothed (not measured in calls yet).
    pub latest_rtt: Option<Duration>,
    /// The smallest round trip since the last sample (not measured in calls
    /// yet).
    pub recent_min_rtt: Option<Duration>,
    /// What the peer acknowledged over the last sample period, in bits per
    /// second (not measured in calls yet).
    pub acked: Option<u64>,
    /// The round-trip variation (not measured in calls yet).
    pub rtt_var: Option<Duration>,
    pub min_rtt: Option<Duration>,
    /// The packets sent on the media's path, a running count, less MTU
    /// probes.
    pub sent_packets: u64,
    /// The packets lost on that path, a running count, less MTU probes and
    /// less losses later acknowledged (reordering, not loss).
    pub lost_packets: u64,
    /// A new value is a new path, whose counts start over.
    pub path_generation: u64,
    /// What the encoding rung sent, in bits per second, over [`SENT_SPAN`];
    /// `None` while no rung encodes or one has just started.
    pub video: Option<u64>,
    /// The encoding rung's configured rate, which its encoder never sends
    /// over whatever the target; `None` when unknown.
    pub rung_bps: Option<u64>,
    /// No video frame went out for [`VIDEO_IDLE`] or more: the camera is off
    /// or stopped, or not on yet. The target holds.
    pub idle: bool,
    /// The standing queue the viewer last reported on the path to it
    /// ([`crate::forward_delay::Report::queue`]); `None` without a fresh
    /// report. Read in place of the round trip when set.
    pub forward: Option<Duration>,
    /// The viewer's fresh report says its path changed lately
    /// ([`crate::forward_delay::Report::settling`]): no queue reading, from
    /// it or the round trip, and the rate holds (loss still drops it).
    pub settling: bool,
}

impl From<&LinkSample> for Link {
    fn from(sample: &LinkSample) -> Self {
        Self {
            rtt: sample.rtt,
            latest_rtt: sample.latest_rtt,
            recent_min_rtt: sample.recent_min_rtt,
            acked: sample.acked,
            rtt_var: sample.rtt_var,
            min_rtt: sample.min_rtt,
            // The driver reads the counts off the path itself.
            sent_packets: 0,
            lost_packets: 0,
            path_generation: sample.path_generation,
            video: None,
            rung_bps: None,
            idle: false,
            forward: None,
            settling: false,
        }
    }
}

/// A new target for the encoder, and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub bps: u64,
    pub reason: &'static str,
    pub queue: Duration,
    /// The queue's floor at the time, which the climb threshold rose by.
    pub floor: Duration,
    pub loss: f64,
}

/// What a controller did, tick by tick: why the target moved or held. A call
/// record carries it, so a call whose video stayed low says which rule held
/// it (2026-12-12: the logs had only the changes, and the hold had to be
/// found by ruling the other rules out).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateStats {
    /// Every sample; the counts below add up to it.
    pub ticks: u32,
    /// Climbed: the queue under the climb threshold.
    pub climbed: u32,
    /// Of those, climbs only the floor allowed (the queue at or over
    /// [`UNDERUSE`]).
    pub climbed_over_floor: u32,
    /// Of those, climbs [`SENT_CAP`] stopped short of the step.
    pub climb_capped: u32,
    /// Of those, climbs past the step, back toward the highest target the
    /// rung sent enough for within [`CARRIED_SPAN`] (a still picture or a
    /// camera flip had pulled it down).
    pub returned: u32,
    /// Held: the queue between the climb threshold and [`OVERUSE`].
    pub held_queue: u32,
    /// Held: within [`HOLD`] of a drop, or a drop within its gap.
    pub held_drop: u32,
    /// Held: the viewer's path changed lately and its baseline settles
    /// ([`Link::settling`]).
    pub held_settling: u32,
    /// Held: no video going out ([`Link::idle`]), or no rung's rate yet (one
    /// just started).
    pub no_video: u32,
    /// Pulled down to [`SENT_CAP`] times what the rung sent.
    pub capped: u32,
    pub dropped_queue: u32,
    pub dropped_loss: u32,
    /// The queue readings by band: under 10, 10-20, 20-30, 30-100 and
    /// 100 ms or more.
    pub queue_bands: [u32; 5],
    /// The highest floor, in milliseconds.
    pub floor_max_ms: u32,
    /// Readings from the viewer's report; the rest came from the round trip
    /// (no fresh report) or from nothing.
    pub viewer_readings: u32,
}

impl RateStats {
    /// `other` added in: a later stretch of the call, or another controller.
    pub fn add(&mut self, other: &Self) {
        self.ticks += other.ticks;
        self.climbed += other.climbed;
        self.climbed_over_floor += other.climbed_over_floor;
        self.climb_capped += other.climb_capped;
        self.returned += other.returned;
        self.held_queue += other.held_queue;
        self.held_drop += other.held_drop;
        self.held_settling += other.held_settling;
        self.no_video += other.no_video;
        self.capped += other.capped;
        self.dropped_queue += other.dropped_queue;
        self.dropped_loss += other.dropped_loss;
        for (band, more) in self.queue_bands.iter_mut().zip(other.queue_bands) {
            *band += more;
        }
        self.floor_max_ms = self.floor_max_ms.max(other.floor_max_ms);
        self.viewer_readings += other.viewer_readings;
    }

    fn reading(&mut self, queue: Duration, floor: Duration, source: Option<Source>) {
        self.ticks += 1;
        if source == Some(Source::Viewer) {
            self.viewer_readings += 1;
        }
        let band = match queue.as_millis() {
            0..10 => 0,
            10..20 => 1,
            20..30 => 2,
            30..100 => 3,
            _ => 4,
        };
        self.queue_bands[band] += 1;
        self.floor_max_ms = self.floor_max_ms.max(floor.as_millis() as u32);
    }
}

/// Where a queue reading came from. Each keeps its own readings for the
/// floor: the round trip carries the other side's queue as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Viewer,
    RoundTrip,
}

/// The target bitrate for one viewer's link. See the module docs.
#[derive(Debug)]
pub struct RateControl {
    floor: f64,
    ceiling: f64,
    target: f64,
    /// The target last reported, which the encoder runs at.
    applied: u64,
    last: Option<Instant>,
    dropped_at: Option<Instant>,
    /// The target the last drop on a queue came from: where the link
    /// pushed back.
    pushed_back: Option<f64>,
    /// The highest target the encoding rung sent enough to justify since
    /// the last drop, and when it last did ([`CARRIED_SPAN`]).
    carried: Option<Carried>,
    /// Where the loss span under way started.
    span: Option<LossSpan>,
    /// The share of packets the last finished span lost.
    loss: f64,
    /// The queue readings over [`FLOOR_SPAN`], oldest first, per
    /// [`Source`]: the viewer's, then the round trip's.
    readings: [VecDeque<(Instant, Duration)>; 2],
    /// The path the readings were taken on.
    readings_path: u64,
    /// The queue's floor as of the last sample.
    queue_floor: Duration,
    stats: RateStats,
    tuning: Tuning,
}

/// A target the encoding rung sent enough to justify (no more than
/// [`SENT_CAP`] times what it sent): when, and on which rung and path.
#[derive(Debug, Clone, Copy)]
struct Carried {
    bps: f64,
    at: Instant,
    rung_bps: Option<u64>,
    path_generation: u64,
}

/// The start of a loss span: when, the running counts then, and their path.
#[derive(Debug, Clone, Copy)]
struct LossSpan {
    at: Instant,
    sent: u64,
    lost: u64,
    path_generation: u64,
}

impl LossSpan {
    fn at(now: Instant, link: &Link) -> Self {
        Self {
            at: now,
            sent: link.sent_packets,
            lost: link.lost_packets,
            path_generation: link.path_generation,
        }
    }
}

impl RateControl {
    pub fn new(start: u64, floor: u64, ceiling: u64) -> Self {
        let (floor, ceiling) = (floor as f64, (ceiling as f64).max(floor as f64));
        let target = (start as f64).clamp(floor, ceiling);
        Self {
            floor,
            ceiling,
            target,
            applied: target.round() as u64,
            last: None,
            dropped_at: None,
            pushed_back: None,
            carried: None,
            span: None,
            loss: 0.0,
            readings: [VecDeque::new(), VecDeque::new()],
            readings_path: 0,
            queue_floor: Duration::ZERO,
            stats: RateStats::default(),
            tuning: Tuning::default(),
        }
    }

    /// What this controller did since it started, or since [`Self::take_stats`].
    pub fn stats(&self) -> RateStats {
        self.stats
    }

    /// What this controller did since it started, or since the last take; the
    /// counts start over.
    pub fn take_stats(&mut self) -> RateStats {
        std::mem::take(&mut self.stats)
    }

    /// The same controller with other thresholds (the simulator's).
    pub fn with_tuning(mut self, tuning: Tuning) -> Self {
        self.tuning = tuning;
        self
    }

    /// The rate the encoder runs at.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Fold one sample in, returning a new target when the encoder should move.
    pub fn sample(&mut self, now: Instant, link: Link) -> Option<Change> {
        let elapsed = self.last.map(|last| now.saturating_duration_since(last));
        self.last = Some(now);
        let t = self.tuning;
        let (queue, source) = match (link.forward, link.rtt, link.min_rtt) {
            // A new baseline on the viewer's path: no reading.
            _ if link.settling => (Duration::ZERO, None),
            (Some(forward), _, _) => (forward, Some(Source::Viewer)),
            (None, Some(rtt), Some(min)) => {
                let read = match t.signal {
                    QueueSignal::Smoothed => rtt,
                    QueueSignal::Latest => rtt.max(link.latest_rtt.unwrap_or(rtt)),
                    QueueSignal::RecentMin => link.recent_min_rtt.unwrap_or(rtt),
                };
                (read.saturating_sub(min), Some(Source::RoundTrip))
            }
            _ => (Duration::ZERO, None),
        };
        self.queue_floor = self.floor_after(now, queue, source, link.path_generation);
        self.stats.reading(queue, self.queue_floor, source);
        let lossy = self.span_loss(now, &link).filter(|loss| *loss >= LOSSY);
        let loss = self.loss;
        // No video on the path: nothing it reads is about our rate.
        if link.idle {
            self.stats.no_video += 1;
            return None;
        }
        let since_drop = self.dropped_at.map(|at| now.saturating_duration_since(at));
        // A threshold, raised to `share` of the scaled round-trip variation.
        let jittered = |threshold: Duration, share: f64| match (t.jitter_scaled, link.rtt_var) {
            (Some(k), Some(var)) => threshold.max(var.mul_f64(k * share)),
            _ => threshold,
        };
        let overuse = jittered(t.overuse, 1.0);
        let queued = queue >= overuse;
        if queued || lossy.is_some() {
            if since_drop.is_some_and(|since| since < t.drop_gap) {
                self.stats.held_drop += 1;
                return None;
            }
            let backoff = if queue >= t.severe {
                t.severe_backoff
            } else if queued {
                t.backoff
            } else {
                1.0
            };
            // Half the share lost, once per span.
            let backoff = backoff.min(lossy.map_or(1.0, |loss| 1.0 - loss / 2.0));
            // The path pushed back: no return past the drop.
            self.carried = None;
            let reason = if queued {
                self.pushed_back = Some(self.target);
                self.stats.dropped_queue += 1;
                "queue"
            } else {
                self.stats.dropped_loss += 1;
                "loss"
            };
            let mut target = self.target * backoff;
            if let (Some(fraction), Some(video)) = (t.sent_backoff, link.video) {
                target = target.min(video as f64 * fraction);
            }
            if let (Some(fraction), Some(acked)) = (t.delivered_backoff, link.acked) {
                // The encoder sends about 70% of its target.
                let video = (acked as f64 * fraction - AUDIO_BPS).max(0.0);
                target = target.min(video / ENCODER_YIELD);
            }
            self.target = target.max(self.floor);
            self.dropped_at = Some(now);
            return self.report(reason, queue, loss, true);
        }
        // Only an encoding rung's rate is evidence for a climb, and it caps
        // the target either way.
        let Some(video) = link.video else {
            self.stats.no_video += 1;
            return None;
        };
        let cap = self.sent_cap(video, link.rung_bps);
        // The highest target the rung sent enough for, on this rung and path,
        // within the span: where a climb returns to.
        let carried = self
            .carried
            .filter(|carried| {
                carried.rung_bps == link.rung_bps
                    && carried.path_generation == link.path_generation
                    && now.saturating_duration_since(carried.at) < CARRIED_SPAN
            })
            .map(|carried| carried.bps);
        if self.target <= cap && carried.is_none_or(|bps| self.target >= bps) {
            self.carried = Some(Carried {
                bps: self.target,
                at: now,
                rung_bps: link.rung_bps,
                path_generation: link.path_generation,
            });
        }
        if self.target > cap {
            self.target = cap;
            self.stats.capped += 1;
            return self.report("sent", queue, loss, false);
        }
        if since_drop.is_some_and(|since| since < HOLD) {
            self.stats.held_drop += 1;
            return None;
        }
        // No queue reading says there is headroom.
        if link.settling {
            self.stats.held_settling += 1;
            return None;
        }
        // The floor lifts the climb threshold, never to the drop's.
        let underuse = jittered(UNDERUSE, 0.5);
        let climb_under = (underuse + self.queue_floor).min(overuse);
        if queue >= climb_under {
            self.stats.held_queue += 1;
            return None;
        }
        // The first sample has no span to climb over.
        let elapsed = elapsed.unwrap_or_default();
        self.stats.climbed += 1;
        if queue >= underuse {
            self.stats.climbed_over_floor += 1;
        }
        let near = self
            .pushed_back
            .is_some_and(|edge| self.target >= edge * NEAR && self.target <= edge / NEAR);
        let climb = match self.pushed_back {
            None => t.climb_free,
            Some(_) if near => t.climb_near,
            Some(_) => t.climb,
        };
        let step = self.target * (1.0 + climb * elapsed.as_secs_f64());
        // Back to where the rung last sent enough for, as far as the cap
        // lets it: no slower climb to a rate the path just carried.
        let grown = carried.map_or(step, |bps| step.max(bps));
        if grown > cap && cap < self.ceiling {
            self.stats.climb_capped += 1;
        }
        let target = grown.min(cap).min(self.ceiling);
        if target > step.min(self.ceiling) {
            self.stats.returned += 1;
        }
        self.target = target;
        let reason = if target > step { "return" } else { "clear" };
        self.report(reason, queue, loss, false)
    }

    /// [`SENT_CAP`] times `video`, what the encoding rung sent, but not under
    /// the cap's floor: [`SENT_CAP_FLOOR`] only for a rung that can send it.
    /// What the lowest sends says nothing of the path above its configured
    /// rate, and the top rung would open on no evidence; it gets
    /// [`LOW_CAP_FLOOR`] times its rate, so the viewer can climb off it.
    fn sent_cap(&self, video: u64, rung_bps: Option<u64>) -> f64 {
        let floor = match rung_bps {
            Some(rung) if (rung as f64) < SENT_CAP_FLOOR => self.floor.max(rung as f64 * LOW_CAP_FLOOR),
            _ => self.floor.max(SENT_CAP_FLOOR),
        };
        (video as f64 * self.tuning.sent_cap).max(floor)
    }

    /// The queue's floor once `queue` is read on path `path`: the reading
    /// [`Tuning::floor_share`] of the last [`FLOOR_SPAN`] on that path stayed
    /// at or under, from `source`, no more than [`OVERUSE`] less [`UNDERUSE`];
    /// zero with the share unset or under [`FLOOR_MIN_READINGS`] readings.
    fn floor_after(&mut self, now: Instant, queue: Duration, source: Option<Source>, path: u64) -> Duration {
        let Some(share) = self.tuning.floor_share else {
            return Duration::ZERO;
        };
        if self.readings_path != path {
            self.readings_path = path;
            self.readings.iter_mut().for_each(VecDeque::clear);
        }
        let Some(source) = source else {
            return self.queue_floor;
        };
        let readings = &mut self.readings[source as usize];
        readings.push_back((now, queue));
        while readings
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > FLOOR_SPAN)
        {
            readings.pop_front();
        }
        if readings.len() < FLOOR_MIN_READINGS {
            return Duration::ZERO;
        }
        let mut sorted: Vec<Duration> = readings.iter().map(|(_, queue)| *queue).collect();
        sorted.sort_unstable();
        let at = ((sorted.len() - 1) as f64 * share.clamp(0.0, 1.0)).floor() as usize;
        sorted[at].min(self.tuning.overuse.saturating_sub(UNDERUSE))
    }

    /// The share of packets lost over the span that `link` closes, if it
    /// closes one: [`LOSS_SPAN`] long, with [`LOSS_MIN_PACKETS`] sent. A new
    /// path, or a sent count that went back, starts a new span. The lost
    /// count may go back: a loss acknowledged after all comes off it.
    fn span_loss(&mut self, now: Instant, link: &Link) -> Option<f64> {
        let next = LossSpan::at(now, link);
        let Some(span) = self.span else {
            self.span = Some(next);
            return None;
        };
        if span.path_generation != link.path_generation || link.sent_packets < span.sent {
            self.span = Some(next);
            return None;
        }
        let sent = link.sent_packets - span.sent;
        if now.saturating_duration_since(span.at) < LOSS_SPAN || sent < LOSS_MIN_PACKETS {
            return None;
        }
        self.span = Some(next);
        self.loss = (link.lost_packets.saturating_sub(span.lost) as f64 / sent as f64).min(1.0);
        Some(self.loss)
    }

    fn report(&mut self, reason: &'static str, queue: Duration, loss: f64, drop: bool) -> Option<Change> {
        let bps = self.target.round() as u64;
        if bps == self.applied {
            return None;
        }
        let bound = bps == self.floor.round() as u64 || bps == self.ceiling.round() as u64;
        let moved = (bps as f64 - self.applied as f64).abs();
        if !drop && !bound && moved < HYSTERESIS * self.applied as f64 {
            return None;
        }
        self.applied = bps;
        Some(Change {
            bps,
            reason,
            queue,
            floor: self.queue_floor,
            loss,
        })
    }
}

/// Where a call starts with no settled rate kept for the contact on that
/// network, and the least any call starts at ([`start_from`]): under the
/// medium rung's 700 kbps. A 1:1 viewer opens the top rung (720p) at this
/// rate, and 700 kbps flooded a 500 kbps link's first seconds
/// (docs/media-adaptation.md item 19). The climb is 8% a second, so a fast
/// link reaches 700 kbps in about 6 s. VideoToolbox sends 50-70% of its
/// target here, so 720p gets about 225-315 kbps, around the 250 kbps where
/// HEVC 720p starts to look better than 480p.
pub const FIRST_START_BPS: u64 = 450_000;
/// The most any call starts at ([`start_from`]), whatever the last one
/// settled at: a call kept on one Wi-Fi may be the start of a call from
/// another, or to a viewer on cellular, and a start too high costs the
/// audio. LiveKit seeds its start the same way, capped at 1 Mbps (its
/// Android SDK, PR 973: lower starts left video blurry for 5-15 s, higher
/// ones choppy for 30 s on constrained links). From here the climb reaches
/// 2 Mbps in about 9 s.
pub const START_CEILING_BPS: u64 = 1_000_000;

/// One sample of the rate a second at most.
const MEMORY_EVERY: Duration = Duration::from_secs(1);
/// The span of the call the settled rate comes from.
const MEMORY_SPAN: Duration = Duration::from_secs(60);
/// The last seconds before the call ends are left out: a call often ends as
/// its link goes (walking out of the Wi-Fi), and the next call should not
/// start there.
const MEMORY_TAIL: Duration = Duration::from_secs(5);
/// Fewer samples than this is too short a call to say where it settled.
const MEMORY_MIN: usize = 10;
/// The next call with the same contact on the same network starts this much
/// under the rate the last one settled at: too high costs the audio, which
/// cannot be taken back, too low only a few seconds of a softer picture.
const START_SHARE: f64 = 0.8;

/// Where a call's rate settled, for the next call with the same contact on
/// the same network to start from ([`start_from`]).
#[derive(Debug, Default)]
pub struct RateMemory {
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl RateMemory {
    pub const fn new() -> Self {
        Self {
            samples: std::collections::VecDeque::new(),
        }
    }

    /// The rate was `bps` at `now`.
    pub fn record(&mut self, now: Instant, bps: u64) {
        if self
            .samples
            .back()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) < MEMORY_EVERY)
        {
            return;
        }
        self.samples.push_back((now, bps));
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > MEMORY_SPAN + MEMORY_TAIL)
        {
            self.samples.pop_front();
        }
    }

    /// The median rate over the last [`MEMORY_SPAN`] before `now`, less its
    /// last [`MEMORY_TAIL`]; `None` for a call too short to say.
    pub fn settled(&self, now: Instant) -> Option<u64> {
        let mut rates: Vec<u64> = self
            .samples
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) >= MEMORY_TAIL)
            .map(|(_, bps)| *bps)
            .collect();
        if rates.len() < MEMORY_MIN {
            return None;
        }
        rates.sort_unstable();
        Some(rates[rates.len() / 2])
    }
}

/// Where a call starts when the last one with the same contact on the same
/// network settled at `settled` (`None`: none kept): [`START_SHARE`] under
/// it, but never under [`FIRST_START_BPS`], and never over
/// [`START_CEILING_BPS`] or `ceiling`.
///
/// A kept rate only ever raises the start. Until 2026-12-13 it lowered it
/// too, down to the floor: a call cut to 100 kbps by a bug kept 100 kbps,
/// the next started there on a link that carried far more, climbed to 280
/// kbps in a minute (a cellular uplink's standing delay held the climb), and
/// kept that for the one after. Whatever lowered the last call, the next
/// starts sharp and comes down only if its own link pushes back.
pub fn start_from(settled: Option<u64>, ceiling: u64) -> u64 {
    let kept = settled.map_or(0, |bps| (bps as f64 * START_SHARE) as u64);
    kept.clamp(FIRST_START_BPS, START_CEILING_BPS).min(ceiling)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn link(queue_ms: u64, sent: u64) -> Link {
        Link {
            rtt: Some(MS * (20 + queue_ms as u32)),
            min_rtt: Some(MS * 20),
            video: Some(sent),
            ..Link::default()
        }
    }

    /// Feed `link` every tick for `seconds`, returning the changes.
    fn run(control: &mut RateControl, from: Instant, seconds: f64, link: Link) -> Vec<Change> {
        let ticks = (seconds / TICK.as_secs_f64()).round() as u32;
        (1..=ticks)
            .filter_map(|tick| control.sample(from + TICK * tick, link))
            .collect()
    }

    #[test]
    fn the_start_is_clamped_to_the_band() {
        assert_eq!(RateControl::new(700_000, FLOOR_BPS, 2_000_000).applied(), 700_000);
        assert_eq!(RateControl::new(50_000, FLOOR_BPS, 2_000_000).applied(), FLOOR_BPS);
        assert_eq!(RateControl::new(3_000_000, FLOOR_BPS, 2_000_000).applied(), 2_000_000);
    }

    #[test]
    fn a_queue_drops_the_target_once_per_gap() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        control.sample(t0, link(0, 500_000));
        let change = control
            .sample(t0 + TICK, link(40, 500_000))
            .expect("a queue drops the target");
        assert_eq!(change.bps, 595_000, "85% of the target");
        assert_eq!(change.reason, "queue");
        assert_eq!(control.sample(t0 + TICK * 2, link(40, 500_000)), None, "inside the gap");
        let again = control
            .sample(t0 + TICK + DROP_GAP, link(40, 500_000))
            .expect("past the gap");
        assert_eq!(again.bps, 505_750);
    }

    #[test]
    fn the_viewers_report_outranks_the_round_trip() {
        let t0 = Instant::now();
        let forward = |queue_ms: u64, rtt_queue_ms: u64| Link {
            forward: Some(MS * queue_ms as u32),
            ..link(rtt_queue_ms, 500_000)
        };
        // The round trip carries the other side's queue; the viewer saw none.
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        control.sample(t0, forward(2, 50));
        let change = control
            .sample(t0 + Duration::from_secs(2), forward(2, 50))
            .expect("a clear forward path climbs");
        assert_eq!(change.reason, "clear");
        // The viewer saw this side's queue; the round trip missed it.
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        control.sample(t0, forward(0, 0));
        let change = control
            .sample(t0 + TICK, forward(45, 0))
            .expect("the forward queue drops the target");
        assert_eq!((change.reason, change.queue), ("queue", MS * 45));
    }

    /// While the viewer's path settles, its report is no signal either way:
    /// no climb on its missing queue, no drop on the round trip's; loss still
    /// drops the rate. A path that flaps holds the rate until it holds.
    #[test]
    fn a_settling_viewer_path_holds_the_rate() {
        let t0 = Instant::now();
        let settling = |rtt_queue_ms: u64| Link {
            forward: None,
            settling: true,
            ..link(rtt_queue_ms, 500_000)
        };
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // Ten seconds of flapping: a clear reading would climb, a queued one
        // drop; neither moves the rate.
        for tick in 0..50 {
            let rtt_queue_ms = if tick % 2 == 0 { 0 } else { 120 };
            assert_eq!(
                control.sample(t0 + TICK * tick, settling(rtt_queue_ms)),
                None,
                "tick {tick}"
            );
        }
        assert_eq!(control.applied(), 700_000);
        let stats = control.stats();
        assert_eq!((stats.held_settling, stats.ticks), (50, 50), "{stats:?}");
        assert_eq!(stats.viewer_readings, 0);
        // Settled, the report steers again.
        let change = control
            .sample(
                t0 + TICK * 60,
                Link {
                    forward: Some(MS * 2),
                    ..link(0, 500_000)
                },
            )
            .expect("a clear settled path climbs");
        assert_eq!(change.reason, "clear");
        // Loss still drops the rate while the path settles.
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let changes = run_lossy(&mut control, t0, 3.0, settling(0), |_| 4);
        assert!(changes.iter().any(|change| change.reason == "loss"), "{changes:?}");
    }

    #[test]
    fn a_severe_queue_drops_the_target_harder() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        assert_eq!(
            control.sample(t0, link(150, 900_000)).map(|change| change.bps),
            Some(600_000)
        );
    }

    /// Feeds `link` every tick for `seconds` with 100 packets sent a second,
    /// `lost(tick)` of each tick's 20 lost; returns the changes.
    fn run_lossy(
        control: &mut RateControl,
        from: Instant,
        seconds: f64,
        link: Link,
        lost: impl Fn(u32) -> u64,
    ) -> Vec<Change> {
        let ticks = (seconds / TICK.as_secs_f64()).round() as u32;
        let mut counts = (0, 0);
        (1..=ticks)
            .filter_map(|tick| {
                counts = (counts.0 + 20, counts.1 + lost(tick));
                let link = Link {
                    sent_packets: counts.0,
                    lost_packets: counts.1,
                    ..link
                };
                control.sample(from + TICK * tick, link)
            })
            .collect()
    }

    #[test]
    fn loss_drops_the_target_by_half_the_share_lost() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // 4 of every 20 lost: 20%, a 10% drop every span. (A middling
        // queue: neither a climb nor a drop of its own.)
        let drops = run_lossy(&mut control, t0, 4.2, link(20, 700_000), |_| 4);
        let drops: Vec<_> = drops.iter().map(|change| (change.reason, change.bps)).collect();
        assert_eq!(drops, [("loss", 630_000), ("loss", 567_000)]);
    }

    /// A burst counts once, however many ticks it spans: the real LAN call
    /// (2026-12-04) dropped three times for one burst of under half a second.
    #[test]
    fn a_loss_burst_drops_the_target_once() {
        let t0 = Instant::now();
        let mut control = RateControl::new(450_000, FLOOR_BPS, 2_000_000);
        // Two ticks lose 16 and 14 of their 20; the span of 200 lost 15%.
        let burst = |tick: u32| match tick {
            2 => 16,
            3 => 14,
            _ => 0,
        };
        let changes = run_lossy(&mut control, t0, 3.0, link(20, 450_000), burst);
        let drops: Vec<_> = changes.iter().filter(|change| change.reason == "loss").collect();
        assert_eq!(drops.len(), 1, "{changes:?}");
        assert_eq!(drops[0].bps, 416_250);
    }

    /// A drop on loss alone leaves the climb at its full pace: a burst says
    /// nothing about what the path carries.
    #[test]
    fn after_a_drop_on_loss_the_climb_is_not_slowed() {
        let t0 = Instant::now();
        let mut control = RateControl::new(450_000, FLOOR_BPS, 2_000_000);
        let burst = |tick: u32| if tick == 3 { 20 } else { 0 };
        run_lossy(&mut control, t0, 2.2, link(20, 900_000), burst);
        assert_eq!(control.applied(), 427_500);
        // Past the hold, 8% a second, not the 2% near a push-back.
        run_lossy(&mut control, t0 + TICK * 11, 3.0, link(0, 900_000), |_| 0);
        assert!(control.applied() > 480_000, "{}", control.applied());
    }

    /// A new path's counts start a new span: no loss is read across paths.
    #[test]
    fn a_new_path_starts_a_new_loss_span() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        run_lossy(&mut control, t0, 0.6, link(20, 700_000), |_| 0);
        // The new path's counts start at zero with losses already in them.
        let moved = Link {
            path_generation: 1,
            sent_packets: 20,
            lost_packets: 10,
            ..link(20, 700_000)
        };
        assert_eq!(control.sample(t0 + TICK * 4, moved), None);
        let later = Link {
            path_generation: 1,
            sent_packets: 220,
            lost_packets: 10,
            ..link(20, 700_000)
        };
        assert_eq!(control.sample(t0 + TICK * 14, later), None);
        assert_eq!(control.applied(), 700_000);
    }

    #[test]
    fn drops_stop_at_the_floor() {
        let t0 = Instant::now();
        let mut control = RateControl::new(120_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 10.0, link(100, 120_000));
        assert_eq!(control.applied(), FLOOR_BPS);
    }

    #[test]
    fn a_clear_link_climbs_about_eight_percent_a_second() {
        let t0 = Instant::now();
        let mut control = RateControl::new(500_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 5.0, link(0, 10_000_000));
        // 8%/s compounded per 200 ms tick over 5 s: 500k * 1.016^25.
        let expected = 500_000.0 * 1.016_f64.powi(25);
        let applied = control.applied() as f64;
        assert!(
            applied <= expected && applied > expected * (1.0 - HYSTERESIS),
            "{applied}"
        );
    }

    #[test]
    fn a_climb_stops_at_twice_what_was_sent_and_at_the_ceiling() {
        let t0 = Instant::now();
        let mut control = RateControl::new(300_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 30.0, link(0, 300_000));
        // Twice what the session sent, less a last step under the hysteresis:
        // the cap follows a send rate that jitters, so it is not a bound.
        let applied = control.applied();
        assert!((570_000..=600_000).contains(&applied), "{applied}");

        // Sending little, it still climbs to where a call starts.
        let mut control = RateControl::new(300_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 30.0, link(0, 100_000));
        let applied = control.applied();
        assert!((428_000..=450_000).contains(&applied), "{applied}");

        let mut control = RateControl::new(1_500_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 30.0, link(0, 10_000_000));
        assert_eq!(control.applied(), 2_000_000, "the ceiling");
    }

    #[test]
    fn a_rung_sending_little_caps_the_target_at_twice_its_rate() {
        let t0 = Instant::now();
        let lowest = |sent| Link {
            rung_bps: Some(200_000),
            ..link(0, sent)
        };
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // The lowest rung, capped at 200 kbps, sends 150: the next rung up
        // opens at 300, not 700.
        let change = control
            .sample(t0, lowest(150_000))
            .expect("the cap pulls the target down");
        assert_eq!((change.bps, change.reason), (300_000, "sent"));

        // The top rung sending 150 (a still picture) pulls it down only to
        // where a call starts.
        let top = Link {
            rung_bps: Some(2_000_000),
            ..link(0, 150_000)
        };
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let change = control.sample(t0, top).expect("the cap pulls the target down");
        assert_eq!((change.bps, change.reason), (FIRST_START_BPS, "sent"));
    }

    /// A phone's lowest rung sends 55-70% of its 200 kbps. Twice that sat
    /// around the 250 kbps the viewer climbs off it at, so viewers stayed on
    /// it until hang-up (2026-12-17). On a clean link the rate now holds past
    /// the climb's threshold; a queue still takes it under.
    #[test]
    fn the_lowest_rung_holds_the_rate_past_the_viewers_climb() {
        let t0 = Instant::now();
        let lowest = |sent| Link {
            rung_bps: Some(200_000),
            ..link(0, sent)
        };
        let threshold = (crate::slide_down::ROOM * 200_000.0) as u64;
        let mut control = RateControl::new(FIRST_START_BPS, FLOOR_BPS, 2_000_000);
        let mut at = t0;
        for _ in 0..150 {
            // The encoder runs at the target, capped at the rung's rate.
            let sent = control.applied().min(200_000) * 55 / 100;
            control.sample(at, lowest(sent));
            at += TICK;
            if at.duration_since(t0) > Duration::from_secs(2) {
                // The hysteresis may hold the applied rate a little under
                // the target, never under the threshold.
                assert!(control.applied() > threshold, "{}", control.applied());
            }
        }
        // A queue still drops it under the threshold.
        let change = control
            .sample(
                at,
                Link {
                    rung_bps: Some(200_000),
                    ..link(130, 110_000)
                },
            )
            .expect("a queue drops it");
        assert!(change.bps < threshold, "{change:?}");
    }

    /// VideoToolbox sends about half its target at low rates: with the cap at
    /// twice what was sent, the cap was the target, and climbs went nowhere
    /// (2026-12-13).
    #[test]
    fn an_encoder_sending_half_its_target_holds_where_a_call_starts() {
        let t0 = Instant::now();
        let mut control = RateControl::new(FIRST_START_BPS, FLOOR_BPS, 2_000_000);
        let mut at = t0;
        for _ in 0..150 {
            let sent = control.applied() / 2;
            control.sample(at, link(0, sent));
            at += TICK;
        }
        // At 450k the cap holds it (twice 225k sent); a climb needs the
        // encoder to send more than half.
        assert_eq!(control.applied(), FIRST_START_BPS);
        let stats = control.take_stats();
        // All but the first, which has no span to climb over.
        assert_eq!(stats.climb_capped, stats.climbed - 1, "{stats:?}");
        for _ in 0..150 {
            let sent = control.applied() * 6 / 10;
            control.sample(at, link(0, sent));
            at += TICK;
        }
        assert!(control.applied() > 1_000_000, "{}", control.applied());
        assert_eq!(control.stats().climb_capped, 0);
    }

    /// Feeds `link(sent)` every tick for `seconds`, where `sent` is `share`
    /// of the target applied (an encoder's yield; the meter's lag left out).
    fn run_sending(control: &mut RateControl, from: Instant, seconds: f64, share: f64, link: impl Fn(u64) -> Link) {
        let ticks = (seconds / TICK.as_secs_f64()).round() as u32;
        for tick in 1..=ticks {
            let sent = (control.applied() as f64 * share) as u64;
            control.sample(from + TICK * tick, link(sent));
        }
    }

    /// A real call (2026-12-13): camera flips took a phone's target from 2
    /// Mbps to 846 kbps in 2 s and on to 461 kbps, with no queue, and the
    /// climb took 50 s to get back. Now it returns as fast as the encoder
    /// sends more.
    #[test]
    fn after_a_still_picture_the_climb_returns_to_what_the_rung_sent_enough_for() {
        let t0 = Instant::now();
        let top = |sent| Link {
            rung_bps: Some(2_000_000),
            ..link(0, sent)
        };
        let mut control = RateControl::new(2_000_000, FLOOR_BPS, 2_000_000);
        run_sending(&mut control, t0, 5.0, 0.7, top);
        assert_eq!(control.applied(), 2_000_000);
        // The camera flips: the rung sends a tenth of what it did, and the
        // cap pulls the target down with it, as before.
        let still = t0 + Duration::from_secs(5);
        run(&mut control, still, 5.0, top(200_000));
        assert_eq!(control.applied(), 450_000);
        // Moving again, sending 70% of its target: back at 2 Mbps within a
        // few steps of the cap, not 20 s of 8% a second.
        let moving = still + Duration::from_secs(5);
        run_sending(&mut control, moving, 3.0, 0.7, top);
        assert_eq!(control.applied(), 2_000_000);
        assert!(control.stats().returned > 0, "{:?}", control.stats());
    }

    /// The climb returns only to a rate the rung sent enough for within the
    /// span, on the same rung and path, with no drop since.
    #[test]
    fn the_return_needs_a_recent_rate_on_the_same_rung_and_path_and_no_drop() {
        let t0 = Instant::now();
        let on = |rung_bps, path_generation| {
            move |sent| Link {
                rung_bps: Some(rung_bps),
                path_generation,
                ..link(0, sent)
            }
        };
        // Pulled down from 2 Mbps for `still`, a queue drop after it if
        // `queue`, then moving under `moving`: the rate 3 s later.
        let back = |still: Duration, moving: &dyn Fn(u64) -> Link, queue: bool| {
            let mut control = RateControl::new(2_000_000, FLOOR_BPS, 2_000_000);
            run_sending(&mut control, t0, 3.0, 0.7, on(2_000_000, 0));
            let at = t0 + Duration::from_secs(3);
            run(&mut control, at, still.as_secs_f64(), on(2_000_000, 0)(200_000));
            let mut at = at + still;
            if queue {
                let queued = Link {
                    forward: Some(MS * 40),
                    ..on(2_000_000, 0)(200_000)
                };
                control.sample(at + TICK, queued).expect("a queue drops it");
                at += HOLD + TICK;
            }
            run_sending(&mut control, at, 3.0, 0.7, moving);
            control.applied()
        };
        let quick = Duration::from_secs(5);
        assert_eq!(back(quick, &on(2_000_000, 0), false), 2_000_000, "returns");
        // 8% a second from 450k or less for 3 s: under 600k.
        let slow = 600_000;
        let late = back(quick + CARRIED_SPAN, &on(2_000_000, 0), false);
        assert!(late < slow, "too long ago: {late}");
        let other = back(quick, &on(700_000, 0), false);
        assert!(other < slow, "another rung: {other}");
        let moved = back(quick, &on(2_000_000, 1), false);
        assert!(moved < slow, "a new path: {moved}");
        let dropped = back(quick, &on(2_000_000, 0), true);
        assert!(dropped < slow, "a drop since: {dropped}");
    }

    #[test]
    fn with_no_rate_from_a_rung_the_target_holds() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // A rung has just started: nothing says yet what the path carries.
        let starting = Link {
            video: None,
            ..link(0, 0)
        };
        assert!(run(&mut control, t0, 10.0, starting).is_empty());
        assert_eq!(control.applied(), 700_000);
        // A queue still drops it: video goes out, and its keyframe may be
        // what queued. Audio comes first.
        let queued = Link {
            video: None,
            ..link(40, 0)
        };
        assert_eq!(
            control.sample(t0 + TICK * 60, queued).map(|change| change.bps),
            Some(595_000)
        );
    }

    #[test]
    fn with_no_video_going_out_the_target_holds_through_queues_and_loss() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_500_000, FLOOR_BPS, 2_000_000);
        // The camera is off (2026-12-13): the round trip spikes and a span
        // loses a fifth of its packets, none of them video.
        let mut lost = 0;
        let changes: Vec<_> = (1..=100u32)
            .filter_map(|tick| {
                lost += u64::from(tick % 5 == 0);
                let link = Link {
                    idle: true,
                    video: None,
                    sent_packets: u64::from(tick) * 5,
                    lost_packets: lost * 5,
                    ..link(if tick % 10 < 3 { 150 } else { 0 }, 0)
                };
                control.sample(t0 + TICK * tick, link)
            })
            .collect();
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(control.applied(), 1_500_000, "the camera comes back where it left");
        let stats = control.stats();
        assert_eq!((stats.no_video, stats.ticks), (100, 100), "{stats:?}");
        // Back on, a queue drops it as before.
        let queued = Link {
            video: None,
            ..link(40, 0)
        };
        assert_eq!(
            control.sample(t0 + TICK * 101, queued).map(|change| change.bps),
            Some(1_275_000)
        );
    }

    #[test]
    fn a_middling_queue_and_the_hold_after_a_drop_keep_the_target() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // A clear link, then a queue that has just risen: the floor still
        // reads the clear seconds, so the climb holds.
        run(&mut control, t0, 10.0, link(2, 10_000_000));
        let before = control.applied();
        assert!(
            run(&mut control, t0 + Duration::from_secs(10), 5.0, link(20, 10_000_000)).is_empty(),
            "between the thresholds"
        );
        assert_eq!(control.applied(), before);

        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let dropped = control.sample(t0, link(40, 700_000)).expect("a drop").bps;
        assert_eq!(control.sample(t0 + HOLD - MS, link(0, 10_000_000)), None, "held");
        let climbed = run(&mut control, t0 + HOLD, 3.0, link(0, 10_000_000));
        assert!(
            climbed.last().is_some_and(|change| change.bps > dropped),
            "climbs after the hold"
        );
    }

    /// Feeds the viewer's `readings` (ms) in turn, one a tick, for `seconds`.
    /// A controller with the queue floor on (the simulator's option).
    fn floored(start: u64) -> RateControl {
        RateControl::new(start, FLOOR_BPS, 2_000_000).with_tuning(Tuning {
            floor_share: Some(FLOOR_SHARE),
            ..Tuning::default()
        })
    }

    fn run_readings(control: &mut RateControl, from: Instant, seconds: f64, readings: &[u32]) -> Vec<Change> {
        let ticks = (seconds / TICK.as_secs_f64()).round() as u32;
        (1..=ticks)
            .filter_map(|tick| {
                let queue = readings[tick as usize % readings.len()];
                let link = Link {
                    forward: Some(MS * queue),
                    ..link(0, 10_000_000)
                };
                control.sample(from + TICK * tick, link)
            })
            .collect()
    }

    /// A phone's cellular uplink (2026-12-11, 2026-12-12) read 10-30 ms on
    /// nearly every tick whatever its video sent: the climb went 0.3-0.5% a
    /// second. With the floor (the simulator's option), a level that stands
    /// lets the climb through.
    #[test]
    fn a_queue_that_stands_whatever_the_rate_does_lets_the_climb_through() {
        let t0 = Instant::now();
        let cellular = [12, 18, 25, 15, 28, 22, 11, 19];
        let mut control = floored(400_000);
        run_readings(&mut control, t0, 20.0, &cellular);
        assert!(control.applied() > 700_000, "{}", control.applied());
        let stats = control.stats();
        assert!(stats.climbed_over_floor > 0, "{stats:?}");

        // Without the floor (calls) not one reading is under 10 ms: no climb.
        let mut control = RateControl::new(400_000, FLOOR_BPS, 2_000_000);
        run_readings(&mut control, t0, 20.0, &cellular);
        assert_eq!(control.applied(), 400_000);
        assert_eq!(control.stats().climbed_over_floor, 0);
    }

    /// The floor lifts the climb threshold only: a queue at [`OVERUSE`] drops
    /// the target however high the floor stands, and the floor stops at
    /// [`OVERUSE`] less [`UNDERUSE`].
    #[test]
    fn the_floor_never_lifts_the_drops() {
        let t0 = Instant::now();
        let mut control = floored(1_000_000);
        run_readings(&mut control, t0, 10.0, &[24, 26, 25, 27]);
        let change = control
            .sample(
                t0 + Duration::from_secs(10) + TICK,
                Link {
                    forward: Some(MS * 32),
                    ..link(0, 10_000_000)
                },
            )
            .expect("a queue at overuse drops the target");
        assert_eq!(change.reason, "queue");
        assert_eq!(change.floor, OVERUSE - UNDERUSE, "the floor's cap");
    }

    /// Each source keeps its own readings: a report gap reads the round trip
    /// from scratch, and the viewer's floor is there again when its reports
    /// come back. A new path starts both over.
    #[test]
    fn each_source_keeps_its_floor_and_a_new_path_starts_over() {
        let t0 = Instant::now();
        let mut control = floored(700_000);
        run_readings(&mut control, t0, 10.0, &[20]);
        let viewer = control.applied();
        assert!(viewer > 700_000, "the viewer's standing 20 ms climbs: {viewer}");
        assert_eq!(control.stats().viewer_readings, 50);
        // No fresh report: 15 ms over the smallest round trip holds.
        let gap = t0 + Duration::from_secs(10);
        assert!(run(&mut control, gap, 2.0, link(15, 10_000_000)).is_empty());
        assert_eq!(control.applied(), viewer);
        // The reports are back, and so is the viewer's floor.
        let back = gap + Duration::from_secs(2);
        assert!(!run_readings(&mut control, back, 1.0, &[20]).is_empty());
        // A new path: the same 20 ms holds until that path has a floor.
        let new_path = Link {
            forward: Some(MS * 20),
            path_generation: 1,
            ..link(0, 10_000_000)
        };
        let moved = back + Duration::from_secs(1);
        let held = control.applied();
        assert!(run(&mut control, moved, 4.0, new_path).is_empty());
        assert_eq!(control.applied(), held);
        assert!(!run(&mut control, moved + Duration::from_secs(4), 2.0, new_path).is_empty());
    }

    /// The counts add up to the ticks and say which rule held the target.
    #[test]
    fn the_stats_say_why_the_target_held() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let at = |tick: u32| t0 + TICK * tick;
        control.sample(at(0), link(0, 10_000_000)); // climbs (no span yet)
        control.sample(at(1), link(0, 10_000_000)); // climbs
        control.sample(at(2), link(20, 10_000_000)); // held: middling queue
        control.sample(at(3), link(40, 10_000_000)); // drops on the queue
        control.sample(at(4), link(40, 10_000_000)); // held: inside the drop gap
        control.sample(at(5), link(0, 10_000_000)); // held: inside the hold
        let no_rate = Link {
            video: None,
            ..link(0, 0)
        };
        control.sample(at(11), no_rate); // held: no rung's rate yet
        control.sample(at(12), link(0, 100_000)); // capped where a call starts
        let stats = control.stats();
        assert_eq!(
            (
                stats.climbed,
                stats.held_queue,
                stats.dropped_queue,
                stats.held_drop,
                stats.no_video,
                stats.capped
            ),
            (2, 1, 1, 2, 1, 1),
            "{stats:?}"
        );
        let counted = stats.climbed
            + stats.held_queue
            + stats.held_drop
            + stats.no_video
            + stats.capped
            + stats.dropped_queue
            + stats.dropped_loss;
        assert_eq!(counted, stats.ticks);
        assert_eq!(stats.queue_bands, [5, 0, 1, 2, 0]);
        assert_eq!(stats.viewer_readings, 0, "the round trip only");
        let mut total = RateStats::default();
        total.add(&stats);
        total.add(&stats);
        assert_eq!(total.ticks, 16);
        // Taking them starts the counts over.
        assert_eq!(control.take_stats(), stats);
        assert_eq!(control.stats(), RateStats::default());
    }

    #[test]
    fn near_the_last_push_back_the_climb_slows() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        control.sample(t0, link(40, 1_000_000)).expect("a drop to 850k");
        // From 850k the climb is fast until 900k (90% of the 1 Mbps it was
        // pushed back at), then slow.
        let start = t0 + HOLD;
        run(&mut control, start, 10.0, link(0, 10_000_000));
        let slow = control.applied() as f64;
        assert!(slow < 1_000_000.0 * 1.02_f64.powi(10), "{slow}");
        assert!(slow > 900_000.0, "{slow}");
    }

    #[test]
    fn small_moves_wait_for_the_hysteresis() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        control.sample(t0, link(0, 10_000_000));
        // One tick climbs 1.6%, under the 5% it takes to retune.
        assert_eq!(control.sample(t0 + TICK, link(0, 10_000_000)), None);
        assert_eq!(control.applied(), 1_000_000);
    }

    #[test]
    fn the_settled_rate_is_the_middle_of_the_last_minute_less_its_end() {
        let start = Instant::now();
        let mut memory = RateMemory::default();
        let at = |secs: u64| start + Duration::from_secs(secs);
        for secs in 0..8 {
            memory.record(at(secs), 900_000);
        }
        assert_eq!(memory.settled(at(8)), None, "too short a call");
        // A minute at 600k, a burst at 2M, then the link goes as the call ends.
        for secs in 8..70 {
            memory.record(at(secs), if secs == 40 { 2_000_000 } else { 600_000 });
        }
        for secs in 70..74 {
            memory.record(at(secs), 120_000);
        }
        assert_eq!(memory.settled(at(74)), Some(600_000));
        // Samples come a second apart at most.
        memory.record(at(73) + Duration::from_millis(200), 1);
        assert_eq!(memory.samples.back().map(|(_, bps)| *bps), Some(120_000));
    }

    #[test]
    fn a_call_starts_under_where_the_last_one_settled_but_never_low() {
        assert_eq!(start_from(Some(1_000_000), 2_000_000), 800_000);
        assert_eq!(start_from(Some(5_000_000), 2_000_000), START_CEILING_BPS);
        assert_eq!(start_from(Some(1_500_000), 2_000_000), START_CEILING_BPS);
        assert_eq!(start_from(None, 2_000_000), FIRST_START_BPS);
        // A low call kept (the floor, or a stalled climb) doesn't lower the next.
        assert_eq!(start_from(Some(FLOOR_BPS), 2_000_000), FIRST_START_BPS);
        assert_eq!(start_from(Some(560_000), 2_000_000), FIRST_START_BPS);
        // Under a ceiling below the first start, the ceiling.
        assert_eq!(start_from(Some(1_000_000), 300_000), 300_000);
    }
}
