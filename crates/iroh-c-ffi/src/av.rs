//! A/V sync clock: video frames present against the audio playout clock.
//!
//! Audio playout lags the wire (decoder latency budget + PacedPlayback
//! prebuffer + sink buffer ≈ 80–130 ms) while video renders on arrival, so
//! without a gate the picture leads the lips. The audio receive loop anchors
//! the pair (media pts, wall due) at every playback write; the video loop
//! delays early frames to the anchor and drops frames too late to show.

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

/// How far ahead of its due time a video frame waits before presenting
/// anyway (audio stalled or anchor lost).
const WAIT_CAP: Duration = Duration::from_millis(250);
/// How late a video frame may present; beyond this it is stale and dropped.
const LATE_DROP: Duration = Duration::from_millis(250);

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

    /// Decide when a video frame stamped `pts_us` should present.
    ///
    /// WARNING: Regression Zone. A caller must not sleep on a
    /// [`Decision::Wait`] while frames keep arriving: the player hands frames
    /// over through a latest-frame slot, so the frames behind a sleeping
    /// caller are lost (video.rs holds early frames in a queue instead).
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
                // Frame predates anything the anchor covers: already stale.
                None => return Decision::Drop,
            }
        };
        if now > due + LATE_DROP {
            Decision::Drop
        } else if due > now + WAIT_CAP {
            // The anchor describes audio that is not playing (stall): show what
            // we have rather than freezing the picture on a dead clock.
            Decision::Present
        } else if due > now {
            Decision::Wait(due)
        } else {
            Decision::Present
        }
    }
}

/// What to do with a video frame stamped `pts_us`.
pub(crate) enum Decision {
    /// On time (or no anchor): present now.
    Present,
    /// Early: present at the given instant.
    Wait(Instant),
    /// Too late to show: drop it.
    Drop,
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
    fn stale_frame_is_dropped() {
        let clock = Clock::new();
        clock.anchor_audio(1_000, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(300));
        assert!(matches!(clock.decide(1_000), Decision::Drop));
    }

    #[test]
    fn dead_anchor_does_not_freeze_video() {
        let clock = Clock::new();
        // Audio claimed a 10 s future playout: beyond WAIT_CAP, present now.
        clock.anchor_audio(1_000, Duration::from_secs(10));
        assert!(matches!(clock.decide(1_000), Decision::Present));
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
        held.anchor_audio(1_000, Duration::ZERO);
        std::thread::sleep(Duration::from_millis(300));
        assert!(matches!(held.decide(1_000), Decision::Drop));
        assert!(matches!(focused.decide(1_000), Decision::Present), "another call's anchor is not this one's");
    }
}
