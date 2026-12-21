//! Audio ABR: retune the live Opus encoder from the connection's send
//! estimate (docs/media-adaptation.md §C5).
//!
//! The mic audio publishes on the call's sessions, and each session's
//! congestion controller knows what the uplink can carry:
//! [`Session::send_bandwidth`](moq_net::Session::send_bandwidth) — the same
//! estimate moq-net mirrors to subscribers as `delivery_bps`. The house rate
//! policy ([`moq_mux::rate`], "every sender backs off the same way") turns
//! estimates into targets.
//!
//! The encoder starts at its configured rate and the estimate only takes it
//! down or back up within the voice band: 8–64 kbps per channel, never above
//! configured. A caller that configured more (music via
//! `media_audio_set_bitrate`) made that choice explicitly; ABR stands down
//! rather than fight it.
//!
//! The publisher retunes one rendition through
//! `LocalBroadcast::set_audio_bitrate` (the iroh-live fork,
//! `audio-renditions-next`). With several peers reading the call, the lowest
//! target wins: the broadcast is one encoding for all of them.
//!
//! One driver per call that published (or rebuilt) Opus audio. Every call
//! shares the media plane's node, so a driver follows only the sessions of
//! its call's own members. Each driver holds its per-session followers, so
//! stopping it (its call's stop, or a rebuild) ends them too. Until
//! 2026-12-20 one driver served the process: a second call's publish
//! aborted the first call's (call waiting left its audio at whatever rate
//! it had reached), and the followers, detached, outlived their driver.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iroh::EndpointId;
use iroh::Watcher as _;
use moq_mux::rate::{Control, Policy, Target};
use moq_net::bandwidth::Rate;
use moq_net::clock::Instant;

/// The voice band `Producer::set_bitrate` is clamped to, in bits per second
/// per channel. The floor is where speech stops being worth sending; the
/// ceiling is where it stops getting better (and matches the floor of
/// `media_audio_set_bitrate`, which is per-channel too).
const BAND_MIN: u64 = 8_000;
const BAND_MAX: u64 = 64_000;

/// How often the driver looks for new sessions to follow.
const SESSION_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// One call's running driver.
struct Driver {
    task: tokio::task::JoinHandle<()>,
    /// How many sessions it follows now.
    followers: Arc<AtomicUsize>,
}

/// The running drivers, by call (media handle).
// carried-state: scope=call, ends=abr::stop (stop_live: media_live_stop, media_call_close) removes and aborts it;
// start() replaces it
static DRIVERS: Mutex<Option<HashMap<u64, Driver>>> = Mutex::new(None);

fn drivers() -> std::sync::MutexGuard<'static, Option<HashMap<u64, Driver>>> {
    DRIVERS.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Start driving rendition `rendition` of call `call`'s broadcast from the
/// send estimates of the call's sessions, in place of any driver the call
/// has; other calls' drivers keep running. Returns whether ABR runs:
/// `false` when the configured rate is outside the voice band (the caller's
/// explicit choice stands, and the call's driver stops).
///
/// The driver holds neither the node nor the broadcast: it looks the call up
/// at each step (`crate::media::call_publication`), so a hung-up call's path is
/// free at once, and it ends when the call is closed.
pub(crate) fn start(call: u64, rendition: String, configured_bps: u64, channels: u32) -> bool {
    let Some(policy) = voice_policy(configured_bps, channels) else {
        stop(call);
        return false;
    };
    let followers = Arc::new(AtomicUsize::new(0));
    let task = crate::util::TOKIO_EXECUTOR.spawn(drive(call, rendition, configured_bps, policy, followers.clone()));
    let previous = drivers()
        .get_or_insert_with(HashMap::new)
        .insert(call, Driver { task, followers });
    if let Some(previous) = previous {
        previous.end(call, "replaced");
    }
    true
}

/// Call `call` ended (or dropped its Opus audio): stop its driver and, with
/// it, its per-session followers.
pub(crate) fn stop(call: u64) {
    let driver = drivers().as_mut().and_then(|drivers| drivers.remove(&call));
    if let Some(driver) = driver {
        driver.end(call, "stopped");
    }
}

impl Driver {
    /// Abort the driver, and with it its followers.
    fn end(self, call: u64, why: &str) {
        self.task.abort();
        let followers = self.followers.load(Ordering::Relaxed);
        tracing::debug!(target: "idfon.media", call, followers, why, "audio ABR driver ended");
    }
}

/// Whether call `call` has a driver running.
#[cfg(test)]
pub(crate) fn running(call: u64) -> bool {
    drivers()
        .as_ref()
        .and_then(|drivers| drivers.get(&call))
        .is_some_and(|driver| !driver.task.is_finished())
}

/// How many sessions call `call`'s driver follows, counted as long as the
/// returned counter is held (also after the driver stops).
#[cfg(test)]
pub(crate) fn followers(call: u64) -> Option<Arc<AtomicUsize>> {
    drivers()
        .as_ref()
        .and_then(|drivers| drivers.get(&call))
        .map(|driver| driver.followers.clone())
}

/// One follower counted in its driver's `followers` while it lives.
struct Following(Arc<AtomicUsize>);

