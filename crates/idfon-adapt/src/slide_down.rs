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
//! - It always starts on the top rung (720p), and the publisher's rate at
//!   [`FIRST_START_BPS`](crate::video_rate::FIRST_START_BPS) or more
//!   ([`start_from`](crate::video_rate::start_from)), and moves down from
//!   there as fast as the link pushes back. Until 2026-12-13 a call whose
//!   last call with the contact settled on the lowest rung started there,
//!   at that call's rate: one bad call (a camera-off bug cut its rate to
//!   the floor) made the next start blurry at 100 kbps on 480p, and that
//!   call kept a low rate for the one after.
//! - On the top rung it leaves congestion to the publisher's rate. It drops
//!   to the lowest rung when frames run very late or skips repeat, when the
//!   audio runs dry [`DRY_SPELLS`] times within [`DRY_WINDOW`], or when the
//!   publisher's rate stays under the lowest rung's for [`THIN_FOR`]: below
//!   that the smaller picture looks better for the same bits. How fast it
//!   drops follows how hard the link pushed: a rate that falls under the
//!   lowest rung's within [`START_WINDOW`] of the start (from 450 kbps or
//!   more, so the start was a wrong guess) or deep under it
//!   ([`DEEP_THIN`]) drops after [`THIN_FOR_HARD`].
//! - On the lowest rung it climbs back once the rung has played cleanly for
//!   its hold and the publisher's rate has cleared the lowest rung's by
//!   [`ROOM`] for [`ROOM_FOR`]. The top rung then opens at that rate. A
//!   climb that fails within [`FAILED_WITHIN`] doubles the hold, up to
//!   [`MAX_HOLD`].
//!
//! The publisher's rate is the one it says it sends at (iroh-c-ffi's
//! `forward` track), not what arrives: an encoder sends under its target
//! (VideoToolbox 50-70%, OpenH264 about all of it), and the lowest rung
//! caps what arrives, so rules on what arrives either never climb or climb
//! into a stream they then call thin. They did that on a 500 kbps link in
//! the lab, every 20 s (docs/media-adaptation.md item 19). On the lowest
//! rung the publisher's rate is held to twice what that rung sends, but not
//! under [`ROOM`] times the rung's rate and a margin (`crate::video_rate`):
//! under that, the link pushed it down. Without the rate, neither rule fires.
//!
//! Lateness is measured as in `SlideUp`: each frame's receive time minus its
//! timestamp, less the smallest such difference seen on this path.
//!
//! Calls use it for 1:1 video since 2026-12-04 (group calls keep SlideUp:
//! with several viewers every rung keeps its configured rate). In the lab
//! it showed 720p for 95–100% of a call's first 5 s, where SlideUp, which
//! starts low on the relay a call opens on, showed it 0–34%. On
//! VideoToolbox it cost about the audio SlideUp did; in the lab OpenH264's
//! 720p keyframes still cost audio on 500 kbps links
//! (docs/media-adaptation.md item 19).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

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
/// The publisher's rate under the lowest rung's for this long drops to it.
const THIN_FOR: Duration = Duration::from_secs(5);
/// The rate thin for this long drops to the lowest rung when the link
/// pushed hard: thin from within [`START_WINDOW`] of the start, or under
/// [`DEEP_THIN`] of the lowest rung's rate. A blurry 720p is the picture the
/// drop is for, and a rate that fell that far says it will not come back
/// soon; [`THIN_FOR`] waits out a dip.
const THIN_FOR_HARD: Duration = Duration::from_millis(1_500);
/// The start of a call, during which thin is pushed hard.
const START_WINDOW: Duration = Duration::from_secs(10);
/// Under this share of the lowest rung's rate, thin is pushed hard.
const DEEP_THIN: f64 = 0.6;
/// The publisher's rate over the lowest rung's by this much, for
/// [`ROOM_FOR`], climbs back: a gap, so a climb does not land on a rate the
/// top rung drops at. On the lowest rung the publisher holds its rate to
/// twice what it sends but never under this (with a margin for its
/// hysteresis), so only the link's push-back keeps it under this.
///
/// WARNING: Regression Zone. Until 2026-12-17 nothing held the rate up to
/// this: VideoToolbox sends 55-70% of the lowest rung's 200 kbps, so twice
/// that sat at 220-280 kbps, around the 250 kbps this asks for, and a
/// viewer that dropped to the lowest rung stayed there until hang-up (4 of
/// 7 drops on real calls 12-13..12-17; one viewer watched 360p for 76 s of
/// an 84 s call after three short audio dropouts at its start). Check:
/// `video_rate`'s `the_lowest_rung_holds_the_rate_past_the_viewers_climb`,
/// and the simulator's `links 32 enc:vt` (500k-40ms, policer-600k).
pub const ROOM: f64 = 1.25;
const ROOM_FOR: Duration = Duration::from_secs(3);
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
    started_at: Instant,
    hold: Duration,
    unclean_at: Option<Instant>,
    anchor: Instant,
    baseline_us: Option<i64>,
    /// The path the baseline was measured on ([`SlideDown::set_path`]).
    path_generation: Option<u64>,
    last_frame: Option<(Instant, u64)>,
    skips: VecDeque<Instant>,
    dry: VecDeque<Instant>,
    thin_since: Option<Instant>,
    room_since: Option<Instant>,
    settle_until: Option<Instant>,
    /// When the top rung was climbed into, until the climb proves itself.
    climbed_at: Option<Instant>,
    settled: Option<usize>,
}

