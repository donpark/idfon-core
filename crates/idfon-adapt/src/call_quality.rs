//! What a 1:1 call tells the person in it about its quality: nothing while it
//! is fine, "Poor connection", or "Video improving…".
//!
//! It judges only what this side receives, from two facts:
//! - the rate the other side says it encodes its video at (crate::video_rate's,
//!   told five times a second). A picture is poor when that stays under
//!   [`POOR_BPS`]. A picture that was poor keeps saying so, as "improving",
//!   until the rate is back near the top or stops rising: a climb takes the
//!   better part of a minute, and a poor picture nobody explains reads as how
//!   the app looks (a real call, 2026-12-22).
//! - audio that ran dry while the other side was talking. A quiet far side
//!   sends a declared pause and never counts.
//!
//! The rate also falls in a healthy call, to twice what a still picture needs,
//! but for that never under 275 kbps (`video_rate`'s `LOW_CAP_FLOOR` on the
//! 200 kbps rung), and no call starts under 450. So a rate under [`POOR_BPS`]
//! is the path's doing. At 300 a good 90-minute call read as poor 17 times.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A picture encoded under this looks poor full screen, and only the path
/// brings a rate this low.
pub const POOR_BPS: u64 = 250_000;
/// Where a call's video starts. Under it while the audio breaks up, the
/// picture is down for the same reason, so its way back up is said too.
const START_BPS: u64 = 450_000;
/// Trouble shorter than this is not worth a word.
const POOR_AFTER: Duration = Duration::from_secs(5);
/// A dropout under this passes unheard: half of the 663 in our logged calls
/// (2026-12-03 to -22) lasted 17 ms or less, in calls that sounded fine.
const HEARD: Duration = Duration::from_millis(40);
/// Audio is poor when this much of it, in at least two dropouts, went missing
/// within [`DRY_WINDOW`]. One dropout is a hiccup.
const DRY_LOST: Duration = Duration::from_millis(300);
const DRY_WINDOW: Duration = Duration::from_secs(15);
/// Audio is clean again after this long without a dropout.
const DRY_CLEAR: Duration = Duration::from_secs(10);
/// Words stay this long at least: a flicker nags.
const SHOWN: Duration = Duration::from_secs(5);
/// A new high is this much over the last: the climb is 8% a second, 2% near
/// the top.
const STEP_UP: f64 = 1.1;
/// Under this share of the last high, the climb starts over.
const FELL: f64 = 0.7;
/// No new high for this long: the picture stopped improving. Climbs on real
/// calls paused for up to about this long; at 10 s the words blinked.
const STALLED: Duration = Duration::from_secs(15);
/// From the bottom, the rate has to double before it counts as improving: a
/// path that stays bad lets it up a little, again and again.
const DOUBLED: f64 = 2.0;
/// A climb is a poor picture's way back when it starts this soon after: the
/// rate can wait a while before it climbs, and a later climb is the scene's.
const CARRIED: Duration = Duration::from_secs(60);
/// This share of the top rung is full quality.
const FULL: f64 = 0.9;
/// A rate unheard for this long is no video.
const UNHEARD: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    /// Nothing to say.
    Fine,
    Poor,
    /// The picture was poor and is on its way back.
    Improving,
}

/// Their video's rate, from the first time it is heard to when it goes.
#[derive(Debug)]
struct Video {
    heard_at: Instant,
    bps: u64,
    full_bps: u64,
    /// Under [`POOR_BPS`] since.
    low_since: Option<Instant>,
    /// The least since the picture was last fine.
    least: u64,
    /// The last high, and when it was reached by climbing.
    high: u64,
    rose_at: Option<Instant>,
    /// The picture was last poor then, and has not been back since.
    poor_at: Option<Instant>,
}

/// One call's quality. Feed it with [`Self::video`] and [`Self::audio_dry`];
/// [`Self::now`] says what to show.
#[derive(Debug)]
pub struct CallQuality {
    shown: Quality,
    shown_at: Option<Instant>,
    video: Option<Video>,
    /// The audible dropouts of the last [`DRY_WINDOW`]: when, and how long.
    dry: VecDeque<(Instant, Duration)>,
}

impl Default for CallQuality {
    fn default() -> Self {
        Self::new()
    }
}

