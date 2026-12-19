//! The send rate of a room's video (idfon-home `docs/group-video-tiles.md`
//! §7.2).
//!
//! A group call is a mesh: each member who shows our tile pulls its own copy
//! of our video, so our uplink carries one tile per viewer. One encoding
//! feeds every viewer, so the rate cannot follow any one of them, and one
//! viewer on a bad downlink must not lower the picture for the rest: that is
//! its own tile budget's job (`tile_budget`). The guard acts only when most
//! viewers agree that our video reaches them late (each viewer's
//! forward-delay report, `forward_delay`), which is our uplink.
//!
//! - **Down, in this order:** withdraw the focus level (a viewer who opened
//!   us full screen pulls 700 kbps; [`State::focus`]), then lower the tile
//!   rate by [`BACKOFF`] ([`SEVERE_BACKOFF`] past [`SEVERE`]) once per
//!   [`HOLD`] while viewers agree, down to [`FLOOR_BPS`], then pause our
//!   video after [`PAUSE_AFTER`] at the floor (viewers read `paused` and show
//!   "Video paused"). It never halves the frame rate: that cost a handheld
//!   clip 10–20 VMAF points.
//! - **Up, in reverse:** after [`CLEAN_FOR`] without agreement, resume at
//!   the floor, then climb by [`CLIMB`] per [`HOLD`] to the configured tile
//!   rate, then offer the focus level again after [`CLEAN_FOR`] more. A
//!   resume followed by a pause within [`FAILED_WITHIN`] failed: the next
//!   resume waits [`FAILED_HOLD`], doubling up to [`MAX_HOLD`]. While paused
//!   no video flows, so no viewer reports: the resume is the probe.
//!
//! The thresholds are the 1:1 rate controller's (`video_rate`: overuse at a
//! 30 ms queue, severe at 100 ms, 0.85 and 0.6 backoffs, 8% climbs, 1 s
//! holds) and the tile budget's (10 s clean, 12 s failed, 30 s hold doubling
//! to 300 s); real calls' records tune them.
//!
//! WARNING: Regression Zone (outgoing video rate). It owns only a room's
//! rate; the 1:1 rate (`video_rate`) must not change. Check: this module's
//! tests, and the model simulator's rows unchanged (`cargo run -p
//! idfon-adapt --features sim --example sim -- harness 64` and `links 32`).

use std::time::{Duration, Instant};

/// A viewer's queue on our video at or above this is overuse.
pub const OVERUSE: Duration = Duration::from_millis(30);
/// At or above this on most viewers, the step down is the severe one.
pub const SEVERE: Duration = Duration::from_millis(100);
/// Most viewers over [`OVERUSE`] this long is agreement.
pub const AGREE_FOR: Duration = Duration::from_secs(1);
/// The shortest time between two steps of the rate.
pub const HOLD: Duration = Duration::from_secs(1);
pub const BACKOFF: f64 = 0.85;
pub const SEVERE_BACKOFF: f64 = 0.6;
/// The lowest tile rate (the 1:1 controller's floor).
pub const FLOOR_BPS: u64 = 100_000;
/// Agreement this long at the floor pauses our video.
pub const PAUSE_AFTER: Duration = Duration::from_secs(3);
/// No agreement this long recovers one step.
pub const CLEAN_FOR: Duration = Duration::from_secs(10);
/// The climb per [`HOLD`] while clean.
pub const CLIMB: f64 = 0.08;
/// A pause this soon after a resume means the resume failed.
pub const FAILED_WITHIN: Duration = Duration::from_secs(12);
/// The wait before resuming after a failed resume; doubles per failure.
pub const FAILED_HOLD: Duration = Duration::from_secs(30);
pub const MAX_HOLD: Duration = Duration::from_secs(300);

/// What the guard lets our room video send now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    /// The tile level's encoder rate.
    pub tile_bps: u64,
    /// Whether a viewer who opens us full screen gets the focus level; when
    /// not, the focus level encodes at `tile_bps`.
    pub focus: bool,
    /// Our video is held back: no frames go out, and the camera word says
    /// `paused`.
    pub paused: bool,
}

