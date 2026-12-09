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
//! - It starts one rung above the lowest on a measured direct path whose
//!   delivery estimate (when known) covers that rung, and on the lowest rung
//!   otherwise (a relay path, or no path measured yet). On a direct path the
//!   app can name the rung the last call with this contact on this network
//!   settled on ([`SlideUp::settled_name`]), and it starts there instead. A
//!   start above the lowest rung is on trial like a climb. Starting on the
//!   lowest rung made every call open on a soft 360x640 picture for 6-9 s,
//!   even on a home LAN with an 8 ms round trip (2026-12-02); the person on
//!   the other end noticed at once.
//! - A start that fails its trial drops one rung, and the start rung keeps
//!   the base hold: the first seconds of a call run late for reasons of
//!   their own (connection warm-up, the first keyframes). With the failed
//!   hold, one late start kept a LAN call (2026-12-03) on the lowest rung for
//!   its first 30 s, and that first look is the one people remember.
//! - It climbs one rung once the current one has played cleanly for
//!   [`BASE_HOLD`] (frames on time, no skips, low loss, and, when known, a
//!   delivery estimate that covers the next rung with headroom) and the next
//!   rung's hold has passed since that rung was last left.
//! - It drops one rung when frames run late or a group is skipped, and to
//!   the lowest rung when frames run very late or skips repeat.
//! - A rung left soon after it was entered (a climb that failed, or a drop
//!   that did not stop the trouble) gets a longer hold, so a link that cannot
//!   carry it is not probed every few seconds. The hold counts wall time
//!   from when the rung was left, not clean time: when it had to be clean
//!   time, one failed climb on a real Wi-Fi call (2026-12-02) kept the call
//!   on the lowest rung for its last 48 s, because the link never played
//!   30 s without a single late frame or loss blip.
//!
//! Voice comes first. A climb onto a rung the link cannot carry fills the
//! bottleneck queue with video, and the call's audio waits behind it: on a
//! 500 kbps link, failed climbs caused 16-43 audio gaps over 100 ms per 45 s,
//! where steady video on a rung that fit caused none. So a climb is on trial:
//! for [`TRIAL`] after it, frames a little late end it, before the queue
//! grows enough to stall audio, and a failed climb waits at least
//! [`FAILED_HOLD`] before the next try. The audio itself ends a trial too:
//! when the call's playout runs dry outside a pause, the climb (or a start
//! above the lowest rung) is undone at once. On a 500 kbps link
//! (2026-12-03) every audio dropout fell inside a failed climb, and the
//! lateness check ended those climbs ~2 s in, after the audio had run dry.
//! Outside a trial a dropout only restarts the climb hold: it may have
//! nothing to do with video.
//!
//! Lateness is each frame's receive time minus its timestamp, less the
//! smallest such difference seen: the clock offset between the two devices
//! cancels out.
//!
//! WARNING: Regression Zone. The thresholds below set what every call sounds
//! and looks like on a weak link. Before and after changing one, run
//! `scripts/video-pair.sh` direct, with `--cap 62500`, `--cap 150000` and
//! `--cap 81250 --burst 400000`, a few times each, and compare audio first:
//! starvations, the dropouts heard (2026-12-03 with the HEVC ladder, per side
//! per 45 s: 0 direct; 2-4 at 500 kbps; 3-7 on the bursty link, mostly around
//! failed climbs), then
//! arrival gaps over 100 ms, then the fps windows and rung changes. The
//! harness talks in spurts since 2026-12-03; gap counts from before then
//! (continuous tone) do not compare. The unit tests check the policy, not how it
//! sounds.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::link::LinkSample;

/// How long a rung plays cleanly before the next rung up is tried. Not 2 s:
/// on a 500 kbps relay cap the first climb came 1 s sooner and audio gaps
/// doubled (2026-12-03).
const BASE_HOLD: Duration = Duration::from_secs(3);
/// Leaving a rung within [`FAILED_WITHIN`] of entering it multiplies its
/// hold by this, to at least [`FAILED_HOLD`] and at most [`MAX_HOLD`]. The
/// hold runs from when the rung was left.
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
/// A rung played this long without a drop is where the call settled: the
/// start the app names for the next call ([`SlideUp::settled_name`]).
const SETTLED: Duration = Duration::from_secs(10);

/// One rung of the ladder, as the catalog names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rung {
    pub name: String,
    pub bitrate: Option<u64>,
}

/// A rung change for the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    pub from: usize,
    pub to: usize,
    pub reason: &'static str,
    /// How late the frame that caused a drop was (frame-driven drops only).
    pub late: Option<Duration>,
}

