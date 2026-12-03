//! Incoming video rung choice: start low, climb on proof, drop fast.
//!
//! The publisher encodes every rung of the ladder at once (simulcast) and
//! sends only what is subscribed. The upstream player's automatic choice
//! (`moq-ext-adaptive`) starts at the best rung the link's delivery estimate
//! covers and steps down only when the estimate or loss says so. On a weak
//! Wi-Fi link (2026-12-02) the estimate read ~5 Mbps while ~650 kbps got
//! through: the player held 720p, every 2 s group arrived late and was
//! skipped, and the picture ran at 2–9 fps.
//!
//! [`SlideUp`] pins the player to one rung and moves it from what the frames
//! themselves show:
//!
//! - It starts on the lowest rung.
//! - It climbs one rung once the current one has played cleanly for the
//!   rung's hold: frames on time, no skips, low loss, and (when known) a
//!   delivery estimate that covers the next rung with headroom.
//! - It drops one rung when frames run late or a group is skipped, and to
//!   the lowest rung when frames run very late or skips repeat.
//! - A rung left soon after it was entered (a climb that failed, or a drop
//!   that did not stop the trouble) gets a longer hold, so a link that cannot
//!   carry it is not probed every few seconds.
//!
//! Voice comes first. A climb onto a rung the link cannot carry fills the
//! bottleneck queue with video, and the call's audio waits behind it: on a
//! 500 kbps link, failed climbs caused 16-43 audio gaps over 100 ms per 45 s,
//! where steady video on a rung that fit caused none. So a climb is on trial:
//! for [`TRIAL`] after it, frames a little late end it, before the queue
//! grows enough to stall audio, and a failed climb waits at least
//! [`FAILED_HOLD`] before the next try.
//!
//! Lateness is each frame's receive time minus its timestamp, less the
//! smallest such difference seen: the clock offset between the two devices
//! cancels out.
//!
//! WARNING: Regression Zone. The thresholds below set what every call sounds
//! and looks like on a weak link. Before and after changing one, run
//! `scripts/video-pair.sh` direct, with `--cap 62500`, `--cap 150000` and
//! `--cap 81250 --burst 400000`, a few times each, and compare audio gaps
//! first (2026-12-02: 0 direct, 8-16 per 45 s on the capped links), then the
//! fps windows and rung changes. The unit tests check the policy, not how it
//! sounds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use iroh_live::media::NetworkSample;

/// How long a rung plays cleanly before the next rung up is tried.
const BASE_HOLD: Duration = Duration::from_secs(3);
/// Leaving a rung within [`FAILED_WITHIN`] of entering it multiplies its
/// hold by this, to at least [`FAILED_HOLD`] and at most [`MAX_HOLD`].
const HOLD_FACTOR: u32 = 4;
const FAILED_HOLD: Duration = Duration::from_secs(30);
const MAX_HOLD: Duration = Duration::from_secs(300);
const FAILED_WITHIN: Duration = Duration::from_secs(12);
/// Frames later than this for [`LATE_FOR`] drop one rung.
const LATE: Duration = Duration::from_millis(250);
const LATE_FOR: Duration = Duration::from_millis(500);
/// A climb is on trial while the player switches and for this long after:
/// frames later than [`TRIAL_LATE`] for [`TRIAL_LATE_FOR`] end it.
const TRIAL: Duration = Duration::from_secs(6);
const TRIAL_LATE: Duration = Duration::from_millis(100);
const TRIAL_LATE_FOR: Duration = Duration::from_millis(200);
/// A frame later than this is not clean: the hold starts over.
const CLEAN_LATE: Duration = Duration::from_millis(200);
/// A frame later than this drops to the lowest rung.
const SEVERE_LATE: Duration = Duration::from_millis(1_500);
/// A timestamp jump this much larger than the receive gap is a skipped group.
const SKIP: Duration = Duration::from_millis(300);
/// This many skips within [`SKIP_WINDOW`] drop to the lowest rung.
const SEVERE_SKIPS: usize = 2;
const SKIP_WINDOW: Duration = Duration::from_secs(6);
/// No frame for this long is a pause (camera off), not a skip: lateness is
/// measured afresh after it.
const PAUSE: Duration = Duration::from_secs(2);
/// Loss at or above this for [`LATE_FOR`] drops one rung.
const LOSSY: f64 = 0.10;
/// Loss at or above this is not clean.
const CLEAN_LOSS: f64 = 0.02;
/// The delivery estimate must cover the next rung's bitrate by this much.
const FIT: f64 = 1.25;
/// After a drop, frames still in flight on the old rung run late: only
/// severe signals act until the lower rung has had time to take over (a
/// switch waits for the next group, about 2 s).
const SETTLE: Duration = Duration::from_millis(2_500);
/// A climb needs a frame this recent: no video, no evidence.
const FRESH: Duration = Duration::from_millis(500);