impl SlideDown {
    /// A policy for `rungs`, starting on the top rung.
    pub fn new(mut rungs: Vec<Rung>, now: Instant) -> Self {
        rungs.sort_by(|a, b| (a.bitrate, &a.name).cmp(&(b.bitrate, &b.name)));
        let target = rungs.len().saturating_sub(1);
        Self {
            rungs,
            target,
            playing: None,
            landed_at: None,
            entered_at: now,
            started_at: now,
            hold: BASE_HOLD,
            unclean_at: None,
            anchor: now,
            baseline_us: None,
            path_generation: None,
            last_frame: None,
            skips: VecDeque::new(),
            dry: VecDeque::new(),
            thin_since: None,
            room_since: None,
            settle_until: None,
            climbed_at: None,
            settled: None,
        }
    }

    /// Why it started where it did: always the top rung.
    pub fn start_reason(&self) -> &'static str {
        "top"
    }

    /// The ladder, lowest bitrate first.
    pub fn rungs(&self) -> &[Rung] {
        &self.rungs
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

    /// The path the frames ride, as a value that changes with it.
    ///
    /// WARNING: Regression Zone. Lateness counts from the fastest frame on
    /// this path, so a new path starts it over, as in `SlideUp`. Until
    /// 2026-12-23 it did not: a call that moved from Wi-Fi to a path 200 ms
    /// slower read every later frame as late, and one that had dropped to the
    /// lowest rung stayed there until hang-up, whatever rate the publisher
    /// reached. Check: `a_slower_path_does_not_hold_the_lowest_rung`.
    pub fn set_path(&mut self, generation: u64, now: Instant) {
        let known = self.path_generation.replace(generation);
        if known.is_some_and(|known| known != generation) {
            self.baseline_us = None;
            // What played cleanly has to show it on this path too.
            self.unclean_at = Some(now);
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
            while self
                .skips
                .front()
                .is_some_and(|at| now.duration_since(*at) > SKIP_WINDOW)
            {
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

    /// Takes the rate the publisher sends at, if known: drops a thin top rung,
    /// climbs back from the lowest one when there is room.
    pub fn tick(&mut self, now: Instant, sending: Option<u64>) -> Option<Step> {
        if self.playing == Some(self.target)
            && self
                .landed_at
                .is_some_and(|at| now.saturating_duration_since(at) >= SETTLED)
        {
            self.settled = Some(self.target);
            if self
                .climbed_at
                .is_some_and(|at| now.saturating_duration_since(at) >= FAILED_WITHIN)
            {
                self.climbed_at = None;
                self.hold = BASE_HOLD;
            }
        }
        let low = self.rungs.first().and_then(|rung| rung.bitrate);
        if self.target > 0 {
            let landed = self
                .landed_at
                .is_some_and(|at| now.saturating_duration_since(at) >= SETTLE);
            let (Some(sending), Some(low)) = (sending, low) else {
                self.thin_since = None;
                return None;
            };
            if !landed || sending >= low {
                self.thin_since = None;
                return None;
            }
            let since = *self.thin_since.get_or_insert(now);
            let hard = since.saturating_duration_since(self.started_at) < START_WINDOW
                || (sending as f64) < low as f64 * DEEP_THIN;
            let thin_for = if hard { THIN_FOR_HARD } else { THIN_FOR };
            if now.duration_since(since) >= thin_for {
                return self.drop_low(now, "thin");
            }
            return None;
        }
        self.climb(now, sending, low)
    }

    fn climb(&mut self, now: Instant, sending: Option<u64>, low: Option<u64>) -> Option<Step> {
        let top = self.top();
        if top == 0 || self.playing != Some(0) || self.settle_until.is_some_and(|until| now < until) {
            return None;
        }
        let room = matches!((sending, low), (Some(sending), Some(low)) if sending as f64 >= ROOM * low as f64);
        if !room {
            self.room_since = None;
            return None;
        }
        let room_since = *self.room_since.get_or_insert(now);
        if now.saturating_duration_since(room_since) < ROOM_FOR {
            return None;
        }
        let clean_since = self.landed_at?.max(self.unclean_at.unwrap_or(self.anchor));
        if now.saturating_duration_since(clean_since) < self.hold {
            return None;
        }
        if !self
            .last_frame
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < FRESH)
        {
            return None;
        }
        self.climbed_at = Some(now);
        Some(self.move_to(now, top, "room"))
    }

    fn drop_low(&mut self, now: Instant, reason: &'static str) -> Option<Step> {
        if self.target == 0 {
            return None;
        }
        if self.settle_until.is_some_and(|until| now < until) && reason != "very late" {
            return None;
        }
        let failed = self
            .climbed_at
            .is_some_and(|at| now.saturating_duration_since(at) < FAILED_WITHIN)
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
        self.room_since = None;
        self.landed_at = (self.playing == Some(to)).then_some(now);
        Step {
            from,
            to,
            reason,
            late: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn ladder() -> Vec<Rung> {
        [("low", 200_000), ("medium", 700_000), ("high", 2_000_000)]
            .into_iter()
            .map(|(name, bps)| Rung {
                name: name.into(),
                bitrate: Some(bps),
            })
            .collect()
    }

    /// Play `rung` with frames every 33 ms and the publisher sending at
    /// `sending` every 100 ms for `seconds`, returning the first step.
    fn play(abr: &mut SlideDown, from: Instant, seconds: u64, sending: Option<u64>) -> Option<(Instant, Step)> {
        for ms in (0..seconds * 1_000).step_by(33) {
            let now = from + MS * ms as u32;
            let name = abr.target_name().to_owned();
            abr.set_playing(Some(&name), now);
            let pts = now.duration_since(abr.anchor).as_micros() as u64;
            if let Some(step) = abr.frame(now, pts) {
                return Some((now, step));
            }
            if ms % 99 == 0 {
                if let Some(step) = abr.tick(now, sending) {
                    return Some((now, step));
                }
            }
        }
        None
    }

    #[test]
    fn it_starts_on_the_top_rung() {
        let now = Instant::now();
        let abr = SlideDown::new(ladder(), now);
        assert_eq!((abr.target_name(), abr.start_reason()), ("high", "top"));
    }

    /// A policy that dropped to the lowest rung on a thin stream, and when.
    fn on_the_lowest_rung(now: Instant) -> (SlideDown, Instant) {
        let mut abr = SlideDown::new(ladder(), now);
        let (at, step) = play(&mut abr, now, 30, Some(150_000)).expect("drop");
        assert_eq!(step.to, 0);
        (abr, at)
    }

    #[test]
    fn a_full_stream_stays_on_top() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now);
        assert_eq!(play(&mut abr, now, 30, Some(600_000)), None);
        assert_eq!(abr.settled_name(), Some("high"));
    }

    #[test]
    fn without_the_publishers_rate_it_holds_its_rung() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now);
        assert_eq!(play(&mut abr, now, 30, None), None);
        let (mut abr, at) = on_the_lowest_rung(now);
        assert_eq!(play(&mut abr, at, 60, None), None);
    }

    #[test]
    fn a_stream_thin_from_the_start_drops_soon() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now);
        let (at, step) = play(&mut abr, now, 30, Some(150_000)).expect("drop");
        assert_eq!((step.to, step.reason), (0, "thin"));
        let after = at.duration_since(now);
        assert!(
            after >= THIN_FOR_HARD + SETTLE && after < THIN_FOR_HARD + SETTLE + MS * 300,
            "{after:?}"
        );
    }

    #[test]
    fn later_a_thin_stream_drops_after_a_while_unless_deep_under() {
        for (sending, thin_for) in [(150_000, THIN_FOR), (100_000, THIN_FOR_HARD)] {
            let now = Instant::now();
            let mut abr = SlideDown::new(ladder(), now);
            assert_eq!(play(&mut abr, now, 15, Some(600_000)), None);
            let thin = now + MS * 15_000;
            let (at, step) = play(&mut abr, thin, 30, Some(sending)).expect("drop");
            assert_eq!((step.to, step.reason), (0, "thin"));
            let after = at.duration_since(thin);
            assert!(after >= thin_for && after < thin_for + MS * 300, "{sending}: {after:?}");
        }
    }

    #[test]
    fn one_or_two_dry_spells_leave_the_rate_to_handle_it() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now);
        assert_eq!(abr.audio_dry(now + MS * 1_000), None);
        assert_eq!(abr.audio_dry(now + MS * 3_000), None);
        assert_eq!(abr.audio_dry(now + MS * 14_000), None, "the first two aged out");
        assert_eq!(abr.audio_dry(now + MS * 15_000), None);
        let step = abr.audio_dry(now + MS * 16_000).expect("third within 10 s");
        assert_eq!((step.to, step.reason), (0, "audio dry"));
    }

    #[test]
    fn the_lowest_rung_climbs_back_with_room_and_a_failed_climb_waits_longer() {
        let (mut abr, now) = on_the_lowest_rung(Instant::now());
        // Over the lowest rung's rate, but not by enough: a climb would land
        // where the top rung drops.
        assert_eq!(play(&mut abr, now, 20, Some(240_000)), None);
        let t1 = now + MS * 20_000;
        let (at, step) = play(&mut abr, t1, 20, Some(260_000)).expect("climb");
        assert_eq!((step.to, step.reason), (2, "room"));
        // Clean already; room for ROOM_FOR.
        let after = at.duration_since(t1);
        assert!(after >= ROOM_FOR && after < ROOM_FOR + MS * 300, "{after:?}");
        // The climb fails: thin on top.
        let (at, step) = play(&mut abr, at, 20, Some(150_000)).expect("drop");
        assert_eq!(step.to, 0);
        let (again, _) = play(&mut abr, at, 60, Some(260_000)).expect("climb again");
        assert!(
            again.duration_since(at) >= BASE_HOLD * 2,
            "{:?}",
            again.duration_since(at)
        );
    }

    /// Every frame of a slower path is late against the old path's fastest:
    /// known as a new path, they are clean, and the call gets its picture
    /// back once the hold has passed there.
    #[test]
    fn a_slower_path_does_not_hold_the_lowest_rung() {
        // `play` with every frame `MS * 300` later, on path `generation`; the
        // first one follows the old path's last after that much silence.
        let slower = |abr: &mut SlideDown, from: Instant, generation: u64| {
            for ms in (330..60_000).step_by(33) {
                let now = from + MS * ms;
                let name = abr.target_name().to_owned();
                abr.set_playing(Some(&name), now);
                let pts = (now - MS * 300).duration_since(abr.anchor).as_micros() as u64;
                assert_eq!(abr.frame(now, pts), None);
                if ms % 99 == 0 {
                    abr.set_path(generation, now);
                    if let Some(step) = abr.tick(now, Some(600_000)) {
                        return Some((now, step));
                    }
                }
            }
            None
        };
        let dropped = || {
            let (mut abr, at) = on_the_lowest_rung(Instant::now());
            abr.set_path(1, at);
            assert_eq!(play(&mut abr, at, 5, Some(150_000)), None);
            (abr, at + MS * 5_000)
        };
        let (mut abr, at) = dropped();
        assert_eq!(slower(&mut abr, at, 1), None, "late on the same path is not clean");
        let (mut abr, at) = dropped();
        let (climbed, step) = slower(&mut abr, at, 2).expect("the climb");
        assert_eq!((step.to, step.reason), (2, "room"));
        let after = climbed.duration_since(at);
        assert!(after >= BASE_HOLD && after < BASE_HOLD + MS * 700, "{after:?}");
    }

    #[test]
    fn a_rate_between_the_lines_neither_drops_nor_climbs() {
        let now = Instant::now();
        let mut abr = SlideDown::new(ladder(), now);
        assert_eq!(play(&mut abr, now, 30, Some(220_000)), None, "the top rung stays");
        let (mut abr, at) = on_the_lowest_rung(now);
        assert_eq!(play(&mut abr, at, 30, Some(220_000)), None, "the lowest rung stays");
    }
}