pub struct SlideUp {
    /// Lowest bitrate first.
    rungs: Vec<Rung>,
    /// The hold before climbing into each rung, from when it was last left.
    holds: Vec<Duration>,
    /// When each rung was last left by a drop.
    left_at: Vec<Option<Instant>>,
    /// Why the first rung was chosen.
    start_reason: &'static str,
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
    /// The rung it started on, until it first leaves it.
    start_rung: Option<usize>,
    /// The last rung that played [`SETTLED`] without a drop.
    settled: Option<usize>,
}

impl SlideUp {
    /// A policy for `rungs`, starting from what `link` (the serving link's
    /// latest sample, if any) says about the path, and from `hint`: the rung
    /// the last call with this contact on this network settled on.
    pub fn new(mut rungs: Vec<Rung>, now: Instant, link: Option<&LinkSample>, hint: Option<&str>) -> Self {
        rungs.sort_by(|a, b| (a.bitrate, &a.name).cmp(&(b.bitrate, &b.name)));
        let (target, start_reason) = start(&rungs, link, hint);
        Self {
            holds: vec![BASE_HOLD; rungs.len()],
            left_at: vec![None; rungs.len()],
            start_reason,
            rungs,
            target,
            playing: None,
            landed_at: None,
            unclean_at: None,
            entered_at: now,
            anchor: now,
            baseline_us: None,
            last_frame: None,
            late_since: None,
            // A start above the lowest rung is a climb nobody has proved yet.
            climbed_at: (target > 0).then_some(now),
            trial_late_since: None,
            lossy_since: None,
            skips: VecDeque::new(),
            settle_until: None,
            path_generation: None,
            start_rung: Some(target),
            settled: None,
        }
    }

    /// The rung the call settled on (played [`SETTLED`] without a drop), if
    /// any: what the app remembers for the next call's start.
    pub fn settled_name(&self) -> Option<&str> {
        self.settled.map(|rung| self.name(rung))
    }

    pub fn rungs(&self) -> &[Rung] {
        &self.rungs
    }