/// One rung of the ladder, as the catalog names it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rung {
    pub name: String,
    pub bitrate: Option<u64>,
}

/// A rung change for the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Step {
    pub from: usize,
    pub to: usize,
    pub reason: &'static str,
}

pub(crate) struct SlideUp {
    /// Lowest bitrate first.
    rungs: Vec<Rung>,
    /// The hold before climbing into each rung.
    holds: Vec<Duration>,
    /// The rung the player is pinned to.
    target: usize,
    /// The rung the player shows.
    playing: Option<usize>,
    /// When the player started showing the target.
    landed_at: Option<Instant>,
    /// The newest sign of trouble that did not warrant a drop.
    unclean_at: Option<Instant>,
    /// When the player was pinned to the target.
    entered_at: Instant,
    anchor: Instant,
    /// The smallest receive-minus-timestamp seen, in µs since `anchor`.
    baseline_us: Option<i64>,
    /// The last frame's receive time and timestamp (µs).
    last_frame: Option<(Instant, u64)>,
    late_since: Option<Instant>,
    /// When the target was climbed into, while that climb is on trial.
    climbed_at: Option<Instant>,
    trial_late_since: Option<Instant>,
    lossy_since: Option<Instant>,
    skips: VecDeque<Instant>,
    settle_until: Option<Instant>,
    path_generation: Option<u64>,
}

impl SlideUp {
    pub(crate) fn new(mut rungs: Vec<Rung>, now: Instant) -> Self {
        rungs.sort_by(|a, b| (a.bitrate, &a.name).cmp(&(b.bitrate, &b.name)));
        Self {
            holds: vec![BASE_HOLD; rungs.len()],
            rungs,
            target: 0,
            playing: None,
            landed_at: None,
            unclean_at: None,
            entered_at: now,
            anchor: now,
            baseline_us: None,
            last_frame: None,
            late_since: None,
            climbed_at: None,
            trial_late_since: None,
            lossy_since: None,
            skips: VecDeque::new(),
            settle_until: None,
            path_generation: None,
        }
    }

    pub(crate) fn rungs(&self) -> &[Rung] {
        &self.rungs
    }

    /// The rung's name, or "" past the ladder.
    pub(crate) fn name(&self, rung: usize) -> &str {
        self.rungs.get(rung).map_or("", |rung| rung.name.as_str())
    }

    /// The name of the rung to pin.
    pub(crate) fn target_name(&self) -> &str {
        self.name(self.target)
    }

    /// Records the rendition the player shows.
    pub(crate) fn set_playing(&mut self, name: Option<&str>, now: Instant) {
        let playing = name.and_then(|name| self.rungs.iter().position(|rung| rung.name == name));
        if playing != self.playing {
            self.playing = playing;
            self.landed_at = None;
        }
        if self.playing == Some(self.target) && self.landed_at.is_none() {
            self.landed_at = Some(now);
        }
    }

