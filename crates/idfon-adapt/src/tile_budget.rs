//! How many video tiles a group call shows (idfon-home
//! `docs/group-video-tiles.md` §5.7).
//!
//! The tile count is the first thing to give way. Each tile keeps one level
//! and one size; under pressure the count goes down a tile at a time, to
//! none, where only the speaking line is left. One fewer tile frees a tile's
//! rate at once, with no level switch and no keyframe, and the tile left
//! keeps its picture. Audio is never touched.
//!
//! [`TileBudget`] tells this viewer's downlink from one member's uplink.
//! Trouble on every leg (late frames on every tile shown, or audio running
//! dry from every member at once) is this viewer's downlink, and the budget
//! drops a tile. Trouble on one leg is that member's uplink: only their tile
//! pauses ([`WatchTrouble`], read by the caller), and the budget does not
//! move.
//!
//! - **Down, one tile at a time:** when audio keeps running dry on every leg
//!   ([`DrySpells`]: voice first, but one short gap takes nobody's picture
//!   away); after [`TROUBLE_FOR`] of video trouble on every tile. After a
//!   drop it waits [`SETTLE`] before the next, so the freed bandwidth can
//!   show.
//! - **Up, one tile at a time:** after [`CLEAN_FOR`] clean: no tile in
//!   trouble, stalled or paused for its own member's sake either. An add
//!   followed by a drop within [`FAILED_WITHIN`] failed: the next add waits
//!   [`FAILED_HOLD`], doubling up to [`MAX_HOLD`].
//!
//! No link estimate moves it: each member's estimate is of that member's
//! path, which carries one tile, not of this viewer's downlink, and an
//! app-limited sender's estimate reads low (Fable 5.2 review, 2026-12-19).
//! Phase 2 may add one once real calls' records show it can be trusted.
//!
//! The numbers start from `video_rung`'s (its settle time and failed
//! holds); phase 2 tunes them from real calls' records.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The most remote tiles a viewer shows: one, the current speaker's (Don,
/// 2026-12-19; the plan's two cost a tile's rate more per viewer, and its
/// full call screen was dropped). [`TileBudget`] works for more.
pub const MAX_TILES: usize = 1;
/// Video trouble on every tile this long drops one.
pub const TROUBLE_FOR: Duration = Duration::from_secs(2);
/// This many dry spells within [`DRY_WINDOW`] mean the link can't carry the
/// voices with the video on top (as `slide_down` counts them). One does not:
/// a 110 ms gap in a two-person room took the other's picture away for 10 s
/// (2026-12-19).
pub const DRY_SPELLS: usize = 3;
pub const DRY_WINDOW: Duration = Duration::from_secs(10);
/// Audio running dry again this soon is still the same spell: members run
/// dry a poll apart.
pub const DRY_APART: Duration = Duration::from_secs(1);
/// The wait after a drop before the next one.
pub const SETTLE: Duration = Duration::from_millis(2_500);
/// Clean this long adds one.
pub const CLEAN_FOR: Duration = Duration::from_secs(10);
/// A drop this soon after an add means the add failed.
pub const FAILED_WITHIN: Duration = Duration::from_secs(12);
/// The wait before adding again after a failed add; doubles per failure.
pub const FAILED_HOLD: Duration = Duration::from_secs(30);
pub const MAX_HOLD: Duration = Duration::from_secs(300);

/// Why the budget moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Audio kept running dry from every member at once.
    AudioDry,
    /// Every tile's video ran late or skipped.
    Video,
    /// Clean long enough to try one more.
    Clean,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::AudioDry => "audio dry",
            Reason::Video => "video late",
            Reason::Clean => "clean",
        }
    }
}

/// A budget change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub from: usize,
    pub to: usize,
    pub reason: Reason,
}

/// Dry spells lately, of one member's audio or of everyone's at once. The
/// caller leaves silence out: a talker who stops talking also stops sending.
#[derive(Debug, Default)]
pub struct DrySpells(VecDeque<Instant>);

impl DrySpells {
    /// Audio ran dry at `now`. True when it keeps doing so: [`DRY_SPELLS`]
    /// within [`DRY_WINDOW`].
    pub fn add(&mut self, now: Instant) -> bool {
        while self
            .0
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > DRY_WINDOW)
        {
            self.0.pop_front();
        }
        if self
            .0
            .back()
            .is_none_or(|at| now.saturating_duration_since(*at) >= DRY_APART)
        {
            self.0.push_back(now);
        }
        self.0.len() >= DRY_SPELLS
    }
}

