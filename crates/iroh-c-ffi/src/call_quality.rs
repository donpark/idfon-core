//! What a 1:1 call shows about its quality (`idfon_adapt::call_quality`), one
//! state per call. The listen leg feeds it the audio dropouts, the video watch
//! the rate the other side sends at; group members feed nothing.

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use idfon_adapt::call_quality::{CallQuality, Quality};
use safer_ffi::prelude::*;

use crate::media::MediaCall;

/// Tell `call`'s quality something, and get what it shows now.
pub(crate) fn note(call: &MediaCall, now: Instant, tell: impl FnOnce(&mut CallQuality)) -> Quality {
    let (before, shown, facts) = {
        let mut quality = call.quality.lock().unwrap_or_else(PoisonError::into_inner);
        let before = quality.shown();
        tell(&mut quality);
        let facts = quality.facts();
        (before, quality.now(now), facts)
    };
    if shown != before {
        let (sending, audio_lost) = facts;
        tracing::info!(
            target: "quality",
            call = call.id,
            shown = ?shown,
            sending_kbps = sending.map(|bps| bps / 1_000),
            audio_lost_ms = audio_lost.as_millis() as u64,
            "call quality"
        );
    }
    shown
}

/// The state behind [`note`], held by its call.
pub(crate) type State = Mutex<CallQuality>;

/// What to tell the person in this 1:1 call about its quality: 0 nothing,
/// 1 "Poor connection", 2 "Video improving…". 0 for an unknown call and for a
/// group call. `media_live_state`'s troubles (connecting, reconnecting,
/// failed) come first. Cheap; safe to poll from the call UI.
#[ffi_export]
pub fn media_call_quality(call: u64) -> u8 {
    let Some(call) = crate::media::lookup(call) else {
        return 0;
    };
    match note(&call, Instant::now(), |_| {}) {
        Quality::Fine => 0,
        Quality::Poor => 1,
        Quality::Improving => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn each_call_has_its_own_quality() {
        let open = |id: &std::ffi::CStr| crate::media::media_call_open(char_p::Ref::from(id));
        let (bad, good) = (open(c"quality-bad"), open(c"quality-good"));
        let call = crate::media::lookup(bad).unwrap();
        for _ in 0..3 {
            note(&call, Instant::now(), |quality| {
                quality.audio_dry(Instant::now(), Duration::from_millis(200));
            });
        }
        assert_eq!((media_call_quality(bad), media_call_quality(good)), (1, 0));
        crate::media::media_call_close(bad);
        crate::media::media_call_close(good);
        assert_eq!(media_call_quality(bad), 0);
    }
}
