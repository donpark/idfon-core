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
//! driver passes the report as [`Link::forward`]. Without a fresh report (a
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
//! - A queue of [`OVERUSE`] or more, or loss of [`LOSSY`] or more, drops the
//!   target to [`BACKOFF`] of itself, and a queue of [`SEVERE`] or more to
//!   [`SEVERE_BACKOFF`], at most once per [`DROP_GAP`], so the queue the
//!   last drop left can drain first. A link that lets bursts through (a
//!   token bucket, like a cellular policer) shows no queue until the bucket
//!   runs dry, and then a long one: on such a link (2026-12-03) the target
//!   climbed to 1.7 Mbps unseen, the queue reached 350 ms, and 15% steps took
//!   5 s to come back down while the audio ran dry.
//! - A queue under [`UNDERUSE`], [`HOLD`] after the last drop, climbs
//!   [`CLIMB`] a second, and [`CLIMB_NEAR`] a second near the rate the link
//!   last pushed back at.
//! - In between, the target holds.
//! - While a rung encodes, the target never exceeds [`SENT_CAP`] times what
//!   that rung actually sends, so it says what the path has carried, not
//!   what it never tried: a rung capped below the target (the lowest) or a
//!   still picture would otherwise let it climb on no evidence, and the next
//!   rung up would open there, as a climb at its configured rate did. With
//!   no rung encoding (the camera off) the target holds where it was.
//!
//! WARNING: Regression Zone. The thresholds set what calls look and sound
//! like on a weak link. Before and after changing one, run the checks listed
//! in crate::video_rung (`scripts/video-pair.sh` direct and capped) and
//! compare audio first.

use std::time::{Duration, Instant};

use crate::link::LinkSample;

/// How often the driver reads the viewer's link (the link sampler refreshes
/// it every 200 ms).
pub const TICK: Duration = Duration::from_millis(200);
/// A queue this long or longer drops the target.
const OVERUSE: Duration = Duration::from_millis(30);
/// A queue shorter than this lets the target climb.
const UNDERUSE: Duration = Duration::from_millis(10);
/// A loss rate this high or higher (over the sampler's 2 s) drops the target.
const LOSSY: f64 = 0.10;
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
/// The target stays at or under this multiple of what the encoding rung sends.
const SENT_CAP: f64 = 2.0;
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
    pub loss: Option<f64>,
    /// What the encoding rung sent, in bits per second, over [`SENT_SPAN`];
    /// `None` while no rung encodes or one has just started.
    pub video: Option<u64>,
    /// The standing queue the viewer last reported on the path to it
    /// ([`crate::forward_delay::Report::queue`]); `None` without a fresh
    /// report. Read in place of the round trip when set.
    pub forward: Option<Duration>,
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
            loss: sample.loss,
            video: None,
            forward: None,
        }
    }
}

/// A new target for the encoder, and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub bps: u64,
    pub reason: &'static str,
    pub queue: Duration,
    pub loss: f64,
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
    /// The target the last drop came from: where the link pushed back.
    pushed_back: Option<f64>,
    tuning: Tuning,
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
            tuning: Tuning::default(),
        }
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
        let queue = match (link.forward, link.rtt, link.min_rtt) {
            (Some(forward), _, _) => forward,
            (None, Some(rtt), Some(min)) => {
                let read = match t.signal {
                    QueueSignal::Smoothed => rtt,
                    QueueSignal::Latest => rtt.max(link.latest_rtt.unwrap_or(rtt)),
                    QueueSignal::RecentMin => link.recent_min_rtt.unwrap_or(rtt),
                };
                read.saturating_sub(min)
            }
            _ => Duration::ZERO,
        };
        let loss = link.loss.unwrap_or(0.0);
        let since_drop = self.dropped_at.map(|at| now.saturating_duration_since(at));
        // A threshold, raised to `share` of the scaled round-trip variation.
        let jittered = |threshold: Duration, share: f64| {
            match (t.jitter_scaled, link.rtt_var) {
                (Some(k), Some(var)) => threshold.max(var.mul_f64(k * share)),
                _ => threshold,
            }
        };
        let overuse = if loss >= LOSSY {
            Some("loss")
        } else if queue >= jittered(t.overuse, 1.0) {
            Some("queue")
        } else {
            None
        };
        if let Some(reason) = overuse {
            if since_drop.is_some_and(|since| since < t.drop_gap) {
                return None;
            }
            self.pushed_back = Some(self.target);
            let backoff = if queue >= t.severe {
                t.severe_backoff
            } else {
                t.backoff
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
        let video = link.video?;
        let cap = (video as f64 * t.sent_cap).max(self.floor);
        if self.target > cap {
            self.target = cap;
            return self.report("sent", queue, loss, false);
        }
        if queue >= jittered(UNDERUSE, 0.5) || since_drop.is_some_and(|since| since < HOLD) {
            return None;
        }
        let elapsed = elapsed?;
        let near = self
            .pushed_back
            .is_some_and(|edge| self.target >= edge * NEAR && self.target <= edge / NEAR);
        let climb = match self.pushed_back {
            None => t.climb_free,
            Some(_) if near => t.climb_near,
            Some(_) => t.climb,
        };
        let grown = self.target * (1.0 + climb * elapsed.as_secs_f64());
        self.target = grown.min(cap).min(self.ceiling);
        self.report("clear", queue, loss, false)
    }

    fn report(
        &mut self,
        reason: &'static str,
        queue: Duration,
        loss: f64,
        drop: bool,
    ) -> Option<Change> {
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
            loss,
        })
    }
}