/// One viewer's tile budget in one group call.
#[derive(Debug)]
pub struct TileBudget {
    max: usize,
    budget: usize,
    /// The newest sign of downlink trouble (or the start).
    unclean_at: Instant,
    dropped_at: Option<Instant>,
    added_at: Option<Instant>,
    /// The wait before the next add after a failed one.
    hold: Option<Duration>,
    /// Since when every tile shown has been in trouble.
    trouble_since: Option<Instant>,
    /// Everyone's audio running dry at once.
    dry: DrySpells,
}

impl TileBudget {
    /// A budget of at most `max` tiles, starting at `max`: the way down is
    /// fast, and tiles are small.
    pub fn new(max: usize, now: Instant) -> Self {
        Self {
            max,
            budget: max,
            unclean_at: now,
            dropped_at: None,
            added_at: None,
            hold: None,
            trouble_since: None,
            dry: DrySpells::default(),
        }
    }

    /// Tiles this viewer may show now.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Audio ran dry from every member at once at `now`: this viewer's
    /// downlink. Voice first: once it keeps doing so ([`DrySpells`]) a tile
    /// goes at once (after [`SETTLE`] from the last drop).
    pub fn audio_dry_everywhere(&mut self, now: Instant) -> Option<Change> {
        self.unclean_at = now;
        if !self.dry.add(now) {
            return None;
        }
        self.drop(now, Reason::AudioDry)
    }

    /// One look at the tiles: `showing` tiles are up, `all_troubled` when
    /// every one of them runs late, skips or stalls now ([`WatchTrouble`]),
    /// and `unclean` when any member's video or audio is in trouble of its
    /// own (which delays an add, and drops nothing).
    pub fn tick(&mut self, now: Instant, showing: usize, all_troubled: bool, unclean: bool) -> Option<Change> {
        if unclean {
            self.unclean_at = now;
        }
        if showing > 0 && all_troubled {
            self.unclean_at = now;
            let since = *self.trouble_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= TROUBLE_FOR {
                return self.drop(now, Reason::Video);
            }
        } else {
            self.trouble_since = None;
        }
        self.add(now)
    }

    fn drop(&mut self, now: Instant, reason: Reason) -> Option<Change> {
        if self.budget == 0 {
            return None;
        }
        if self
            .dropped_at
            .is_some_and(|at| now.saturating_duration_since(at) < SETTLE)
        {
            return None;
        }
        if self
            .added_at
            .is_some_and(|at| now.saturating_duration_since(at) < FAILED_WITHIN)
        {
            self.hold = Some(self.hold.map_or(FAILED_HOLD, |hold| (hold * 2).min(MAX_HOLD)));
        }
        self.added_at = None;
        self.dropped_at = Some(now);
        self.trouble_since = None;
        let from = self.budget;
        self.budget -= 1;
        Some(Change {
            from,
            to: self.budget,
            reason,
        })
    }

    fn add(&mut self, now: Instant) -> Option<Change> {
        if self.budget >= self.max {
            return None;
        }
        let quiet_since = [Some(self.unclean_at), self.dropped_at, self.added_at]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(self.unclean_at);
        if now.saturating_duration_since(quiet_since) < CLEAN_FOR {
            return None;
        }
        if let (Some(hold), Some(dropped)) = (self.hold, self.dropped_at) {
            if now.saturating_duration_since(dropped) < hold {
                return None;
            }
        }
        let from = self.budget;
        self.budget += 1;
        self.added_at = Some(now);
        Some(Change {
            from,
            to: self.budget,
            reason: Reason::Clean,
        })
    }
}

/// A frame later than this past the fastest one counts as late.
pub const LATE: Duration = Duration::from_millis(250);
/// Late this long is trouble.
pub const LATE_FOR: Duration = Duration::from_millis(500);
/// A timestamp gap this much over the receive gap is a skipped group.
pub const SKIP: Duration = Duration::from_millis(300);
/// A skip is trouble for this long after it.
pub const SKIP_FOR: Duration = Duration::from_secs(2);
/// A gap this long between frames is a pause (camera off), not trouble.
const PAUSE: Duration = Duration::from_secs(2);
/// The fastest frame counts this long (a window and the one before it), so
/// the two devices' clocks drifting apart over hours do not read as late.
const BASELINE_SPAN: Duration = Duration::from_secs(30);

