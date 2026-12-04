//! Outgoing video rate: follow what the path to the one viewer carries with
//! the bitrate of the stream itself (docs/media-adaptation.md §C12).
//!
//! The viewer's [`SlideUp`](crate::video_abr) picks the rung (the picture
//! size); this picks the bitrate the rung encodes at, between
//! [`FLOOR_BPS`] and the rung's configured rate. A rung switch starts with a
//! keyframe, a burst several frames long that waits ahead of the call's audio
//! at the bottleneck: on a 500 kbps link every climb (2026-12-03) ran the
//! audio dry within 0.2-1.5 s. A retune changes the bitrate from the next
//! frame without one, so the rate can move in small steps, as FaceTime's
//! does, and an idle rung opens at the rate the path is carrying rather than
//! at its configured rate, so a climb starts small too.
//!
//! The signal is the queue the call's own media builds on the path: the
//! session's smoothed round trip less the smallest one on the current path
//! (the link sampler starts that minimum over on a path change), plus loss.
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
//! One viewer only (one peer, over its busiest session: two phones that dial
//! each other at once can keep two). With several viewers every rung keeps
//! its configured rate: each viewer picks its own rung, and one encoding
//! cannot follow two paths.
//!
//! WARNING: Regression Zone. The thresholds set what calls look and sound
//! like on a weak link. Before and after changing one, run the checks listed
//! in crate::video_abr (`scripts/video-pair.sh` direct and capped) and
//! compare audio first.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use iroh::Watcher as _;
use iroh_live::media::NetworkSample;
use moq_net::bandwidth::Rate;

/// How often the driver reads the viewer's link (the link sampler refreshes
/// it every 200 ms).
const TICK: Duration = Duration::from_millis(200);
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
const SENT_SPAN: Duration = Duration::from_secs(2);
/// A move smaller than this fraction of the applied rate is not applied,
/// unless it reaches the floor or the ceiling or is a drop.
const HYSTERESIS: f64 = 0.05;
/// The least a rung is retuned to.
pub(crate) const FLOOR_BPS: u64 = 100_000;

/// What one sample of the viewer's link says.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Link {
    pub rtt: Option<Duration>,
    pub min_rtt: Option<Duration>,
    pub loss: Option<f64>,
    /// What the encoding rung sent, in bits per second, over [`SENT_SPAN`];
    /// `None` while no rung encodes or one has just started.
    pub video: Option<u64>,
}

impl From<&NetworkSample> for Link {
    fn from(sample: &NetworkSample) -> Self {
        Self {
            rtt: sample.rtt,
            min_rtt: sample.min_rtt,
            loss: sample.loss,
            video: None,
        }
    }
}

/// A new target for the encoder, and why.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Change {
    pub bps: u64,
    pub reason: &'static str,
    pub queue: Duration,
    pub loss: f64,
}

/// The target bitrate for one viewer's link. See the module docs.
#[derive(Debug)]
pub(crate) struct RateControl {
    floor: f64,
    ceiling: f64,
    target: f64,
    /// The target last reported, which the encoder runs at.
    applied: u64,
    last: Option<Instant>,
    dropped_at: Option<Instant>,
    /// The target the last drop came from: where the link pushed back.
    pushed_back: Option<f64>,
}

impl RateControl {
    pub(crate) fn new(start: u64, floor: u64, ceiling: u64) -> Self {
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
        }
    }

    /// The rate the encoder runs at.
    pub(crate) fn applied(&self) -> u64 {
        self.applied
    }

    /// Fold one sample in, returning a new target when the encoder should move.
    pub(crate) fn sample(&mut self, now: Instant, link: Link) -> Option<Change> {
        let elapsed = self.last.map(|last| now.saturating_duration_since(last));
        self.last = Some(now);
        let queue = match (link.rtt, link.min_rtt) {
            (Some(rtt), Some(min)) => rtt.saturating_sub(min),
            _ => Duration::ZERO,
        };
        let loss = link.loss.unwrap_or(0.0);
        let since_drop = self.dropped_at.map(|at| now.saturating_duration_since(at));
        let overuse = if loss >= LOSSY {
            Some("loss")
        } else if queue >= OVERUSE {
            Some("queue")
        } else {
            None
        };
        if let Some(reason) = overuse {
            if since_drop.is_some_and(|since| since < DROP_GAP) {
                return None;
            }
            self.pushed_back = Some(self.target);
            let backoff = if queue >= SEVERE { SEVERE_BACKOFF } else { BACKOFF };
            self.target = (self.target * backoff).max(self.floor);
            self.dropped_at = Some(now);
            return self.report(reason, queue, loss, true);
        }
        // Only an encoding rung's rate is evidence for a climb, and it caps
        // the target either way.
        let video = link.video?;
        let cap = (video as f64 * SENT_CAP).max(self.floor);
        if self.target > cap {
            self.target = cap;
            return self.report("sent", queue, loss, false);
        }
        if queue >= UNDERUSE || since_drop.is_some_and(|since| since < HOLD) {
            return None;
        }
        let elapsed = elapsed?;
        let near = self
            .pushed_back
            .is_some_and(|edge| self.target >= edge * NEAR && self.target <= edge / NEAR);
        let climb = if near { CLIMB_NEAR } else { CLIMB };
        let grown = self.target * (1.0 + climb * elapsed.as_secs_f64());
        self.target = grown.min(cap).min(self.ceiling);
        self.report("clear", queue, loss, false)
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
        Some(Change { bps, reason, queue, loss })
    }
}