/// Where a call starts with no settled rate kept for the contact on that
/// network: under the medium rung's 700 kbps. A 1:1 viewer opens the top rung
/// at this rate, and 700 kbps flooded a 500 kbps link's first seconds
/// (docs/media-adaptation.md item 19). The climb is 8% a second, so a fast
/// link reaches 700 kbps in about 6 s.
pub const FIRST_START_BPS: u64 = 450_000;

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
        Self { samples: std::collections::VecDeque::new() }
    }

    /// The rate was `bps` at `now`.
    pub fn record(&mut self, now: Instant, bps: u64) {
        if self.samples.back().is_some_and(|(at, _)| now.saturating_duration_since(*at) < MEMORY_EVERY) {
            return;
        }
        self.samples.push_back((now, bps));
        while self.samples.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) > MEMORY_SPAN + MEMORY_TAIL) {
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
/// network settled at `settled`.
pub fn start_from(settled: u64, floor: u64, ceiling: u64) -> u64 {
    ((settled as f64 * START_SHARE) as u64).clamp(floor, ceiling.max(floor))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn link(queue_ms: u64, sent: u64) -> Link {
        Link {
            rtt: Some(MS * (20 + queue_ms as u32)),
            min_rtt: Some(MS * 20),
            loss: Some(0.0),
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
        assert_eq!(
            RateControl::new(700_000, FLOOR_BPS, 2_000_000).applied(),
            700_000
        );
        assert_eq!(
            RateControl::new(50_000, FLOOR_BPS, 2_000_000).applied(),
            FLOOR_BPS
        );
        assert_eq!(
            RateControl::new(3_000_000, FLOOR_BPS, 2_000_000).applied(),
            2_000_000
        );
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
        assert_eq!(
            control.sample(t0 + TICK * 2, link(40, 500_000)),
            None,
            "inside the gap"
        );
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

    #[test]
    fn a_severe_queue_drops_the_target_harder() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        assert_eq!(
            control
                .sample(t0, link(150, 900_000))
                .map(|change| change.bps),
            Some(600_000)
        );
    }

    #[test]
    fn loss_drops_the_target() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let lossy = Link {
            loss: Some(0.15),
            ..link(0, 700_000)
        };
        assert_eq!(
            control.sample(t0, lossy).map(|change| change.reason),
            Some("loss")
        );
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
        run(&mut control, t0, 30.0, link(0, 200_000));
        // Twice what the session sent, less a last step under the hysteresis:
        // the cap follows a send rate that jitters, so it is not a bound.
        let applied = control.applied();
        assert!((380_000..=400_000).contains(&applied), "{applied}");

        let mut control = RateControl::new(1_500_000, FLOOR_BPS, 2_000_000);
        run(&mut control, t0, 30.0, link(0, 10_000_000));
        assert_eq!(control.applied(), 2_000_000, "the ceiling");
    }

    #[test]
    fn a_rung_sending_little_caps_the_target_at_twice_its_rate() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // The lowest rung, capped at 200 kbps, sends 150: the next rung up
        // opens at 300, not 700.
        let change = control
            .sample(t0, link(0, 150_000))
            .expect("the cap pulls the target down");
        assert_eq!((change.bps, change.reason), (300_000, "sent"));
    }

    #[test]
    fn with_no_rung_encoding_the_target_holds() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // The camera is off: nothing encodes, nothing says what the path carries.
        let camera_off = Link {
            video: None,
            ..link(0, 0)
        };
        assert!(run(&mut control, t0, 10.0, camera_off).is_empty());
        assert_eq!(control.applied(), 700_000);
        // A queue still drops it: audio comes first.
        let queued = Link {
            video: None,
            ..link(40, 0)
        };
        assert_eq!(
            control
                .sample(t0 + TICK * 60, queued)
                .map(|change| change.bps),
            Some(595_000)
        );
    }

    #[test]
    fn a_middling_queue_and_the_hold_after_a_drop_keep_the_target() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        assert!(
            run(&mut control, t0, 5.0, link(20, 10_000_000)).is_empty(),
            "between the thresholds"
        );

        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let dropped = control.sample(t0, link(40, 700_000)).expect("a drop").bps;
        assert_eq!(
            control.sample(t0 + HOLD - MS, link(0, 10_000_000)),
            None,
            "held"
        );
        let climbed = run(&mut control, t0 + HOLD, 3.0, link(0, 10_000_000));
        assert!(
            climbed.last().is_some_and(|change| change.bps > dropped),
            "climbs after the hold"
        );
    }

    #[test]
    fn near_the_last_push_back_the_climb_slows() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        control
            .sample(t0, link(40, 1_000_000))
            .expect("a drop to 850k");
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
    fn a_call_starts_under_where_the_last_one_settled() {
        assert_eq!(start_from(600_000, FLOOR_BPS, 2_000_000), 480_000);
        assert_eq!(start_from(110_000, FLOOR_BPS, 2_000_000), FLOOR_BPS);
        assert_eq!(start_from(5_000_000, FLOOR_BPS, 2_000_000), 2_000_000);
    }
}