    /// Takes a decoded frame received at `now` with timestamp `pts_us`.
    pub(crate) fn frame(&mut self, now: Instant, pts_us: u64) -> Option<Step> {
        let offset = now.saturating_duration_since(self.anchor).as_micros() as i64 - pts_us as i64;
        let mut skipped = false;
        if let Some((at, pts)) = self.last_frame {
            let received_gap = now.saturating_duration_since(at);
            if received_gap > PAUSE || pts_us < pts {
                // Paused or restarted: the old baseline no longer applies.
                self.baseline_us = None;
                self.late_since = None;
            } else {
                let pts_gap = Duration::from_micros(pts_us - pts);
                skipped = pts_gap > received_gap + SKIP;
            }
        }
        self.last_frame = Some((now, pts_us));
        let baseline = *self.baseline_us.get_or_insert(offset);
        let baseline = baseline.min(offset);
        self.baseline_us = Some(baseline);
        let late = Duration::from_micros((offset - baseline) as u64);

        if skipped {
            self.unclean_at = Some(now);
            self.skips.push_back(now);
            while self.skips.front().is_some_and(|at| now.duration_since(*at) > SKIP_WINDOW) {
                self.skips.pop_front();
            }
            let severe = self.skips.len() >= SEVERE_SKIPS;
            return self.drop_rung(now, severe, if severe { "repeated skips" } else { "skip" });
        }
        if late > SEVERE_LATE {
            self.unclean_at = Some(now);
            return self.drop_rung(now, true, "very late");
        }
        if late > CLEAN_LATE {
            self.unclean_at = Some(now);
        }
        if self.on_trial(now) && late > TRIAL_LATE {
            let since = *self.trial_late_since.get_or_insert(now);
            if now.duration_since(since) >= TRIAL_LATE_FOR {
                return self.drop_rung(now, false, "climb late");
            }
        } else {
            self.trial_late_since = None;
        }
        if late > LATE {
            let since = *self.late_since.get_or_insert(now);
            if now.duration_since(since) >= LATE_FOR {
                return self.drop_rung(now, false, "late");
            }
        } else {
            self.late_since = None;
        }
        None
    }

    /// Whether the last climb is still on trial: switching, or landed less
    /// than [`TRIAL`] ago.
    fn on_trial(&mut self, now: Instant) -> bool {
        let Some(climbed_at) = self.climbed_at else {
            return false;
        };
        let landed_at = self.landed_at.filter(|_| self.playing == Some(self.target));
        let on_trial = landed_at.is_none_or(|at| now.saturating_duration_since(at) < TRIAL)
            && now.saturating_duration_since(climbed_at) < TRIAL + FAILED_WITHIN;
        if !on_trial {
            self.climbed_at = None;
        }
        on_trial
    }

    /// Takes the link's state; climbs when the current rung has earned it.
    pub(crate) fn tick(&mut self, now: Instant, network: Option<&NetworkSample>) -> Option<Step> {
        if let Some(network) = network {
            let generation = network.path_generation;
            if self.path_generation.replace(generation).is_some_and(|old| old != generation) {
                // A new path: what failed on the old one may fit now, and what
                // played cleanly has to show it again.
                self.holds.fill(BASE_HOLD);
                self.baseline_us = None;
                self.unclean_at = Some(now);
            }
            match network.loss {
                Some(loss) if loss >= LOSSY => {
                    self.unclean_at = Some(now);
                    let since = *self.lossy_since.get_or_insert(now);
                    if now.duration_since(since) >= LATE_FOR {
                        return self.drop_rung(now, false, "loss");
                    }
                }
                Some(loss) if loss >= CLEAN_LOSS => {
                    self.unclean_at = Some(now);
                    self.lossy_since = None;
                }
                _ => self.lossy_since = None,
            }
        }
        self.climb(now, network.and_then(|network| network.delivery))
    }

    fn climb(&mut self, now: Instant, delivery: Option<u64>) -> Option<Step> {
        let next = self.target + 1;
        if next >= self.rungs.len() || self.playing != Some(self.target) {
            return None;
        }
        if self.settle_until.is_some_and(|until| now < until) {
            return None;
        }
        let clean_since = self.landed_at?.max(self.unclean_at.unwrap_or(self.anchor));
        if now.saturating_duration_since(clean_since) < self.holds[next] {
            return None;
        }
        if !self.last_frame.is_some_and(|(at, _)| now.saturating_duration_since(at) < FRESH) {
            return None;
        }
        if let (Some(delivery), Some(bitrate)) = (delivery, self.rungs[next].bitrate) {
            if (delivery as f64) < FIT * bitrate as f64 {
                return None;
            }
        }
        let step = self.move_to(now, next, "clean");
        self.climbed_at = Some(now);
        Some(step)
    }

