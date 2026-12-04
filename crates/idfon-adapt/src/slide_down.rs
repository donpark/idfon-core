//! Incoming video rung choice for a 1:1 call whose publisher follows the
//! viewer's link with its bitrate ([`crate::video_rate`]): start on the top
//! rung and stay there; drop to the lowest only when the stream would run
//! thinner than the lowest rung's, or on severe trouble.
//!
//! [`SlideUp`](crate::video_rung::SlideUp) climbs a simulcast ladder on
//! proof because each climb opens the next rung at its configured rate, a
//! jump the link may not carry. With continuous rate a rung opens at the
//! rate the publisher already runs, so the top rung (720p) at 300 kbps costs
//! what the middle one would; the rung sets only the picture size. So:
//!
//! - It starts on the top rung, unless the last call settled on the lowest.
//!   The publisher's rate starts moderate and moves from there.
//! - On the top rung it leaves congestion to the publisher's rate. It drops
//!   to the lowest rung when frames run very late or skips repeat, when the
//!   audio runs dry [`DRY_SPELLS`] times within [`DRY_WINDOW`], or when what
//!   arrives stays under the lowest rung's rate for [`THIN_FOR`]: below that
//!   the smaller picture looks better for the same bits.
//! - On the lowest rung it climbs back once the rung has played cleanly for
//!   its hold and what arrives has been at least [`FULL`] of its rate for
//!   [`FULL_FOR`] (the publisher is not holding it under its cap). The top rung then opens at
//!   the publisher's current rate, at most twice what the lowest sent. A
//!   climb that fails within [`FAILED_WITHIN`] doubles the hold, up to
//!   [`MAX_HOLD`].
//!
//! Lateness is measured as in `SlideUp`: each frame's receive time minus its
//! timestamp, less the smallest such difference seen.
//!
//! Status (2026-12-03): simulator only, not wired into calls. Against
//! SlideUp under the same rate tuning it had about 15% more audio
//! starvation, 15% fewer freezes and a sharper picture; the rate controller
//! moved both far more (idfon-core docs/media-adaptation.md §C14).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::link::LinkSample;
use crate::video_rung::{Rung, Step};

/// Clean play on the lowest rung before the climb back.
const BASE_HOLD: Duration = Duration::from_secs(10);
/// The longest hold after failed climbs.
const MAX_HOLD: Duration = Duration::from_secs(60);
/// Dropping back within this long of landing on the top rung fails the climb.
const FAILED_WITHIN: Duration = Duration::from_secs(20);
/// A frame later than this drops to the lowest rung.
const SEVERE_LATE: Duration = Duration::from_millis(1_500);
/// A frame later than this is not clean.
const CLEAN_LATE: Duration = Duration::from_millis(200);
/// A timestamp jump this much larger than the receive gap is a skipped group.
const SKIP: Duration = Duration::from_millis(300);
/// This many skips within [`SKIP_WINDOW`] drop to the lowest rung.
const SEVERE_SKIPS: usize = 2;
const SKIP_WINDOW: Duration = Duration::from_secs(6);
/// No frame for this long is a pause (camera off), not a skip.
const PAUSE: Duration = Duration::from_secs(2);
/// This many audio dry spells within [`DRY_WINDOW`] on the top rung drop it.
const DRY_SPELLS: usize = 3;
const DRY_WINDOW: Duration = Duration::from_secs(10);
/// What arrives under the lowest rung's rate (plus [`AUDIO`]) for this long
/// drops to it.
const THIN_FOR: Duration = Duration::from_secs(5);
/// The audio's share of what arrives, left out of the comparison.
const AUDIO: u64 = 40_000;
/// The lowest rung runs at its cap when this much of its rate arrives (an
/// encoder sends about 70% of its target).
const FULL: f64 = 0.6;
const FULL_FOR: Duration = Duration::from_secs(3);
/// After a switch, frames still in flight on the old rung run late.
const SETTLE: Duration = Duration::from_millis(2_500);
/// A climb needs a frame this recent.
const FRESH: Duration = Duration::from_millis(500);
/// A rung played this long without a drop is where the call settled.
const SETTLED: Duration = Duration::from_secs(10);

pub struct SlideDown {
    /// Lowest bitrate first.
    rungs: Vec<Rung>,
    target: usize,
    playing: Option<usize>,
    landed_at: Option<Instant>,
    entered_at: Instant,
    start_reason: &'static str,
    hold: Duration,
    unclean_at: Option<Instant>,
    anchor: Instant,
    baseline_us: Option<i64>,
    last_frame: Option<(Instant, u64)>,
    skips: VecDeque<Instant>,
    dry: VecDeque<Instant>,
    thin_since: Option<Instant>,
    full_since: Option<Instant>,
    settle_until: Option<Instant>,
    /// When the top rung was climbed into, until the climb proves itself.
    climbed_at: Option<Instant>,
    settled: Option<usize>,
}