impl CallQuality {
    pub const fn new() -> Self {
        Self {
            shown: Quality::Fine,
            shown_at: None,
            video: None,
            dry: VecDeque::new(),
        }
    }

    /// Their video goes out at `bps` of at most `full_bps`. Say it several
    /// times a second while their picture shows.
    pub fn video(&mut self, now: Instant, bps: u64, full_bps: u64) {
        let video = self.video.get_or_insert(Video {
            heard_at: now,
            bps,
            full_bps,
            low_since: None,
            least: bps,
            high: bps,
            rose_at: None,
            poor_at: None,
        });
        (video.heard_at, video.bps, video.full_bps) = (now, bps, full_bps);
        let was_low = video.low_since.is_some();
        video.low_since = (bps < POOR_BPS).then(|| video.low_since.unwrap_or(now));
        video.least = video.least.min(bps);
        if (bps as f64) < video.high as f64 * FELL {
            (video.high, video.rose_at) = (bps, None);
        } else if bps as f64 >= video.high as f64 * STEP_UP {
            (video.high, video.rose_at) = (bps, Some(now));
        } else if was_low && video.low_since.is_none() {
            // Over the line on a smaller step: that is a climb too.
            video.rose_at = Some(now);
        }
    }

    /// Their picture is gone: camera off, or frames stopped.
    pub fn no_video(&mut self) {
        self.video = None;
    }

    /// Their audio ran dry for `quiet` while they were talking.
    pub fn audio_dry(&mut self, now: Instant, quiet: Duration) {
        if quiet >= HEARD {
            self.dry.push_back((now, quiet));
        }
    }

    /// What [`Self::now`] last said.
    pub fn shown(&self) -> Quality {
        self.shown
    }

    /// What to show now.
    pub fn now(&mut self, now: Instant) -> Quality {
        if self
            .video
            .as_ref()
            .is_some_and(|video| now.saturating_duration_since(video.heard_at) >= UNHEARD)
        {
            self.video = None;
        }
        let want = self.judge(now);
        let kept = self
            .shown_at
            .is_some_and(|at| self.shown != Quality::Fine && now.saturating_duration_since(at) < SHOWN);
        // Words about a picture go with the picture.
        let gone = self.shown == Quality::Improving && self.video.is_none();
        if want != self.shown && (!kept || gone) {
            if self.shown == Quality::Poor {
                // Clean again: the dropouts that said so are spent.
                self.dry.clear();
            }
            (self.shown, self.shown_at) = (want, Some(now));
        }
        if self.shown == Quality::Fine {
            if let Some(video) = &mut self.video {
                video.least = video.bps;
            }
        }
        self.shown
    }

    /// What it judged by, for the log: their video's rate, and the audio
    /// lost to dropouts one can hear.
    pub fn facts(&self) -> (Option<u64>, Duration) {
        (
            self.video.as_ref().map(|video| video.bps),
            self.dry.iter().map(|(_, quiet)| *quiet).sum(),
        )
    }