impl Following {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Call `call`'s driver: follows each of the call's sessions with a rate
/// control of its own, and applies the lowest target. The followers live in
/// a `JoinSet`, so they end with the driver.
async fn drive(call: u64, rendition: String, configured_bps: u64, policy: Policy, count: Arc<AtomicUsize>) {
    let targets: Arc<Mutex<HashMap<EndpointId, u64>>> = Default::default();
    let applied = Arc::new(Mutex::new(configured_bps));
    let mut followed: Vec<iroh_live::Session> = Vec::new();
    let mut followers = tokio::task::JoinSet::new();
    loop {
        while followers.try_join_next().is_some() {}
        let Some(sessions) = crate::media::call_publication(call).map(|(node, _, members)| {
            let mut sessions = node.sessions().get();
            sessions.retain(|session| members.contains(&session.peer()));
            sessions
        }) else {
            // Not published yet (the call is starting), or the call is gone.
            if crate::media::lookup(call).is_none() {
                break;
            }
            tokio::time::sleep(SESSION_POLL).await;
            continue;
        };
        followed.retain(|session| sessions.contains(session));
        for session in sessions {
            if followed.contains(&session) {
                continue;
            }
            followed.push(session.clone());
            let Some(mut send) = session.moq().send_bandwidth() else {
                continue;
            };
            let (policy, targets, applied, rendition) =
                (policy.clone(), targets.clone(), applied.clone(), rendition.clone());
            let following = Following::new(count.clone());
            followers.spawn(async move {
                let _following = following;
                let peer = session.peer();
                let mut rate = Control::new(policy);
                let apply = |target: Option<Target>| {
                    let Some(target) = target else { return };
                    let bps = match target {
                        Target::Enabled(rate) => rate.as_bps(),
                        Target::Disabled => return,
                    };
                    let mut targets = targets.lock().unwrap_or_else(|p| p.into_inner());
                    targets.insert(peer, bps);
                    let lowest = targets.values().copied().min().unwrap_or(bps);
                    drop(targets);
                    let mut applied = applied.lock().unwrap_or_else(|p| p.into_inner());
                    if *applied == lowest {
                        return;
                    }
                    let Some((_, broadcast, _)) = crate::media::call_publication(call) else {
                        return;
                    };
                    match broadcast.set_audio_bitrate(&rendition, Rate::from_bps(lowest)) {
                        Ok(()) => {
                            tracing::debug!(target: "idfon.media", bps = lowest, "audio ABR retune");
                            *applied = lowest;
                        }
                        Err(err) => {
                            tracing::debug!(target: "idfon.media", error = %err, "audio ABR retune refused");
                        }
                    }
                };
                apply(rate.update(send.peek(), Instant::now()));
                loop {
                    tokio::select! {
                        _ = session.closed() => break,
                        changed = kio::wait(|waiter| send.poll_changed(waiter)) => {
                            let Ok(estimate) = changed else { break };
                            apply(rate.update(estimate, Instant::now()));
                        }
                    }
                }
                targets.lock().unwrap_or_else(|p| p.into_inner()).remove(&peer);
            });
        }
        tokio::time::sleep(SESSION_POLL).await;
    }
}

/// The rate policy for a call configured at `configured_bps` total over
/// `channels` channels: within the voice band per channel, capped at the
/// configured rate (an optimistic estimate is not a reason to send more than
/// was asked for). `None` = stand down, leave the encoder alone.
fn voice_policy(configured_bps: u64, channels: u32) -> Option<Policy> {
    let channels = u64::from(channels.max(1));
    let per_channel = configured_bps / channels;
    if !(BAND_MIN..=BAND_MAX).contains(&per_channel) {
        return None;
    }
    let mut policy = Policy::new(Rate::from_bps(configured_bps));
    policy.min = Rate::from_bps(BAND_MIN * channels);
    Some(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_policy_clamps_the_voice_band_per_channel() {
        // Mono voice at the 36 kbps default: floor 8k, ceiling = configured.
        let policy = voice_policy(36_000, 1).unwrap();
        assert_eq!(policy.max.as_bps(), 36_000);
        assert_eq!(policy.min.as_bps(), 8_000);

        // Stereo voice at 48 kbps/channel: both ends scale with channels.
        let policy = voice_policy(96_000, 2).unwrap();
        assert_eq!(policy.max.as_bps(), 96_000);
        assert_eq!(policy.min.as_bps(), 16_000);
    }

    #[test]
    fn voice_policy_stands_down_outside_the_band() {
        assert!(
            voice_policy(1_020_000, 2).is_none(),
            "music rates are the caller's choice"
        );
        assert!(
            voice_policy(4_000, 1).is_none(),
            "below the band, keep the configured rate"
        );
    }

    #[test]
    fn estimates_never_take_the_target_above_configured() {
        let mut rate = Control::new(voice_policy(36_000, 1).unwrap());
        assert_eq!(
            rate.update(Some(Rate::from_bps(10_000_000)), Instant::now()),
            None,
            "an optimistic estimate changes nothing"
        );
        let bps = |target: moq_mux::rate::Target| match target {
            moq_mux::rate::Target::Enabled(rate) => rate.as_bps(),
            moq_mux::rate::Target::Disabled => 0,
        };
        assert!(bps(rate.target()) <= 36_000);
        // A starved uplink takes it down at once, into the band.
        let target = bps(rate.update(Some(Rate::from_bps(12_000)), Instant::now()).unwrap());
        assert!(
            (8_000..=36_000).contains(&target),
            "target {target} left the voice band"
        );
    }
}