impl SlideDown {
    /// A policy for `rungs`, starting on the top rung unless `hint` (the rung
    /// the last call with this contact on this network settled on) is the
    /// lowest.
    pub fn new(mut rungs: Vec<Rung>, now: Instant, hint: Option<&str>) -> Self {
        rungs.sort_by(|a, b| (a.bitrate, &a.name).cmp(&(b.bitrate, &b.name)));
        let top = rungs.len().saturating_sub(1);
        let low_hint = top > 0 && hint.is_some_and(|hint| rungs[0].name == hint);
        let (target, start_reason) = if low_hint { (0, "last call") } else { (top, "top") };
        Self {
            rungs,
            target,
            playing: None,
            landed_at: None,
            entered_at: now,
            start_reason,
            hold: BASE_HOLD,
            unclean_at: None,
            anchor: now,
            baseline_us: None,
            last_frame: None,
            skips: VecDeque::new(),
            dry: VecDeque::new(),
            thin_since: None,
            full_since: None,
            settle_until: None,
            climbed_at: None,
            settled: None,
        }
    }

    pub fn start_reason(&self) -> &'static str {
        self.start_reason
    }

    pub fn settled_name(&self) -> Option<&str> {
        self.settled.map(|rung| self.name(rung))
    }

    pub fn name(&self, rung: usize) -> &str {
        self.rungs.get(rung).map_or("", |rung| rung.name.as_str())
    }

    pub fn target_name(&self) -> &str {
        self.name(self.target)
    }

    fn top(&self) -> usize {
        self.rungs.len().saturating_sub(1)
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
                self.baseline_us = None;
            } else {
                skipped = Duration::from_micros(pts_us - pts) > received_gap + SKIP;
            }
        }
        self.last_frame = Some((now, pts_us));
        let baseline = self.baseline_us.get_or_insert(offset);
        *baseline = (*baseline).min(offset);
        let late = Duration::from_micros((offset - *baseline) as u64);
        if skipped {
            self.unclean_at = Some(now);
            self.skips.push_back(now);
            while self.skips.front().is_some_and(|at| now.duration_since(*at) > SKIP_WINDOW) {
                self.skips.pop_front();
            }
            if self.skips.len() >= SEVERE_SKIPS {
                return self.drop_low(now, "repeated skips");
            }
        }
        if late > SEVERE_LATE {
            self.unclean_at = Some(now);
            return self.drop_low(now, "very late");
        }
        if late > CLEAN_LATE {
            self.unclean_at = Some(now);
        }
        None
    }

    /// The call's audio playout ran dry outside a declared pause at `now`.
    pub fn audio_dry(&mut self, now: Instant) -> Option<Step> {
        self.unclean_at = Some(now);
        self.dry.push_back(now);
        while self.dry.front().is_some_and(|at| now.duration_since(*at) > DRY_WINDOW) {
            self.dry.pop_front();
        }
        if self.dry.len() >= DRY_SPELLS {
            self.dry.clear();
            return self.drop_low(now, "audio dry");
        }
        None
    }

    /// Takes the link's state: drops a thin top rung, climbs a full lowest one.
    pub fn tick(&mut self, now: Instant, network: Option<&LinkSample>) -> Option<Step> {
        if self.playing == Some(self.target)
            && self.landed_at.is_some_and(|at| now.saturating_duration_since(at) >= SETTLED)
        {
            self.settled = Some(self.target);
            if self.climbed_at.is_some_and(|at| now.saturating_duration_since(at) >= FAILED_WITHIN) {
                self.climbed_at = None;
                self.hold = BASE_HOLD;
            }
        }
        let arriving = network.and_then(|network| network.throughput);
        let low = self.rungs.first().and_then(|rung| rung.bitrate);
        if self.target > 0 {
            let landed = self.landed_at.is_some_and(|at| now.saturating_duration_since(at) >= SETTLE);
            let thin = matches!((arriving, low), (Some(arriving), Some(low)) if arriving < low + AUDIO);
            if !(landed && thin) {
                self.thin_since = None;
                return None;
            }
            let since = *self.thin_since.get_or_insert(now);
            if now.duration_since(since) >= THIN_FOR {
                return self.drop_low(now, "thin");
            }
            return None;
        }
        self.climb(now, arriving, low)
    }

    fn climb(&mut self, now: Instant, arriving: Option<u64>, low: Option<u64>) -> Option<Step> {
        let top = self.top();
        if top == 0 || self.playing != Some(0) || self.settle_until.is_some_and(|until| now < until) {
            return None;
        }
        let full = match (arriving, low) {
            (Some(arriving), Some(low)) => arriving as f64 >= FULL * low as f64,
            _ => true,
        };
        if !full {
            self.full_since = None;
            return None;
        }
        let full_since = *self.full_since.get_or_insert(now);
        if now.saturating_duration_since(full_since) < FULL_FOR {
            return None;
        }
        let clean_since = self.landed_at?.max(self.unclean_at.unwrap_or(self.anchor));
        if now.saturating_duration_since(clean_since) < self.hold {
            return None;
        }
        if !self.last_frame.is_some_and(|(at, _)| now.saturating_duration_since(at) < FRESH) {
            return None;
        }
        self.climbed_at = Some(now);
        Some(self.move_to(now, top, "full"))
    }

    fn drop_low(&mut self, now: Instant, reason: &'static str) -> Option<Step> {
        if self.target == 0 {
            return None;
        }
        if self.settle_until.is_some_and(|until| now < until) && reason != "very late" {
            return None;
        }
        let failed = self.climbed_at.is_some_and(|at| now.saturating_duration_since(at) < FAILED_WITHIN)
            || now.saturating_duration_since(self.entered_at) < FAILED_WITHIN && self.climbed_at.is_some();
        if failed {
            self.hold = (self.hold * 2).min(MAX_HOLD);
        }
        self.climbed_at = None;
        Some(self.move_to(now, 0, reason))
    }

    fn move_to(&mut self, now: Instant, to: usize, reason: &'static str) -> Step {
        let from = self.target;
        self.target = to;
        self.entered_at = now;
        self.settle_until = Some(now + SETTLE);
        self.thin_since = None;
        self.full_since = None;
        self.landed_at = (self.playing == Some(to)).then_some(now);
        Step { from, to, reason, late: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn ladder() -> Vec<Rung> {
        [("low", 200_000), ("medium", 700_000), ("high", 2_000_000)]
            .into_iter()
            .map(|(name, bps)| Rung { name: name.into(), bitrate: Some(bps) })
            .collect()
    }

    fn arriving(bps: u64) -> LinkSample {
        LinkSample { throughput: Some(bps), ..LinkSample::default() }
    }

    /// Play `rung` with frames every 33 ms and `link` every 100 ms for
    /// `seconds`, returning the first step.
    fn play(abr: &mut SlideDown, from: Instant, seconds: u64, link: LinkSample) -> Option<(Instant, Step)> {
        for ms in (0..seconds * 1_000).step_by(33) {
            let now = from + MS * ms as u32;
            let name = abr.target_name().to_owned();
            abr.set_playing(Some(&name), now);
            let pts = now.duration_since(abr.anchor).as_micros() as u64;
            if let Some(step) = abr.frame(now, pts) {
                return Some((now, step));
            }
            if ms % 99 == 0 {
                if let Some(step) = abr.tick(now, Some(&link)) {
                    return Some((now, step));
                }
            }
        }
        None
    }

    #[test]
    fn it_starts_on_the_top_rung_unless_the_last_call_settled_low() {
        let now = Instant::now();
        assert_eq!(SlideDown::new(ladder(), now, None).target_name(), "high");
        assert_eq!(SlideDown::new(ladder(), now, Some("medium")).target_name(), "high");
        assert_eq!(SlideDown::new(ladder(), now, Some("low")).target_name(), "low");
    }

    #[test]
    fn a_full_stream_stays_on_top() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now, None);
        assert_eq!(play(&mut abr, now, 30, arriving(600_000)), None);
        assert_eq!(abr.settled_name(), Some("high"));
    }

    #[test]
    fn a_thin_stream_drops_to_the_lowest_rung_after_a_while() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now, None);
        let (at, step) = play(&mut abr, now, 30, arriving(150_000)).expect("drop");
        assert_eq!((step.to, step.reason), (0, "thin"));
        let after = at.duration_since(now);
        assert!(after >= THIN_FOR + SETTLE && after < THIN_FOR + SETTLE + MS * 300, "{after:?}");
    }

    #[test]
    fn one_or_two_dry_spells_leave_the_rate_to_handle_it() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now, None);
        assert_eq!(abr.audio_dry(now + MS * 1_000), None);
        assert_eq!(abr.audio_dry(now + MS * 3_000), None);
        assert_eq!(abr.audio_dry(now + MS * 14_000), None, "the first two aged out");
        assert_eq!(abr.audio_dry(now + MS * 15_000), None);
        let step = abr.audio_dry(now + MS * 16_000).expect("third within 10 s");
        assert_eq!((step.to, step.reason), (0, "audio dry"));
    }

    #[test]
    fn the_lowest_rung_climbs_back_when_it_runs_full_and_a_failed_climb_waits_longer() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now, Some("low"));
        // Held under its cap: no climb.
        assert_eq!(play(&mut abr, now, 20, arriving(100_000)), None);
        let t1 = now + MS * 20_000;
        let (at, step) = play(&mut abr, t1, 20, arriving(180_000)).expect("climb");
        assert_eq!((step.to, step.reason), (2, "full"));
        // Clean already; full for FULL_FOR.
        let after = at.duration_since(t1);
        assert!(after >= FULL_FOR && after < FULL_FOR + MS * 300, "{after:?}");
        // The climb fails: thin on top.
        let (at, step) = play(&mut abr, at, 20, arriving(150_000)).expect("drop");
        assert_eq!(step.to, 0);
        let (again, _) = play(&mut abr, at, 60, arriving(180_000)).expect("climb again");
        assert!(again.duration_since(at) >= BASE_HOLD * 2, "{:?}", again.duration_since(at));
    }
}