    fn judge(&mut self, now: Instant) -> Quality {
        let since = |at: Instant| now.saturating_duration_since(at);
        while self.dry.front().is_some_and(|(at, _)| since(*at) >= DRY_WINDOW) {
            self.dry.pop_front();
        }
        let audio = if self.shown == Quality::Poor {
            self.dry.back().is_some_and(|(at, _)| since(*at) < DRY_CLEAR)
        } else {
            self.dry.len() >= 2 && self.dry.iter().map(|(_, quiet)| *quiet).sum::<Duration>() >= DRY_LOST
        };
        let Some(video) = &mut self.video else {
            return if audio { Quality::Poor } else { Quality::Fine };
        };
        let rising = video.rose_at.is_some_and(|at| since(at) < STALLED)
            && (video.bps >= POOR_BPS || video.bps as f64 >= video.least as f64 * DOUBLED);
        // A climb that falls back is poor at once: it never read as fine.
        let improving = self.shown == Quality::Improving;
        let low = video.low_since.is_some_and(|at| improving || since(at) >= POOR_AFTER) && !rising;
        if low || (audio && video.bps < START_BPS) {
            video.poor_at = Some(now);
        } else if video.bps as f64 >= video.full_bps as f64 * FULL {
            video.poor_at = None;
        }
        let was_poor = video.poor_at.is_some_and(|at| improving || since(at) < CARRIED);
        if audio || low {
            Quality::Poor
        } else if was_poor && rising {
            Quality::Improving
        } else {
            Quality::Fine
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_BPS: u64 = 2_000_000;

    /// A call in time: each step is 100 ms, as the viewer's loop runs.
    struct Call {
        quality: CallQuality,
        at: Instant,
        /// Every change of what is shown: seconds in, and to what.
        shown: Vec<(f64, Quality)>,
        seconds: f64,
    }

    impl Call {
        fn new() -> Self {
            Self {
                quality: CallQuality::new(),
                at: Instant::now(),
                shown: Vec::new(),
                seconds: 0.0,
            }
        }

        fn step(&mut self, bps: Option<u64>) {
            self.at += Duration::from_millis(100);
            self.seconds += 0.1;
            if let Some(bps) = bps {
                self.quality.video(self.at, bps, FULL_BPS);
            }
            let last = self.shown.last().map_or(Quality::Fine, |(_, quality)| *quality);
            let now = self.quality.now(self.at);
            if now != last {
                self.shown.push((self.seconds, now));
            }
        }

        fn hold(&mut self, bps: Option<u64>, seconds: u32) {
            for _ in 0..seconds * 10 {
                self.step(bps);
            }
        }

        /// The rate climbs as `video_rate` lets it: 8% a second.
        fn climb(&mut self, from: u64, to: u64) {
            let mut bps = from as f64;
            while bps < to as f64 {
                self.step(Some(bps as u64));
                bps *= 1.08_f64.powf(0.1);
            }
            self.step(Some(to));
        }

        fn dry(&mut self, ms: u64) {
            self.quality.audio_dry(self.at, Duration::from_millis(ms));
        }

        fn words(&self) -> Vec<Quality> {
            self.shown.iter().map(|(_, quality)| *quality).collect()
        }
    }

    #[test]
    fn a_normal_start_says_nothing() {
        let mut call = Call::new();
        call.climb(450_000, FULL_BPS);
        call.hold(Some(FULL_BPS), 60);
        assert_eq!(call.words(), []);
    }

    #[test]
    fn a_still_picture_says_nothing() {
        // The least a healthy path's rate rests at (`video_rate`'s cap on
        // the 200 kbps rung): a good 90-minute call did 17 times.
        let mut call = Call::new();
        call.hold(Some(FULL_BPS), 10);
        call.hold(Some(275_000), 60);
        call.climb(275_000, FULL_BPS);
        assert_eq!(call.words(), []);
    }

    #[test]
    fn a_short_dip_says_nothing() {
        let mut call = Call::new();
        call.hold(Some(FULL_BPS), 10);
        call.hold(Some(120_000), 4);
        call.climb(300_000, FULL_BPS);
        assert_eq!(call.words(), []);
    }

    #[test]
    fn a_poor_picture_says_so_until_it_is_back() {
        let mut call = Call::new();
        call.hold(Some(FULL_BPS), 10);
        call.hold(Some(100_000), 30);
        call.climb(100_000, FULL_BPS);
        call.hold(Some(FULL_BPS), 30);
        assert_eq!(call.words(), [Quality::Poor, Quality::Improving, Quality::Fine]);
        assert!((14.9..15.3).contains(&call.shown[0].0), "{:?}", call.shown);
        // Said until the rate is back to 90%, 30-odd seconds of climb.
        assert!((70.0..80.0).contains(&call.shown[2].0), "{:?}", call.shown);
    }

    #[test]
    fn improving_ends_where_the_path_tops_out() {
        let mut call = Call::new();
        call.hold(Some(100_000), 20);
        call.climb(100_000, 700_000);
        let topped = call.seconds;
        call.hold(Some(700_000), 60);
        assert_eq!(call.words(), [Quality::Poor, Quality::Improving, Quality::Fine]);
        assert!(call.shown[2].0 - topped <= 15.2, "{:?} {topped}", call.shown);
    }

    #[test]
    fn a_path_that_stays_bad_never_claims_to_improve() {
        let mut call = Call::new();
        for _ in 0..10 {
            call.climb(100_000, 180_000);
            call.hold(Some(100_000), 3);
        }
        assert_eq!(call.words(), [Quality::Poor]);
    }

    #[test]
    fn a_climb_that_falls_back_is_poor_again_without_a_fine_between() {
        let mut call = Call::new();
        call.hold(Some(100_000), 20);
        call.climb(100_000, 600_000);
        call.hold(Some(100_000), 20);
        assert_eq!(call.words(), [Quality::Poor, Quality::Improving, Quality::Poor]);
    }

    #[test]
    fn the_words_about_a_picture_go_with_it() {
        let mut call = Call::new();
        call.hold(Some(100_000), 20);
        call.climb(100_000, 600_000);
        call.quality.no_video();
        call.hold(None, 1);
        assert_eq!(call.words(), [Quality::Poor, Quality::Improving, Quality::Fine]);
        // Back on: a new picture, with no poor one behind it.
        call.climb(450_000, FULL_BPS);
        assert_eq!(call.words().len(), 3);
    }

    #[test]
    fn a_word_missed_changes_nothing_and_a_lost_rate_is_no_video() {
        let mut call = Call::new();
        call.hold(Some(100_000), 20);
        call.hold(None, 2);
        call.hold(Some(100_000), 5);
        assert_eq!(call.words(), [Quality::Poor]);
        call.hold(None, 5);
        assert_eq!(call.words(), [Quality::Poor, Quality::Fine]);
    }

    #[test]
    fn breaking_up_is_heard_dropouts_not_clicks() {
        let mut call = Call::new();
        // Clicks nobody hears, and one hiccup.
        for _ in 0..30 {
            call.dry(17);
            call.hold(None, 1);
        }
        call.dry(800);
        call.hold(None, 20);
        assert_eq!(call.words(), []);
        // Three words lost within a few seconds; clean 10 s later.
        for _ in 0..3 {
            call.dry(150);
            call.hold(None, 2);
        }
        let last = call.seconds - 2.0;
        call.hold(None, 30);
        assert_eq!(call.words(), [Quality::Poor, Quality::Fine]);
        assert!(
            (9.8..10.3).contains(&(call.shown[1].0 - last)),
            "{:?} {last}",
            call.shown
        );
    }

    #[test]
    fn breaking_up_wins_over_an_improving_picture() {
        let mut call = Call::new();
        call.hold(Some(100_000), 20);
        call.climb(100_000, 400_000);
        call.dry(200);
        call.dry(200);
        call.climb(400_000, 900_000);
        assert_eq!(call.words()[..3], [Quality::Poor, Quality::Improving, Quality::Poor]);
    }

    #[test]
    fn a_picture_that_fell_with_the_audio_is_said_until_it_is_back() {
        // The real call of 2026-12-22: audio broke up, the rate fell to
        // 288 kbps, and the climb back went unsaid.
        let mut call = Call::new();
        call.hold(Some(FULL_BPS), 10);
        call.dry(200);
        call.dry(200);
        call.hold(Some(288_000), 8);
        call.climb(288_000, FULL_BPS);
        assert_eq!(call.words(), [Quality::Poor, Quality::Improving, Quality::Fine]);
        // The climb may wait: said as soon as it starts.
        let mut call = Call::new();
        call.dry(200);
        call.dry(200);
        call.hold(Some(288_000), 20);
        call.climb(288_000, FULL_BPS);
        assert_eq!(
            call.words(),
            [Quality::Poor, Quality::Fine, Quality::Improving, Quality::Fine]
        );
        // A climb long after is the scene's, not the way back.
        let mut call = Call::new();
        call.dry(200);
        call.dry(200);
        call.hold(Some(288_000), 90);
        call.climb(288_000, FULL_BPS);
        assert_eq!(call.words(), [Quality::Poor, Quality::Fine]);
        // A still picture under broken audio has nowhere to climb back to.
        let mut call = Call::new();
        call.hold(Some(275_000), 10);
        call.dry(200);
        call.dry(200);
        call.hold(Some(275_000), 30);
        assert_eq!(call.words(), [Quality::Poor, Quality::Fine]);
    }

    #[test]
    fn words_stay_long_enough_to_read() {
        let mut call = Call::new();
        for _ in 0..20 {
            call.hold(Some(100_000), 6);
            call.hold(Some(260_000), 1);
            call.hold(Some(1_000_000), 1);
        }
        let short = call
            .shown
            .windows(2)
            .find(|pair| pair[1].0 - pair[0].0 < 4.9 && pair[0].1 != Quality::Fine);
        assert_eq!(short, None, "{:?}", call.shown);
    }
}