/// One tile's video: whether its frames run late or skip now. Lateness is
/// each frame's receive time minus its timestamp, less the smallest such
/// difference seen in the last [`BASELINE_SPAN`] or two, so the clock offset
/// between the two devices cancels out (as `video_rung::SlideUp` measures
/// it) and their drift does not add up.
#[derive(Debug)]
pub struct WatchTrouble {
    anchor: Instant,
    baseline_us: Option<i64>,
    /// The smallest offset in the window before the current one, and when
    /// the current window started.
    previous_us: Option<i64>,
    window_at: Option<Instant>,
    last_frame: Option<(Instant, u64)>,
    late_since: Option<Instant>,
    skips: VecDeque<Instant>,
    late_now: bool,
}

impl WatchTrouble {
    pub fn new(now: Instant) -> Self {
        Self {
            anchor: now,
            baseline_us: None,
            previous_us: None,
            window_at: None,
            last_frame: None,
            late_since: None,
            skips: VecDeque::new(),
            late_now: false,
        }
    }

    /// A decoded frame received at `now` with timestamp `pts_us`.
    pub fn frame(&mut self, now: Instant, pts_us: u64) {
        let offset = now.saturating_duration_since(self.anchor).as_micros() as i64 - pts_us as i64;
        if let Some((at, pts)) = self.last_frame {
            let received_gap = now.saturating_duration_since(at);
            if received_gap > PAUSE || pts_us < pts {
                self.baseline_us = None;
                self.previous_us = None;
                self.window_at = None;
                self.late_since = None;
            } else if Duration::from_micros(pts_us - pts) > received_gap + SKIP {
                self.skips.push_back(now);
            }
        }
        self.last_frame = Some((now, pts_us));
        let window_at = *self.window_at.get_or_insert(now);
        if now.saturating_duration_since(window_at) >= BASELINE_SPAN {
            self.previous_us = self.baseline_us;
            self.baseline_us = None;
            self.window_at = Some(now);
        }
        let current = self.baseline_us.map_or(offset, |baseline| baseline.min(offset));
        self.baseline_us = Some(current);
        let baseline = self.previous_us.map_or(current, |previous| previous.min(current));
        let late = Duration::from_micros((offset - baseline).max(0) as u64);
        if late > LATE {
            self.late_since.get_or_insert(now);
            self.late_now = true;
        } else {
            self.late_since = None;
            self.late_now = false;
        }
    }

    /// Whether the tile's video is in trouble at `now`: late for
    /// [`LATE_FOR`], or a group skipped within [`SKIP_FOR`].
    pub fn troubled(&mut self, now: Instant) -> bool {
        while self
            .skips
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > SKIP_FOR)
        {
            self.skips.pop_front();
        }
        let late = self.late_now
            && self
                .late_since
                .is_some_and(|since| now.saturating_duration_since(since) >= LATE_FOR);
        late || !self.skips.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    /// Audio keeps running dry everywhere, the last spell (the one that
    /// drops a tile) at `at`.
    fn breaks_up(budget: &mut TileBudget, at: Instant) -> Change {
        assert_eq!(budget.audio_dry_everywhere(at - secs(2.0)), None);
        assert_eq!(budget.audio_dry_everywhere(at - secs(1.0)), None);
        budget.audio_dry_everywhere(at).expect("a drop")
    }

    #[test]
    fn one_short_gap_keeps_the_picture() {
        let t0 = Instant::now();
        let mut budget = TileBudget::new(MAX_TILES, t0);
        // The log of 2026-12-19: one 110 ms gap. Then one every 6 s.
        for n in 0..20 {
            assert_eq!(budget.audio_dry_everywhere(t0 + secs(5.0 + 6.0 * n as f64)), None);
        }
        assert_eq!(budget.budget(), 1);
        // Two members a poll apart run dry once, not twice.
        let mut budget = TileBudget::new(MAX_TILES, t0);
        for at in [1.0, 1.25, 1.5, 3.0, 3.25] {
            assert_eq!(budget.audio_dry_everywhere(t0 + secs(at)), None, "{at}");
        }
        assert_eq!(
            budget.audio_dry_everywhere(t0 + secs(5.0)).map(|c| c.to),
            Some(0),
            "a third"
        );
    }

