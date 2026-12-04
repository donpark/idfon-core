//! Drives the outgoing video rate ([`idfon_adapt::video_rate`], idfon-core
//! docs/media-adaptation.md §C12) for a 1:1 call: reads the viewer's link and
//! what the encoding rung sends, and retunes every rung's encoder.
//!
//! One viewer only (one peer, over its busiest session: two phones that dial
//! each other at once can keep two). With several viewers every rung keeps
//! its configured rate: each viewer picks its own rung, and one encoding
//! cannot follow two paths.
//!
//! WARNING: Regression Zone. See the controller's module docs for the check.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use idfon_adapt::video_rate::{
    start_from, Link, RateControl, FIRST_START_BPS, FLOOR_BPS, SENT_SPAN, TICK,
};
use iroh::Watcher as _;
use moq_net::bandwidth::Rate;

/// The running drivers, by call.
static DRIVERS: Mutex<Option<HashMap<u64, tokio::task::JoinHandle<()>>>> = Mutex::new(None);

/// Start following call `call`'s viewer with the encoders of `rungs` (name and
/// configured bitrate, lowest first), replacing any driver the call has.
pub(crate) fn start(call: u64, rungs: Vec<(String, u64)>) {
    let task = crate::util::TOKIO_EXECUTOR.spawn(drive(call, rungs));
    let previous = DRIVERS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(call, task);
    if let Some(previous) = previous {
        previous.abort();
    }
}

/// Call `call` stopped publishing: stop its driver.
pub(crate) fn stop(call: u64) {
    let task = DRIVERS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_mut()
        .and_then(|drivers| drivers.remove(&call));
    if let Some(task) = task {
        task.abort();
    }
}

async fn drive(call: u64, rungs: Vec<(String, u64)>) {
    let ceiling = rungs.iter().map(|(_, bps)| *bps).max().unwrap_or(FLOOR_BPS);
    // With no settled rate kept for this contact and network.
    let start = FIRST_START_BPS.clamp(FLOOR_BPS, ceiling.max(FLOOR_BPS));
    let mut following: Option<(iroh::EndpointId, RateControl)> = None;
    let mut standing_down = None;
    let mut sent = SentMeter::default();
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Some((node, broadcast, members)) = crate::media::call_publication(call) else {
            if crate::media::lookup(call).is_none() {
                return;
            }
            continue;
        };
        let mut sessions = node.sessions().get();
        sessions.retain(|session| members.contains(&session.peer()));
        let mut peers: Vec<_> = sessions.iter().map(|session| session.peer()).collect();
        peers.sort();
        peers.dedup();
        let [peer] = peers.as_slice() else {
            if standing_down != Some(peers.len()) {
                standing_down = Some(peers.len());
                tracing::info!(target: "quality", call, viewers = peers.len(), "video rate: configured rates");
                following = None;
                retune(&broadcast, &rungs, None);
                tell(call, None);
            }
            continue;
        };
        standing_down = None;
        if following
            .as_ref()
            .is_none_or(|(followed, _)| followed != peer)
        {
            // Under where the last call with them on this network settled,
            // when the shell kept it (`media_video_set_start`).
            let start = crate::media::lookup(call)
                .and_then(|call| call.video.start_bps())
                .map_or(start, |settled| start_from(settled, FLOOR_BPS, ceiling));
            let control = RateControl::new(start, FLOOR_BPS, ceiling);
            tracing::info!(target: "quality", call, bps = control.applied(), "video rate: following the viewer");
            retune(&broadcast, &rungs, Some(control.applied()));
            tell(call, Some(control.applied()));
            following = Some((*peer, control));
        }
        let Some((_, control)) = following.as_mut() else {
            continue;
        };
        // Two phones that dial each other at once can keep a session each
        // way; the media rides the busier.
        let Some(sample) = sessions
            .iter()
            .map(|session| session.sample())
            .max_by_key(|sample| sample.send_rate.unwrap_or(0))
        else {
            continue;
        };
        let now = Instant::now();
        if let Some(call) = crate::media::lookup(call) {
            call.video.record_sent(now, control.applied());
        }
        let video = sent.sample(now, &broadcast.stats(), &rungs);
        // What the viewer reports of our stream outranks the round trip,
        // which carries its uplink's queue too (crate::forward).
        let forward = crate::media::lookup(call).and_then(|call| call.forward.queue_to(peer, now));
        let link = Link {
            video,
            forward,
            ..Link::from(&crate::video::link_sample(&sample))
        };
        let Some(change) = control.sample(now, link) else {
            continue;
        };
        tracing::info!(
            target: "quality",
            call,
            bps = change.bps,
            reason = change.reason,
            queue_ms = change.queue.as_millis() as u64,
            signal = if forward.is_some() { "viewer" } else { "rtt" },
            loss_pct = (change.loss * 100.0).round() as u64,
            sent_kbps = video.map(|bps| bps / 1000),
            "video rate"
        );
        retune(&broadcast, &rungs, Some(change.bps));
        tell(call, Some(change.bps));
    }
}

/// Tell the viewer the rate our video goes out at (crate::forward), for its
/// rung policy.
fn tell(call: u64, bps: Option<u64>) {
    if let Some(call) = crate::media::lookup(call) {
        call.forward.set_sending(bps);
    }
}

/// What the encoding rung sends, averaged over [`SENT_SPAN`].
#[derive(Debug, Default)]
struct SentMeter {
    rung: Option<String>,
    /// Per-second rates the publisher reported, newest last.
    samples: std::collections::VecDeque<(Instant, u64)>,
}

impl SentMeter {
    /// Fold in the publisher's stats, returning the encoding rung's average
    /// once it has encoded for [`SENT_SPAN`]. Two rungs encode at once only
    /// while a viewer moves between them; the busier counts.
    fn sample(
        &mut self,
        now: Instant,
        stats: &iroh_live::media::PublishStats,
        rungs: &[(String, u64)],
    ) -> Option<u64> {
        let encoding = rungs
            .iter()
            .filter_map(|(name, _)| Some((name, stats.renditions.get(name)?.bitrate?.as_bps())))
            .max_by_key(|(_, bps)| *bps);
        let Some((name, bps)) = encoding else {
            self.rung = None;
            self.samples.clear();
            return None;
        };
        if self.rung.as_ref() != Some(name) {
            self.rung = Some(name.clone());
            self.samples.clear();
        }
        self.samples.push_back((now, bps));
        let first = self.samples.front()?.0;
        if now.saturating_duration_since(first) > SENT_SPAN {
            self.samples.pop_front();
        }
        if now.saturating_duration_since(self.samples.front()?.0) < SENT_SPAN - TICK {
            return None;
        }
        let total: u64 = self.samples.iter().map(|(_, bps)| bps).sum();
        Some(total / self.samples.len() as u64)
    }
}

/// Retune every rung to `target`, capped at its configured rate, or back to
/// its configured rate.
fn retune(
    broadcast: &iroh_live::media::LocalBroadcast,
    rungs: &[(String, u64)],
    target: Option<u64>,
) {
    for (name, configured) in rungs {
        let bps = target.map_or(*configured, |target| target.min(*configured));
        if let Err(err) = broadcast.set_video_bitrate(name, Rate::from_bps(bps)) {
            tracing::debug!(target: "idfon.media", rung = %name, error = %err, "video retune refused");
        }
    }
}