/// Why the guard moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Most viewers reported our video late.
    Late,
    /// No agreement for [`CLEAN_FOR`] (or the pause's hold, to resume).
    Clean,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Late => "viewers late",
            Reason::Clean => "clean",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub from: State,
    pub to: State,
    pub reason: Reason,
}

/// One tick's view of our viewers.
#[derive(Debug, Clone, Copy, Default)]
pub struct Viewers<'a> {
    /// Each viewer's queue on our video, when it reported one lately.
    pub queues: &'a [Option<Duration>],
    /// A viewer pulls the focus level (it encodes now).
    pub focus_pulled: bool,
}

#[derive(Debug)]
pub struct UploadGuard {
    configured: u64,
    state: State,
    agreed_since: Option<Instant>,
    clean_since: Instant,
    last_step: Option<Instant>,
    floor_since: Option<Instant>,
    resumed_at: Option<Instant>,
    resume_hold: Duration,
}

impl UploadGuard {
    /// A guard for a tile level configured at `tile_bps`: it starts there,
    /// focus offered, not paused.
    pub fn new(tile_bps: u64, now: Instant) -> Self {
        let configured = tile_bps.max(FLOOR_BPS);
        Self {
            configured,
            state: State {
                tile_bps: configured,
                focus: true,
                paused: false,
            },
            agreed_since: None,
            clean_since: now,
            last_step: None,
            floor_since: None,
            resumed_at: None,
            resume_hold: CLEAN_FOR,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// One tick (every 200 ms, as the 1:1 driver): at most one step.
    pub fn tick(&mut self, now: Instant, viewers: Viewers<'_>) -> Option<Change> {
        let reported: Vec<Duration> = viewers.queues.iter().flatten().copied().collect();
        let most = |limit: Duration| {
            let over = reported.iter().filter(|queue| **queue >= limit).count();
            !reported.is_empty() && over * 2 > reported.len()
        };
        let over = most(OVERUSE);
        if over {
            self.agreed_since.get_or_insert(now);
            self.clean_since = now;
        } else {
            self.agreed_since = None;
        }
        let from = self.state;
        let agreed = self
            .agreed_since
            .is_some_and(|since| now.saturating_duration_since(since) >= AGREE_FOR);
        let held = self
            .last_step
            .is_some_and(|at| now.saturating_duration_since(at) < HOLD);
        if agreed && !self.state.paused {
            if held {
                return None;
            }
            if self.state.focus && viewers.focus_pulled {
                self.state.focus = false;
            } else if self.state.tile_bps > FLOOR_BPS {
                self.state.focus = false;
                let backoff = if most(SEVERE) { SEVERE_BACKOFF } else { BACKOFF };
                self.state.tile_bps = ((self.state.tile_bps as f64 * backoff) as u64).max(FLOOR_BPS);
                if self.state.tile_bps == FLOOR_BPS {
                    self.floor_since = Some(now);
                }
            } else {
                let floor_since = *self.floor_since.get_or_insert(now);
                if now.saturating_duration_since(floor_since) < PAUSE_AFTER {
                    return None;
                }
                self.state.focus = false;
                self.state.paused = true;
                if self
                    .resumed_at
                    .is_some_and(|at| now.saturating_duration_since(at) < FAILED_WITHIN)
                {
                    self.resume_hold = (self.resume_hold.max(FAILED_HOLD / 2) * 2).min(MAX_HOLD);
                }
                self.clean_since = now;
            }
            return self.stepped(now, from, Reason::Late);
        }
        if over {
            return None;
        }
        let clean = now.saturating_duration_since(self.clean_since);
        if self.state.paused {
            if clean < self.resume_hold {
                return None;
            }
            self.state.paused = false;
            self.state.tile_bps = FLOOR_BPS;
            self.resumed_at = Some(now);
            self.floor_since = None;
            self.clean_since = now;
            return self.stepped(now, from, Reason::Clean);
        }
        // Climbing needs viewers who see our video: no report says nothing.
        if reported.is_empty() || clean < CLEAN_FOR || held {
            return None;
        }
        if self.state.tile_bps < self.configured {
            let climbed = (self.state.tile_bps as f64 * (1.0 + CLIMB)) as u64;
            self.state.tile_bps = climbed.clamp(FLOOR_BPS, self.configured);
            self.floor_since = None;
            if self.state.tile_bps == self.configured {
                // The focus level waits for a clean spell at the full rate.
                self.clean_since = now;
            }
            return self.stepped(now, from, Reason::Clean);
        }
        if !self.state.focus {
            self.state.focus = true;
            return self.stepped(now, from, Reason::Clean);
        }
        // A spell clean at the full rate forgets earlier failed resumes.
        if self
            .resumed_at
            .is_some_and(|at| now.saturating_duration_since(at) >= FAILED_WITHIN)
        {
            self.resume_hold = CLEAN_FOR;
            self.resumed_at = None;
        }
        None
    }

    fn stepped(&mut self, now: Instant, from: State, reason: Reason) -> Option<Change> {
        self.last_step = Some(now);
        (from != self.state).then_some(Change {
            from,
            to: self.state,
            reason,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(200);
    const LATE: Option<Duration> = Some(Duration::from_millis(60));
    const VERY_LATE: Option<Duration> = Some(Duration::from_millis(150));
    const ON_TIME: Option<Duration> = Some(Duration::from_millis(5));

    /// Run `for_` of ticks with these queues; every change on the way.
    fn run(
        guard: &mut UploadGuard,
        now: &mut Instant,
        for_: Duration,
        queues: &[Option<Duration>],
        focus_pulled: bool,
    ) -> Vec<Change> {
        let end = *now + for_;
        let mut changes = Vec::new();
        while *now < end {
            *now += TICK;
            changes.extend(guard.tick(*now, Viewers { queues, focus_pulled }));
        }
        changes
    }

    fn start() -> (UploadGuard, Instant) {
        let now = Instant::now();
        (UploadGuard::new(150_000, now), now)
    }

    #[test]
    fn it_starts_at_the_tile_rate_with_focus_offered() {
        let (mut guard, mut now) = start();
        assert_eq!(
            guard.state(),
            State {
                tile_bps: 150_000,
                focus: true,
                paused: false
            }
        );
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_secs(30),
            &[ON_TIME, ON_TIME],
            false,
        );
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn one_late_viewer_of_three_moves_nothing() {
        let (mut guard, mut now) = start();
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_secs(20),
            &[VERY_LATE, ON_TIME, ON_TIME],
            true,
        );
        assert!(changes.is_empty(), "that viewer's own tile budget: {changes:?}");
    }

    #[test]
    fn half_the_viewers_is_not_most() {
        let (mut guard, mut now) = start();
        let changes = run(&mut guard, &mut now, Duration::from_secs(20), &[LATE, ON_TIME], false);
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn most_viewers_late_withdraw_focus_first_then_lower_the_tile() {
        let (mut guard, mut now) = start();
        // The first late report starts the second of agreement.
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_millis(1_200),
            &[LATE, LATE, ON_TIME],
            true,
        );
        assert_eq!(changes.len(), 1, "after a second of agreement: {changes:?}");
        assert!(!changes[0].to.focus);
        assert_eq!(changes[0].to.tile_bps, 150_000, "focus goes first");
        assert_eq!(changes[0].reason, Reason::Late);
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_millis(1_000),
            &[LATE, LATE, ON_TIME],
            true,
        );
        assert_eq!(changes.len(), 1, "a step per hold: {changes:?}");
        assert_eq!(changes[0].to.tile_bps, 127_500);
    }

    #[test]
    fn focus_nobody_pulls_goes_with_the_first_rate_step() {
        let (mut guard, mut now) = start();
        let changes = run(&mut guard, &mut now, Duration::from_millis(1_200), &[LATE], false);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            changes[0].to,
            State {
                tile_bps: 127_500,
                focus: false,
                paused: false
            }
        );
    }

    #[test]
    fn a_severe_queue_backs_off_harder() {
        let (mut guard, mut now) = start();
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_millis(1_200),
            &[VERY_LATE, VERY_LATE],
            false,
        );
        assert_eq!(changes[0].to.tile_bps, 100_000, "0.6 x 150k is under the floor");
    }

    #[test]
    fn agreement_at_the_floor_pauses_after_three_seconds() {
        let (mut guard, mut now) = start();
        run(&mut guard, &mut now, Duration::from_secs(4), &[LATE, LATE], false);
        assert_eq!(guard.state().tile_bps, FLOOR_BPS);
        assert!(!guard.state().paused);
        let changes = run(&mut guard, &mut now, Duration::from_secs(3), &[LATE, LATE], false);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(changes[0].to.paused);
    }

    #[test]
    fn a_pause_resumes_at_the_floor_after_ten_quiet_seconds_then_climbs_then_offers_focus() {
        let (mut guard, mut now) = start();
        run(&mut guard, &mut now, Duration::from_secs(8), &[LATE, LATE], false);
        assert!(guard.state().paused);
        // Paused: no video, so no reports.
        let changes = run(&mut guard, &mut now, Duration::from_millis(9_800), &[None, None], false);
        assert!(changes.is_empty(), "{changes:?}");
        let changes = run(&mut guard, &mut now, Duration::from_millis(400), &[None, None], false);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            changes[0].to,
            State {
                tile_bps: FLOOR_BPS,
                focus: false,
                paused: false
            }
        );
        let changes = run(
            &mut guard,
            &mut now,
            Duration::from_secs(30),
            &[ON_TIME, ON_TIME],
            false,
        );
        let last = changes.last().expect("climbed");
        assert_eq!(
            last.to,
            State {
                tile_bps: 150_000,
                focus: true,
                paused: false
            }
        );
        assert!(changes.iter().all(|change| change.reason == Reason::Clean));
        assert!(
            changes.iter().position(|change| change.to.focus).unwrap() == changes.len() - 1,
            "focus last: {changes:?}"
        );
    }