    #[test]
    fn the_default_is_one_tile_down_to_none_and_back() {
        let t0 = Instant::now() + secs(2.0);
        let mut budget = TileBudget::new(MAX_TILES, t0 - secs(2.0));
        assert_eq!(budget.budget(), 1);
        let change = breaks_up(&mut budget, t0);
        assert_eq!((change.from, change.to), (1, 0));
        let change = budget.tick(t0 + secs(10.0), 0, false, false).expect("an add");
        assert_eq!((change.from, change.to), (0, 1));
        assert_eq!(budget.tick(t0 + secs(30.0), 1, false, false), None, "one is the most");
    }

    // The rest run the budget at two tiles: it works for more than the one
    // the app shows.
    #[test]
    fn it_starts_at_the_most_and_holds_while_clean() {
        let t0 = Instant::now();
        let mut budget = TileBudget::new(2, t0);
        assert_eq!(budget.budget(), 2);
        for n in 0..100 {
            assert_eq!(budget.tick(t0 + secs(n as f64 * 0.25), 2, false, false), None);
        }
        assert_eq!(budget.budget(), 2);
    }

    #[test]
    fn audio_that_keeps_running_dry_drops_one_tile_then_waits() {
        let t0 = Instant::now() + secs(2.0);
        let mut budget = TileBudget::new(2, t0 - secs(2.0));
        let change = breaks_up(&mut budget, t0 + secs(1.0));
        assert_eq!((change.from, change.to, change.reason), (2, 1, Reason::AudioDry));
        assert_eq!(budget.audio_dry_everywhere(t0 + secs(2.0)), None, "settling");
        let change = budget.audio_dry_everywhere(t0 + secs(3.6)).expect("the next drop");
        assert_eq!(change.to, 0);
        assert_eq!(
            budget.audio_dry_everywhere(t0 + secs(10.0)),
            None,
            "nothing left to drop"
        );
    }

    #[test]
    fn video_trouble_on_every_tile_drops_after_two_seconds() {
        let t0 = Instant::now();
        let mut budget = TileBudget::new(2, t0);
        assert_eq!(budget.tick(t0, 2, true, false), None);
        assert_eq!(budget.tick(t0 + secs(1.9), 2, true, false), None);
        let change = budget.tick(t0 + secs(2.0), 2, true, false).expect("a drop");
        assert_eq!((change.to, change.reason), (1, Reason::Video));
        // Trouble that breaks off starts over.
        assert_eq!(budget.tick(t0 + secs(5.0), 1, true, false), None);
        assert_eq!(budget.tick(t0 + secs(6.0), 1, false, false), None);
        assert_eq!(budget.tick(t0 + secs(6.5), 1, true, false), None);
        assert_eq!(budget.tick(t0 + secs(8.0), 1, true, false), None);
        assert_eq!(budget.tick(t0 + secs(8.5), 1, true, false).map(|c| c.to), Some(0));
    }

    #[test]
    fn trouble_with_no_tile_shown_moves_nothing() {
        let t0 = Instant::now();
        let mut budget = TileBudget::new(2, t0);
        assert_eq!(budget.tick(t0, 0, true, false), None);
        assert_eq!(budget.tick(t0 + secs(5.0), 0, true, false), None);
        assert_eq!(budget.budget(), 2);
    }

    #[test]
    fn a_tile_comes_back_after_ten_clean_seconds() {
        let t0 = Instant::now() + secs(2.0);
        let mut budget = TileBudget::new(2, t0 - secs(2.0));
        breaks_up(&mut budget, t0);
        assert_eq!(budget.tick(t0 + secs(9.9), 1, false, false), None);
        let change = budget.tick(t0 + secs(10.0), 1, false, false).expect("an add");
        assert_eq!((change.from, change.to, change.reason), (1, 2, Reason::Clean));
    }

    #[test]
    fn trouble_of_one_members_own_delays_an_add() {
        let t0 = Instant::now() + secs(2.0);
        let mut budget = TileBudget::new(2, t0 - secs(2.0));
        breaks_up(&mut budget, t0);
        assert_eq!(budget.tick(t0 + secs(9.0), 1, false, true), None, "a tile stalled");
        assert_eq!(
            budget.tick(t0 + secs(18.9), 1, false, false),
            None,
            "clean again for 9.9 s"
        );
        assert_eq!(budget.tick(t0 + secs(19.0), 1, false, false).map(|c| c.to), Some(2));
    }