    fn drop_rung(&mut self, now: Instant, severe: bool, reason: &'static str) -> Option<Step> {
        if !severe && self.settle_until.is_some_and(|until| now < until) {
            return None;
        }
        self.settle_until = Some(now + SETTLE);
        self.late_since = None;
        self.trial_late_since = None;
        self.lossy_since = None;
        let current = self.playing.unwrap_or(self.target);
        let to = if severe {
            0
        } else if self.target > current {
            // Trouble while switching up: stay where it played.
            current
        } else {
            current.saturating_sub(1)
        };
        if to >= self.target {
            return None;
        }
        if now.duration_since(self.entered_at) < FAILED_WITHIN {
            let rung = self.target;
            self.holds[rung] = (self.holds[rung] * HOLD_FACTOR).clamp(FAILED_HOLD, MAX_HOLD);
        }
        Some(self.move_to(now, to, reason))
    }

    fn move_to(&mut self, now: Instant, to: usize, reason: &'static str) -> Step {
        let from = self.target;
        self.target = to;
        self.entered_at = now;
        self.climbed_at = None;
        // Back on the rung it shows (a cancelled climb): the hold starts over.
        self.landed_at = (self.playing == Some(to)).then_some(now);
        Step { from, to, reason }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(33_333);

    fn ladder() -> Vec<Rung> {
        // Out of order on purpose: the policy sorts by bitrate.
        vec![
            Rung { name: "high".into(), bitrate: Some(2_000_000) },
            Rung { name: "low".into(), bitrate: Some(250_000) },
            Rung { name: "medium".into(), bitrate: Some(700_000) },
        ]
    }

    fn link(delivery: u64) -> NetworkSample {
        NetworkSample { loss: Some(0.0), delivery: Some(delivery), ..Default::default() }
    }

    /// Drives a player that lands every pin at once and receives 30 fps with
    /// `late` extra delay, ticking every 100 ms.
    struct Sim {
        abr: SlideUp,
        now: Instant,
        pts: Duration,
        steps: Vec<Step>,
    }

    impl Sim {
        fn new() -> Self {
            let now = Instant::now();
            let mut abr = SlideUp::new(ladder(), now);
            abr.set_playing(Some("low"), now);
            Self { abr, now, pts: Duration::ZERO, steps: Vec::new() }
        }

        fn run(&mut self, for_: Duration, late: Duration, network: Option<NetworkSample>) {
            let end = self.now + for_;
            let mut next_tick = self.now;
            while self.now < end {
                let name = self.abr.target_name().to_owned();
                self.abr.set_playing(Some(&name), self.now);
                if let Some(step) = self.abr.frame(self.now + late, self.pts.as_micros() as u64) {
                    self.steps.push(step);
                }
                if self.now >= next_tick {
                    if let Some(step) = self.abr.tick(self.now + late, network.as_ref()) {
                        self.steps.push(step);
                    }
                    next_tick += Duration::from_millis(100);
                }
                self.now += FRAME;
                self.pts += FRAME;
            }
        }

        fn playing(&self) -> &str {
            self.abr.target_name()
        }
    }

    #[test]
    fn starts_low_and_climbs_one_rung_per_hold() {
        let mut sim = Sim::new();
        assert_eq!(sim.playing(), "low");
        sim.run(Duration::from_millis(2_900), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "no climb before the hold");
        sim.run(Duration::from_millis(200), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        assert!(sim.steps.iter().all(|step| step.reason == "clean"), "{:?}", sim.steps);
    }

    #[test]
    fn a_short_estimate_holds_the_climb() {
        let mut sim = Sim::new();
        // 1.2 Mbps covers medium (700 kbps x 1.25) but not high (2 Mbps x 1.25).
        sim.run(Duration::from_secs(20), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium");
    }

    #[test]
    fn no_climb_without_frames() {
        let now = Instant::now();
        let mut abr = SlideUp::new(ladder(), now);
        abr.set_playing(Some("low"), now);
        assert_eq!(abr.tick(now + Duration::from_secs(10), Some(&link(10_000_000))), None);
    }

    #[test]
    fn sustained_lateness_drops_one_rung() {
        let mut sim = Sim::new();
        // Past the climb's trial.
        sim.run(Duration::from_secs(16), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        // Frames fall behind by 300 ms and stay there.
        sim.run(Duration::from_millis(700), Duration::from_millis(300), Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        assert_eq!(sim.steps.last().unwrap().reason, "late");
    }

    #[test]
    fn a_climb_on_trial_ends_on_slight_lateness() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        // 150 ms behind just after the climb: under the steady limit, over the trial's.
        sim.run(Duration::from_millis(300), Duration::from_millis(150), Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        assert_eq!(sim.steps.last().unwrap().reason, "climb late");
    }

    #[test]
    fn slight_lateness_after_the_trial_keeps_the_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium");
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(1_200_000)));
        sim.run(Duration::from_secs(2), Duration::from_millis(150), Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn very_late_frames_drop_to_the_lowest_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        sim.run(Duration::from_millis(100), Duration::from_millis(1_600), Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low");
        assert_eq!(sim.steps.last().unwrap().reason, "very late");
    }

    #[test]
    fn a_skipped_group_drops_one_rung_and_a_pause_does_not() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        // The camera pauses for 5 s: both clocks move together.
        sim.now += Duration::from_secs(5);
        sim.pts += Duration::from_secs(5);
        sim.run(Duration::from_millis(100), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high", "a pause is not a skip");
        // A 2 s group goes missing: the timestamp jumps, the receive time does not.
        sim.pts += Duration::from_secs(2);
        sim.run(Duration::from_millis(100), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        assert_eq!(sim.steps.last().unwrap().reason, "skip");
    }

    #[test]
    fn repeated_skips_drop_to_the_lowest_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        sim.pts += Duration::from_secs(2);
        sim.run(Duration::from_millis(500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        // The second skip lands inside the settle time: severe still acts.
        sim.pts += Duration::from_secs(2);
        sim.run(Duration::from_millis(100), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low");
        assert_eq!(sim.steps.last().unwrap().reason, "repeated skips");
    }

    #[test]
    fn sustained_loss_drops_one_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        let lossy = NetworkSample { loss: Some(0.15), ..link(10_000_000) };
        sim.run(Duration::from_millis(700), Duration::ZERO, Some(lossy));
        assert_eq!(sim.playing(), "low");
        assert_eq!(sim.steps.last().unwrap().reason, "loss");
    }

    #[test]
    fn a_failed_climb_waits_at_least_the_failed_hold() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        sim.run(Duration::from_millis(700), Duration::from_millis(600), Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        assert_eq!(sim.steps.last().unwrap().reason, "climb late");
        // Back on time, but high now waits 30 s, not 3 s.
        sim.run(Duration::from_secs(28), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high", "{:?}", sim.steps);
    }

    #[test]
    fn a_rung_that_cannot_stop_the_trouble_waits_longer_too() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        // Still late after the drop to medium: medium goes too.
        sim.run(Duration::from_millis(3_500), Duration::from_millis(600), Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        // Back on time: medium now waits 30 s, not 3 s.
        sim.run(Duration::from_secs(28), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn a_rung_held_long_enough_keeps_its_hold() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium");
        // Fine for 20 s, then the link degrades: medium was not a failed climb.
        sim.run(Duration::from_secs(20), Duration::ZERO, Some(link(1_200_000)));
        sim.run(Duration::from_millis(700), Duration::from_millis(600), Some(link(1_200_000)));
        assert_eq!(sim.playing(), "low");
        // The base hold, counted from the last late frame (600 ms after the
        // simulated clock, as the late frames were received then).
        sim.run(Duration::from_millis(3_800), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn trouble_while_switching_up_cancels_the_switch() {
        let now = Instant::now();
        let mut abr = SlideUp::new(ladder(), now);
        abr.set_playing(Some("low"), now);
        let mut at = now;
        let mut pts = 0u64;
        let mut step = None;
        while step.is_none() {
            assert!(abr.frame(at, pts).is_none());
            step = abr.tick(at, Some(&link(10_000_000)));
            at += FRAME;
            pts += FRAME.as_micros() as u64;
        }
        assert_eq!(abr.target_name(), "medium");
        // Still showing low when a group goes missing: back to low, not below.
        pts += 2_000_000;
        let step = abr.frame(at, pts).expect("drop");
        assert_eq!((abr.name(step.from), abr.name(step.to)), ("medium", "low"));
    }
}
