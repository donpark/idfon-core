//! A/V sync clock: video frames present against the audio playout clock.
//!
//! Audio playout lags the wire (decoder latency budget + PacedPlayback
//! prebuffer + sink buffer ≈ 80–130 ms) while video renders on arrival, so
//! without a gate the picture leads the lips. The audio receive loop anchors
//! the pair (media pts, wall due) at every playback write; the video loop
//! delays early frames to the anchor (up to a cap) and shows late ones at once.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// An audio playout anchor: media at `audio_pts_us` reaches the speaker at
/// `audio_due`.
#[derive(Clone, Copy)]
struct Anchor {
    audio_pts_us: u64,
    audio_due: Instant,
}

/// One call's A/V clock: the latest audio playout anchor of the call's 1:1
/// leg, which the call's video loop presents against. Each call has its own,
/// so a held call's audio cannot move another call's picture.
pub(crate) struct Clock {
    anchor: Mutex<Option<Anchor>>,
}

/// The longest a video frame waits for the audio clock. Audio buffered deeper
/// than this (the sink allows 400 ms after stalls) leaves the picture that
/// much ahead of the lips rather than further behind the wire.
const WAIT_CAP: Duration = Duration::from_millis(250);

impl Clock {
    pub(crate) const fn new() -> Self {
        Self {
            anchor: Mutex::new(None),
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Anchor>> {
        self.anchor.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Forget the anchor (leg start). Without one, video presents on
    /// arrival — the pre-sync behavior.
    pub(crate) fn reset(&self) {
        *self.slot() = None;
    }

    /// Record that audio stamped `pts_us` reaches the speaker at
    /// `now + playout_delay`.
    pub(crate) fn anchor_audio(&self, pts_us: u64, playout_delay: Duration) {
        *self.slot() = Some(Anchor {
            audio_pts_us: pts_us,
            audio_due: Instant::now() + playout_delay,
        });
    }

    /// Audio played through this clock within `span`: its leg's audio
    /// flows (a member in a declared pause, or muted, does not anchor).
    pub(crate) fn heard_within(&self, span: Duration) -> bool {
        let now = Instant::now();
        self.slot()
            .as_ref()
            .is_some_and(|anchor| anchor.audio_due + span >= now)
    }

    /// Decide when a video frame stamped `pts_us` should present.
    ///
    /// WARNING: Regression Zone. A caller must not sleep on a
    /// [`Decision::Wait`] while frames keep arriving: the player hands frames
    /// over through a latest-frame slot, so the frames behind a sleeping
    /// caller are lost (video.rs holds early frames in a queue instead).
    ///
    /// WARNING: Regression Zone. The wait is continuous in the frame's due
    /// time: never switch from waiting to presenting at a threshold. Until
    /// 2026-12-02 a frame due beyond the cap presented at once and one due
    /// within it waited; with audio ~245 ms deep, jitter alternated the two,
    /// and each frame shown at once flushed the older held ones (10-15 fps on
    /// one side of a capped call). Late frames show too: dropping them freezes
    /// the picture when video trails audio by a steady offset. Check with
    /// `scripts/video-pair.sh --cap 62500`, several runs: 30 fps on both sides.
    pub(crate) fn decide(&self, pts_us: u64) -> Decision {
        let now = Instant::now();
        let Some(anchor) = *self.slot() else {
            return Decision::Present;
        };
        let due = if pts_us >= anchor.audio_pts_us {
            anchor.audio_due + Duration::from_micros(pts_us - anchor.audio_pts_us)
        } else {
            match anchor
                .audio_due
                .checked_sub(Duration::from_micros(anchor.audio_pts_us - pts_us))
            {
                Some(due) => due,
                // Before anything the clock can express: as late as it gets.
                None => return Decision::Present,
            }
        };
        if due > now {
            Decision::Wait(due.min(now + WAIT_CAP))
        } else {
            Decision::Present
        }
    }
}

/// What to do with a video frame stamped `pts_us`.
pub(crate) enum Decision {
    /// Due (or late, or no anchor): present now.
    Present,
    /// Early: present at the given instant, at most [`WAIT_CAP`] away.
    Wait(Instant),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_anchor_presents_immediately() {
        let clock = Clock::new();
        assert!(matches!(clock.decide(12_345), Decision::Present));
    }

    #[test]
    fn early_video_waits_for_the_audio_clock() {
        let clock = Clock::new();
        clock.anchor_audio(1_000, Duration::from_millis(100));
        // Video 10 ms of media after the anchored audio → due ~110 ms out.
        match clock.decide(11_000) {
            Decision::Wait(due) => {
                let out = due.duration_since(Instant::now());
                assert!(out <= Duration::from_millis(110), "{out:?}");
            }
            _ => panic!("expected Wait"),
        }
    }

    #[test]
    fn late_frame_shows_at_once() {
        let clock = Clock::new();
        clock.anchor_audio(1_000, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(300));
        assert!(matches!(clock.decide(1_000), Decision::Present));
    }

    #[test]
    fn a_far_due_frame_waits_only_the_cap() {
        let clock = Clock::new();
        // Audio claimed a 10 s future playout: wait the cap, never freeze.
        clock.anchor_audio(1_000, Duration::from_secs(10));
        match clock.decide(1_000) {
            Decision::Wait(due) => assert!(due <= Instant::now() + WAIT_CAP),
            Decision::Present => panic!("expected Wait"),
        }
    }

    /// Frames due just inside and just outside the cap all wait, in order:
    /// a switch to presenting at the cap flushed the held ones (2026-12-02).
    #[test]
    fn frames_near_the_cap_all_wait_in_order() {
        let clock = Clock::new();
        let mut last = Instant::now();
        for (i, depth_ms) in [245u64, 255, 240, 260, 248, 252].into_iter().enumerate() {
            let pts_us = 1_000_000 + i as u64 * 33_333;
            clock.anchor_audio(pts_us, Duration::from_millis(depth_ms));
            match clock.decide(pts_us) {
                Decision::Wait(due) => {
                    assert!(due >= last, "frame {i} would show before the one before it");
                    last = due;
                }
                Decision::Present => panic!("frame {i} at {depth_ms} ms presented at once"),
            }
            std::thread::sleep(Duration::from_millis(33));
        }
    }

    #[test]
    fn video_before_the_anchor_still_presents() {
        let clock = Clock::new();
        clock.anchor_audio(50_000, Duration::from_millis(100));
        // 49 ms of media before the anchored audio: due 51 ms out, a wait.
        assert!(matches!(clock.decide(1_000), Decision::Wait(_)));
    }

    #[test]
    fn each_call_has_its_own_clock() {
        let (held, focused) = (Clock::new(), Clock::new());
        held.anchor_audio(1_000, Duration::from_millis(100));
        assert!(matches!(held.decide(1_000), Decision::Wait(_)));
        assert!(
            matches!(focused.decide(1_000), Decision::Present),
            "another call's anchor is not this one's"
        );
    }
}