    /// Why the first rung was chosen.
    pub fn start_reason(&self) -> &'static str {
        self.start_reason
    }

    /// The rung's name, or "" past the ladder.
    pub fn name(&self, rung: usize) -> &str {
        self.rungs.get(rung).map_or("", |rung| rung.name.as_str())
    }

    /// The name of the rung to pin.
    pub fn target_name(&self) -> &str {
        self.name(self.target)
    }

    /// Records the rendition the player shows.
    pub fn set_playing(&mut self, name: Option<&str>, now: Instant) {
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
    pub fn frame(&mut self, now: Instant, pts_us: u64) -> Option<Step> {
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
            while self
                .skips
                .front()
                .is_some_and(|at| now.duration_since(*at) > SKIP_WINDOW)
            {
                self.skips.pop_front();
            }
            let severe = self.skips.len() >= SEVERE_SKIPS;
            let reason = if severe { "repeated skips" } else { "skip" };
            return self.drop_rung(now, severe, reason).map(|step| step.late(late));
        }
        if late > SEVERE_LATE {
            self.unclean_at = Some(now);
            return self.drop_rung(now, true, "very late").map(|step| step.late(late));
        }
        if late > CLEAN_LATE {
            self.unclean_at = Some(now);
        }
        if self.on_trial(now) && late > TRIAL_LATE {
            let since = *self.trial_late_since.get_or_insert(now);
            if now.duration_since(since) >= TRIAL_LATE_FOR {
                return self.drop_rung(now, false, "climb late").map(|step| step.late(late));
            }
        } else {
            self.trial_late_since = None;
        }
        if late > LATE {
            let since = *self.late_since.get_or_insert(now);
            if now.duration_since(since) >= LATE_FOR {
                return self.drop_rung(now, false, "late").map(|step| step.late(late));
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

    /// The call's audio playout ran dry outside a declared pause at `now`.
    pub fn audio_dry(&mut self, now: Instant) -> Option<Step> {
        self.unclean_at = Some(now);
        if self.on_trial(now) {
            return self.drop_rung(now, false, "audio dry");
        }
        None
    }

    /// Takes the link's state; climbs when the current rung has earned it.
    pub fn tick(&mut self, now: Instant, network: Option<&LinkSample>) -> Option<Step> {
        if let Some(network) = network {
            let generation = network.path_generation;
            if self
                .path_generation
                .replace(generation)
                .is_some_and(|old| old != generation)
            {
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
        if self
            .landed_at
            .is_some_and(|at| now.saturating_duration_since(at) >= SETTLED)
            && self.playing == Some(self.target)
        {
            self.settled = Some(self.target);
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
        if now.saturating_duration_since(clean_since) < BASE_HOLD {
            return None;
        }
        if self.left_at[next].is_some_and(|left| now.saturating_duration_since(left) < self.holds[next]) {
            return None;
        }
        if !self
            .last_frame
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < FRESH)
        {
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
        let rung = self.target;
        // A failed start keeps the base hold (module docs).
        if now.duration_since(self.entered_at) < FAILED_WITHIN && self.start_rung != Some(rung) {
            self.holds[rung] = (self.holds[rung] * HOLD_FACTOR).clamp(FAILED_HOLD, MAX_HOLD);
        }
        self.left_at[rung] = Some(now);
        Some(self.move_to(now, to, reason))
    }

    fn move_to(&mut self, now: Instant, to: usize, reason: &'static str) -> Step {
        let from = self.target;
        self.target = to;
        self.entered_at = now;
        self.climbed_at = None;
        self.start_rung = None;
        // Back on the rung it shows (a cancelled climb): the hold starts over.
        self.landed_at = (self.playing == Some(to)).then_some(now);
        Step {
            from,
            to,
            reason,
            late: None,
        }
    }
}

impl Step {
    fn late(self, late: Duration) -> Self {
        Self {
            late: Some(late),
            ..self
        }
    }
}

/// The first rung for `rungs` (lowest bitrate first) on `link`, and why.
///
/// On a measured direct path: the `hint` rung (where the last call settled),
/// else one above the lowest, either unless the delivery estimate is known
/// and does not cover it with headroom. The lowest otherwise: a relay path
/// is shared and paid for, and an unmeasured one may be anything.
/// `LinkSample::default()` reads as direct (`relayed` is false), so a path
/// counts as measured only once it has a round trip.
fn start(rungs: &[Rung], link: Option<&LinkSample>, hint: Option<&str>) -> (usize, &'static str) {
    let Some(link) = link.filter(|link| link.min_rtt.or(link.rtt).is_some()) else {
        return (0, "no path yet");
    };
    if link.relayed {
        return (0, "relay");
    }
    let fits = |rung: &Rung| match (link.delivery, rung.bitrate) {
        (Some(delivery), Some(bitrate)) => delivery as f64 >= FIT * bitrate as f64,
        _ => true,
    };
    if let Some(hinted) = hint.and_then(|hint| rungs.iter().position(|rung| rung.name == hint)) {
        if fits(&rungs[hinted]) {
            return (hinted, "last call");
        }
    }
    let Some(rung) = rungs.get(1) else {
        return (0, "one rung");
    };
    if !fits(rung) {
        return (0, "estimate short");
    }
    (1, "direct")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(33_333);

    fn ladder() -> Vec<Rung> {
        // Out of order on purpose: the policy sorts by bitrate.
        vec![
            Rung {
                name: "high".into(),
                bitrate: Some(2_000_000),
            },
            Rung {
                name: "low".into(),
                bitrate: Some(250_000),
            },
            Rung {
                name: "medium".into(),
                bitrate: Some(700_000),
            },
        ]
    }

    fn link(delivery: u64) -> LinkSample {
        LinkSample {
            loss: Some(0.0),
            delivery: Some(delivery),
            ..Default::default()
        }
    }

    /// A measured path: it has a round trip.
    fn path(relayed: bool, delivery: Option<u64>) -> LinkSample {
        LinkSample {
            min_rtt: Some(Duration::from_millis(8)),
            loss: Some(0.0),
            delivery,
            relayed,
            ..Default::default()
        }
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
            Self::start(None)
        }

        /// A player that starts on whatever `link` earns and shows it at once.
        fn start(link: Option<LinkSample>) -> Self {
            let now = Instant::now();
            let mut abr = SlideUp::new(ladder(), now, link.as_ref(), None);
            let name = abr.target_name().to_owned();
            abr.set_playing(Some(&name), now);
            Self {
                abr,
                now,
                pts: Duration::ZERO,
                steps: Vec::new(),
            }
        }

        fn run(&mut self, for_: Duration, late: Duration, network: Option<LinkSample>) {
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
        let mut abr = SlideUp::new(ladder(), now, None, None);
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
        sim.run(
            Duration::from_millis(700),
            Duration::from_millis(300),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "medium");
        assert_eq!(sim.steps.last().unwrap().reason, "late");
    }

    #[test]
    fn a_climb_on_trial_ends_on_slight_lateness() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        // 150 ms behind just after the climb: under the steady limit, over the trial's.
        sim.run(
            Duration::from_millis(300),
            Duration::from_millis(150),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        assert_eq!(sim.steps.last().unwrap().reason, "climb late");
    }

    #[test]
    fn slight_lateness_after_the_trial_keeps_the_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium");
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(1_200_000)));
        sim.run(
            Duration::from_secs(2),
            Duration::from_millis(150),
            Some(link(1_200_000)),
        );
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn very_late_frames_drop_to_the_lowest_rung() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        sim.run(
            Duration::from_millis(100),
            Duration::from_millis(1_600),
            Some(link(10_000_000)),
        );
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
        let lossy = LinkSample {
            loss: Some(0.15),
            ..link(10_000_000)
        };
        sim.run(Duration::from_millis(700), Duration::ZERO, Some(lossy));
        assert_eq!(sim.playing(), "low");
        assert_eq!(sim.steps.last().unwrap().reason, "loss");
    }

    #[test]
    fn a_failed_climb_waits_at_least_the_failed_hold() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(8), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        sim.run(
            Duration::from_millis(700),
            Duration::from_millis(600),
            Some(link(10_000_000)),
        );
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
        sim.run(
            Duration::from_millis(3_500),
            Duration::from_millis(600),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        // Back on time: medium now waits 30 s from the drop, not 3 s.
        sim.run(Duration::from_secs(28), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_secs(3), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn a_rung_held_long_enough_keeps_its_hold() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium");
        // Fine for 20 s, then the link degrades: medium was not a failed climb.
        sim.run(Duration::from_secs(20), Duration::ZERO, Some(link(1_200_000)));
        sim.run(
            Duration::from_millis(700),
            Duration::from_millis(600),
            Some(link(1_200_000)),
        );
        assert_eq!(sim.playing(), "low");
        // The base hold of clean playback, counted from the last late frame
        // (600 ms after the simulated clock, as the late frames were received
        // then).
        sim.run(Duration::from_millis(3_000), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_millis(800), Duration::ZERO, Some(link(1_200_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }

    #[test]
    fn trouble_while_switching_up_cancels_the_switch() {
        let now = Instant::now();
        let mut abr = SlideUp::new(ladder(), now, None, None);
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

    #[test]
    fn the_start_rung_follows_the_path() {
        let start = |link: Option<LinkSample>| {
            let abr = SlideUp::new(ladder(), Instant::now(), link.as_ref(), None);
            (abr.target_name().to_owned(), abr.start_reason())
        };
        let start = |link| {
            let (name, reason) = start(link);
            format!("{name} ({reason})")
        };
        assert_eq!(start(Some(path(false, Some(10_000_000)))), "medium (direct)");
        assert_eq!(start(Some(path(false, None))), "medium (direct)");
        assert_eq!(start(Some(path(true, Some(10_000_000)))), "low (relay)");
        // 800 kbps does not cover medium's 700 kbps with 25 % headroom.
        assert_eq!(start(Some(path(false, Some(800_000)))), "low (estimate short)");
        assert_eq!(start(None), "low (no path yet)");
        // A default sample says "not relayed" but measured nothing.
        assert_eq!(start(Some(LinkSample::default())), "low (no path yet)");
    }

    #[test]
    fn a_direct_start_climbs_on() {
        let mut sim = Sim::start(Some(path(false, Some(10_000_000))));
        assert_eq!(sim.playing(), "medium");
        sim.run(Duration::from_millis(3_200), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high", "{:?}", sim.steps);
    }

    #[test]
    fn a_direct_start_is_on_trial() {
        let mut sim = Sim::start(Some(path(false, Some(10_000_000))));
        // 150 ms behind from the first frames: the start was a climb that failed.
        sim.run(Duration::from_millis(200), Duration::ZERO, Some(link(10_000_000)));
        sim.run(
            Duration::from_millis(300),
            Duration::from_millis(150),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        let step = sim.steps.last().unwrap();
        assert_eq!(step.reason, "climb late");
        assert!(step.late.is_some_and(|late| late > TRIAL_LATE), "{step:?}");
        // A failed start keeps the base hold: medium is tried again soon.
        sim.run(Duration::from_millis(2_500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_millis(1_000), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
        sim.run(Duration::from_secs(4), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high", "{:?}", sim.steps);
    }

    /// The retry after a failed start is an ordinary climb: if it fails too,
    /// medium waits the failed hold.
    #[test]
    fn a_failed_retry_after_a_failed_start_waits_the_failed_hold() {
        let mut sim = Sim::start(Some(path(false, Some(10_000_000))));
        sim.run(Duration::from_millis(200), Duration::ZERO, Some(link(10_000_000)));
        sim.run(
            Duration::from_millis(300),
            Duration::from_millis(150),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_millis(3_500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
        sim.run(
            Duration::from_millis(300),
            Duration::from_millis(150),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_secs(25), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
    }

    /// The app names where the last call settled; a direct path starts there
    /// when the estimate allows, a relay path still starts lowest.
    #[test]
    fn a_direct_start_follows_the_last_call() {
        let start = |link: LinkSample, hint: &str| {
            let abr = SlideUp::new(ladder(), Instant::now(), Some(&link), Some(hint));
            format!("{} ({})", abr.target_name(), abr.start_reason())
        };
        assert_eq!(start(path(false, Some(10_000_000)), "high"), "high (last call)");
        assert_eq!(start(path(false, None), "high"), "high (last call)");
        assert_eq!(start(path(false, Some(10_000_000)), "low"), "low (last call)");
        assert_eq!(start(path(true, Some(10_000_000)), "high"), "low (relay)");
        // 1 Mbps covers medium, not high: the usual start.
        assert_eq!(start(path(false, Some(1_000_000)), "high"), "medium (direct)");
        assert_eq!(start(path(false, Some(10_000_000)), "ultra"), "medium (direct)");
    }

    #[test]
    fn the_settled_rung_is_the_last_one_held_without_a_drop() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(5), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.abr.settled_name(), None, "{:?}", sim.steps);
        sim.run(Duration::from_secs(12), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        assert_eq!(sim.abr.settled_name(), Some("high"));
        // Trouble later moves it down, but only once the lower rung has held.
        sim.run(
            Duration::from_millis(700),
            Duration::from_millis(300),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
        assert_eq!(sim.abr.settled_name(), Some("high"));
    }

    /// The 2026-12-02 Wi-Fi call: one failed climb, then a link that blips
    /// (a frame 210 ms late, under the drop limit) every 5 s. The hold used
    /// to need 30 s with no blip at all and the call stayed low to the end.
    #[test]
    fn a_failed_climb_retries_on_a_link_that_blips() {
        let mut sim = Sim::new();
        sim.run(Duration::from_millis(3_200), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        sim.run(
            Duration::from_millis(300),
            Duration::from_millis(150),
            Some(link(10_000_000)),
        );
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        for _ in 0..8 {
            sim.run(Duration::from_millis(4_950), Duration::ZERO, Some(link(10_000_000)));
            sim.run(FRAME, Duration::from_millis(210), Some(link(10_000_000)));
        }
        assert_ne!(sim.playing(), "low", "{:?}", sim.steps);
        assert!(
            sim.steps.iter().filter(|step| step.reason != "clean").count() == 1,
            "{:?}",
            sim.steps
        );
    }

    #[test]
    fn audio_running_dry_ends_a_climb_on_trial() {
        let mut sim = Sim::new();
        sim.run(Duration::from_millis(3_200), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium");
        let step = sim.abr.audio_dry(sim.now).expect("drop");
        assert_eq!(
            (sim.abr.name(step.from), sim.abr.name(step.to), step.reason),
            ("medium", "low", "audio dry")
        );
        // A failed climb: medium waits the failed hold.
        sim.run(Duration::from_secs(25), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
    }

    #[test]
    fn audio_running_dry_ends_a_direct_start() {
        let mut sim = Sim::start(Some(path(false, Some(10_000_000))));
        sim.run(Duration::from_millis(500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.abr.audio_dry(sim.now).map(|step| step.reason), Some("audio dry"));
        assert_eq!(sim.playing(), "low");
    }

    #[test]
    fn audio_running_dry_off_trial_only_restarts_the_hold() {
        let mut sim = Sim::new();
        sim.run(Duration::from_secs(16), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "high");
        assert_eq!(sim.abr.audio_dry(sim.now), None);
        assert_eq!(sim.playing(), "high");
        // On low, a dropout restarts the clean hold before the first climb.
        let mut sim = Sim::new();
        sim.run(Duration::from_millis(2_500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.abr.audio_dry(sim.now), None);
        sim.run(Duration::from_millis(2_500), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "low", "{:?}", sim.steps);
        sim.run(Duration::from_millis(700), Duration::ZERO, Some(link(10_000_000)));
        assert_eq!(sim.playing(), "medium", "{:?}", sim.steps);
    }
}