    #[test]
    fn no_reports_never_climb() {
        let (mut guard, mut now) = start();
        run(&mut guard, &mut now, Duration::from_secs(2), &[LATE], false);
        let rate = guard.state().tile_bps;
        let changes = run(&mut guard, &mut now, Duration::from_secs(60), &[None], false);
        assert!(changes.is_empty(), "{changes:?}");
        assert_eq!(guard.state().tile_bps, rate);
    }

    #[test]
    fn a_failed_resume_holds_thirty_seconds_and_doubles() {
        let (mut guard, mut now) = start();
        run(&mut guard, &mut now, Duration::from_secs(8), &[LATE], false);
        assert!(guard.state().paused);
        run(&mut guard, &mut now, Duration::from_secs(11), &[None], false);
        assert!(!guard.state().paused, "resumed after 10 s");
        run(&mut guard, &mut now, Duration::from_secs(5), &[LATE], false);
        assert!(guard.state().paused, "the resume failed");
        run(&mut guard, &mut now, Duration::from_secs(29), &[None], false);
        assert!(guard.state().paused, "holds 30 s");
        run(&mut guard, &mut now, Duration::from_secs(2), &[None], false);
        assert!(!guard.state().paused);
        run(&mut guard, &mut now, Duration::from_secs(5), &[LATE], false);
        assert!(guard.state().paused);
        run(&mut guard, &mut now, Duration::from_secs(59), &[None], false);
        assert!(guard.state().paused, "then 60 s");
        run(&mut guard, &mut now, Duration::from_secs(2), &[None], false);
        assert!(!guard.state().paused);
    }

    #[test]
    fn a_short_spike_is_not_agreement() {
        let (mut guard, mut now) = start();
        let mut changes = run(&mut guard, &mut now, Duration::from_millis(800), &[LATE, LATE], true);
        changes.extend(run(
            &mut guard,
            &mut now,
            Duration::from_millis(400),
            &[ON_TIME, ON_TIME],
            true,
        ));
        changes.extend(run(
            &mut guard,
            &mut now,
            Duration::from_millis(800),
            &[LATE, LATE],
            true,
        ));
        assert!(changes.is_empty(), "{changes:?}");
    }
}