/// The running drivers, by call.
static DRIVERS: Mutex<Option<HashMap<u64, tokio::task::JoinHandle<()>>>> = Mutex::new(None);

/// Start following call `call`'s viewer with the encoders of `rungs` (name and
/// configured bitrate, lowest first), replacing any driver the call has.
pub(crate) fn start(call: u64, rungs: Vec<(String, u64)>) {
    let task = crate::util::TOKIO_EXECUTOR.spawn(drive(call, rungs));
    let previous = DRIVERS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(call, task);
    if let Some(previous) = previous {
        previous.abort();
    }
}

/// Call `call` stopped publishing: stop its driver.
pub(crate) fn stop(call: u64) {
    let task = DRIVERS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_mut()
        .and_then(|drivers| drivers.remove(&call));
    if let Some(task) = task {
        task.abort();
    }
}

async fn drive(call: u64, rungs: Vec<(String, u64)>) {
    let ceiling = rungs.iter().map(|(_, bps)| *bps).max().unwrap_or(FLOOR_BPS);
    // Where SlideUp starts a direct call: one rung above the lowest.
    let start = rungs.get(1).or(rungs.first()).map_or(ceiling, |(_, bps)| *bps);
    let mut following: Option<(iroh::EndpointId, RateControl)> = None;
    let mut standing_down = None;
    let mut sent = SentMeter::default();
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some((node, broadcast, members)) = crate::media::call_publication(call) else {
            if crate::media::lookup(call).is_none() {
                return;
            }
            continue;
        };
        let mut sessions = node.sessions().get();
        sessions.retain(|session| members.contains(&session.peer()));
        let mut peers: Vec<_> = sessions.iter().map(|session| session.peer()).collect();
        peers.sort();
        peers.dedup();
        let [peer] = peers.as_slice() else {
            if standing_down != Some(peers.len()) {
                standing_down = Some(peers.len());
                tracing::info!(target: "quality", call, viewers = peers.len(), "video rate: configured rates");
                following = None;
                retune(&broadcast, &rungs, None);
            }
            continue;
        };
        standing_down = None;
        if following.as_ref().is_none_or(|(followed, _)| followed != peer) {
            let control = RateControl::new(start, FLOOR_BPS, ceiling);
            tracing::info!(target: "quality", call, bps = control.applied(), "video rate: following the viewer");
            retune(&broadcast, &rungs, Some(control.applied()));
            following = Some((*peer, control));
        }
        let Some((_, control)) = following.as_mut() else { continue };
        // Two phones that dial each other at once can keep a session each
        // way; the media rides the busier.
        let Some(sample) = sessions
            .iter()
            .map(|session| session.sample())
            .max_by_key(|sample| sample.send_rate.unwrap_or(0))
        else {
            continue;
        };
        let now = Instant::now();
        let video = sent.sample(now, &broadcast.stats(), &rungs);
        let link = Link { video, ..Link::from(&sample) };
        let Some(change) = control.sample(now, link) else { continue };
        tracing::info!(
            target: "quality",
            call,
            bps = change.bps,
            reason = change.reason,
            queue_ms = change.queue.as_millis() as u64,
            loss_pct = (change.loss * 100.0).round() as u64,
            sent_kbps = video.map(|bps| bps / 1000),
            "video rate"
        );
        retune(&broadcast, &rungs, Some(change.bps));
    }
}