    #[test]
    fn a_failed_add_holds_thirty_seconds_and_doubles() {
        let t0 = Instant::now() + secs(2.0);
        let mut budget = TileBudget::new(2, t0 - secs(2.0));
        breaks_up(&mut budget, t0);
        let added = t0 + secs(10.0);
        budget.tick(added, 1, false, false).expect("an add");
        // The add fails within 12 s.
        let failed = added + secs(5.0);
        breaks_up(&mut budget, failed);
        assert_eq!(budget.tick(failed + secs(29.0), 1, false, false), None, "held");
        let added = failed + secs(30.0);
        assert_eq!(budget.tick(added, 1, false, false).map(|c| c.to), Some(2));
        let failed = added + secs(3.0);
        breaks_up(&mut budget, failed);
        assert_eq!(budget.tick(failed + secs(59.0), 1, false, false), None, "doubled");
        assert!(budget.tick(failed + secs(60.0), 1, false, false).is_some());
    }

    #[test]
    fn one_tile_is_an_acceptable_maximum() {
        let t0 = Instant::now();
        let mut budget = TileBudget::new(1, t0);
        assert_eq!(budget.budget(), 1);
        assert_eq!(
            budget.tick(t0 + secs(30.0), 1, false, false),
            None,
            "never past the most"
        );
        assert_eq!(breaks_up(&mut budget, t0 + secs(33.0)).to, 0);
    }

    fn frames(trouble: &mut WatchTrouble, t0: Instant, from: f64, to: f64, late: impl Fn(f64) -> f64) {
        let mut t = from;
        while t < to {
            let pts = (t * 1e6) as u64;
            trouble.frame(t0 + secs(t + late(t)), pts);
            t += 1.0 / 30.0;
        }
    }

    #[test]
    fn frames_on_time_are_no_trouble() {
        let t0 = Instant::now();
        let mut trouble = WatchTrouble::new(t0);
        frames(&mut trouble, t0, 0.0, 5.0, |_| 0.010);
        assert!(!trouble.troubled(t0 + secs(5.0)));
    }

    #[test]
    fn frames_late_for_half_a_second_are_trouble() {
        let t0 = Instant::now();
        let mut trouble = WatchTrouble::new(t0);
        frames(&mut trouble, t0, 0.0, 2.0, |_| 0.0);
        frames(&mut trouble, t0, 2.0, 2.3, |_| 0.4);
        assert!(!trouble.troubled(t0 + secs(2.7)), "late, but not for long yet");
        frames(&mut trouble, t0, 2.3, 3.0, |_| 0.4);
        assert!(trouble.troubled(t0 + secs(3.4)));
        frames(&mut trouble, t0, 3.0, 4.0, |_| 0.0);
        assert!(!trouble.troubled(t0 + secs(4.0)), "on time again");
    }

    #[test]
    fn a_skipped_group_is_trouble_for_two_seconds() {
        let t0 = Instant::now();
        let mut trouble = WatchTrouble::new(t0);
        frames(&mut trouble, t0, 0.0, 1.0, |_| 0.0);
        // The next frame arrives 0.1 s later but is stamped 1 s later.
        trouble.frame(t0 + secs(1.1), 2_000_000);
        assert!(trouble.troubled(t0 + secs(1.2)));
        assert!(!trouble.troubled(t0 + secs(3.2)));
    }

    #[test]
    fn a_pause_is_not_trouble() {
        let t0 = Instant::now();
        let mut trouble = WatchTrouble::new(t0);
        frames(&mut trouble, t0, 0.0, 1.0, |_| 0.0);
        // Camera off for 5 s, back on with a fresh offset.
        frames(&mut trouble, t0, 6.0, 8.0, |_| 0.7);
        assert!(!trouble.troubled(t0 + secs(8.7)));
    }

    #[test]
    fn clocks_drifting_apart_are_not_late() {
        let t0 = Instant::now();
        let mut watch = WatchTrouble::new(t0);
        // 15 fps for ten minutes; the sender's clock runs 1 ms/s slow, so
        // each frame arrives that much later against its timestamp.
        for n in 0..9_000u64 {
            let at = t0 + Duration::from_micros(n * 66_667);
            let pts = n * 66_667 - n * 66_667 / 1_000;
            watch.frame(at, pts);
        }
        assert!(
            !watch.troubled(t0 + Duration::from_secs(600)),
            "600 ms of drift, all of it slow"
        );
    }
}