/// What the encoding rung sends, averaged over [`SENT_SPAN`].
#[derive(Debug, Default)]
struct SentMeter {
    rung: Option<String>,
    /// Per-second rates the publisher reported, newest last.
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl SentMeter {
    /// Fold in the publisher's stats, returning the encoding rung's average
    /// once it has encoded for [`SENT_SPAN`]. Two rungs encode at once only
    /// while a viewer moves between them; the busier counts.
    fn sample(
        &mut self,
        now: Instant,
        stats: &iroh_live::media::PublishStats,
        rungs: &[(String, u64)],
    ) -> Option<u64> {
        let encoding = rungs
            .iter()
            .filter_map(|(name, _)| Some((name, stats.renditions.get(name)?.bitrate?.as_bps())))
            .max_by_key(|(_, bps)| *bps);
        let Some((name, bps)) = encoding else {
            self.rung = None;
            self.samples.clear();
            return None;
        };
        if self.rung.as_ref() != Some(name) {
            self.rung = Some(name.clone());
            self.samples.clear();
        }
        self.samples.push_back((now, bps));
        let first = self.samples.front()?.0;
        if now.saturating_duration_since(first) > SENT_SPAN {
            self.samples.pop_front();
        }
        if now.saturating_duration_since(self.samples.front()?.0) < SENT_SPAN - TICK {
            return None;
        }
        let total: u64 = self.samples.iter().map(|(_, bps)| bps).sum();
        Some(total / self.samples.len() as u64)
    }
}

/// Retune every rung to `target`, capped at its configured rate, or back to
/// its configured rate.
fn retune(broadcast: &iroh_live::media::LocalBroadcast, rungs: &[(String, u64)], target: Option<u64>) {
    for (name, configured) in rungs {
        let bps = target.map_or(*configured, |target| target.min(*configured));
        if let Err(err) = broadcast.set_video_bitrate(name, Rate::from_bps(bps)) {
            tracing::debug!(target: "idfon.media", rung = %name, error = %err, "video retune refused");
        }
    }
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
        }
    }

    /// Feed `link` every tick for `seconds`, returning the changes.
    fn run(control: &mut RateControl, from: Instant, seconds: f64, link: Link) -> Vec<Change> {
        let ticks = (seconds / TICK.as_secs_f64()).round() as u32;
        (1..=ticks).filter_map(|tick| control.sample(from + TICK * tick, link)).collect()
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
        let change = control.sample(t0 + TICK, link(40, 500_000)).expect("a queue drops the target");
        assert_eq!(change.bps, 595_000, "85% of the target");
        assert_eq!(change.reason, "queue");
        assert_eq!(control.sample(t0 + TICK * 2, link(40, 500_000)), None, "inside the gap");
        let again = control.sample(t0 + TICK + DROP_GAP, link(40, 500_000)).expect("past the gap");
        assert_eq!(again.bps, 505_750);
    }

    #[test]
    fn a_severe_queue_drops_the_target_harder() {
        let t0 = Instant::now();
        let mut control = RateControl::new(1_000_000, FLOOR_BPS, 2_000_000);
        assert_eq!(control.sample(t0, link(150, 900_000)).map(|change| change.bps), Some(600_000));
    }

    #[test]
    fn loss_drops_the_target() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let lossy = Link { loss: Some(0.15), ..link(0, 700_000) };
        assert_eq!(control.sample(t0, lossy).map(|change| change.reason), Some("loss"));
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
        assert!(applied <= expected && applied > expected * (1.0 - HYSTERESIS), "{applied}");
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
        let change = control.sample(t0, link(0, 150_000)).expect("the cap pulls the target down");
        assert_eq!((change.bps, change.reason), (300_000, "sent"));
    }

    #[test]
    fn with_no_rung_encoding_the_target_holds() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        // The camera is off: nothing encodes, nothing says what the path carries.
        let camera_off = Link { video: None, ..link(0, 0) };
        assert!(run(&mut control, t0, 10.0, camera_off).is_empty());
        assert_eq!(control.applied(), 700_000);
        // A queue still drops it: audio comes first.
        let queued = Link { video: None, ..link(40, 0) };
        assert_eq!(control.sample(t0 + TICK * 60, queued).map(|change| change.bps), Some(595_000));
    }

    #[test]
    fn a_middling_queue_and_the_hold_after_a_drop_keep_the_target() {
        let t0 = Instant::now();
        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        assert!(run(&mut control, t0, 5.0, link(20, 10_000_000)).is_empty(), "between the thresholds");

        let mut control = RateControl::new(700_000, FLOOR_BPS, 2_000_000);
        let dropped = control.sample(t0, link(40, 700_000)).expect("a drop").bps;
        assert_eq!(control.sample(t0 + HOLD - MS, link(0, 10_000_000)), None, "held");
        let climbed = run(&mut control, t0 + HOLD, 3.0, link(0, 10_000_000));
        assert!(climbed.last().is_some_and(|change| change.bps > dropped), "climbs after the hold");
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
}
