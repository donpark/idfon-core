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

use idfon_adapt::video_rate::{start_from, Link, RateControl, FLOOR_BPS, SENT_SPAN, TICK, VIDEO_IDLE};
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
    let mut following: Option<(iroh::EndpointId, RateControl)> = None;
    let mut standing_down = None;
    let mut sent = SentMeter::default();
    let mut flow = VideoFlow::default();
    // Whether the last tick had no video going out, for the log.
    let mut was_idle = None;
    // The connection and path the media last rode, for the path log.
    let mut media_path = None;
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
        if following.as_ref().is_none_or(|(followed, _)| followed != peer) {
            // Under where the last call with them on this network settled,
            // when the shell kept it (`media_video_set_start`), but never
            // under a first call's start.
            let settled = crate::media::lookup(call).and_then(|call| call.video.start_bps());
            let start = start_from(settled, ceiling);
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
        let Some((session, sample)) = sessions
            .iter()
            .map(|session| (session, session.sample()))
            .max_by_key(|(_, sample)| sample.send_rate.unwrap_or(0))
        else {
            continue;
        };
        let now = Instant::now();
        let stats = broadcast.stats();
        let idle = flow.idle(now, &stats);
        if was_idle != Some(idle) {
            was_idle = Some(idle);
            let state = if idle {
                "no video going out: holding"
            } else {
                "video going out"
            };
            tracing::info!(target: "quality", call, bps = control.applied(), "video rate: {state}");
        }
        // Where the rate settled, for the next call, counts only while video
        // goes out: the target holds while the camera is off, and the hold
        // says nothing about the path.
        if !idle {
            if let Some(call) = crate::media::lookup(call) {
                call.video.record_sent(now, control.applied());
            }
        }
        let video = sent.sample(now, &stats, &rungs);
        let rung_bps = sent
            .rung
            .as_ref()
            .and_then(|name| rungs.iter().find(|(rung, _)| rung == name))
            .map(|(_, bps)| *bps);
        // What the viewer reports of our stream outranks the round trip,
        // which carries its uplink's queue too (crate::forward).
        let forward = crate::media::lookup(call).and_then(|call| call.forward.queue_to(peer, now));
        let link = Link {
            video,
            rung_bps,
            idle,
            forward,
            ..with_path_counts(
                Link::from(&crate::video::link_sample(&sample)),
                session.connection(),
                call,
                &mut media_path,
            )
        };
        let change = control.sample(now, link);
        // Each tick's counts, so a restarted driver (a device switch) or a
        // new viewer adds to the record rather than replacing it.
        crate::health::note_video_rate(call, control.take_stats());
        let Some(change) = change else {
            continue;
        };
        tracing::info!(
            target: "quality",
            call,
            bps = change.bps,
            reason = change.reason,
            queue_ms = change.queue.as_millis() as u64,
            floor_ms = change.floor.as_millis() as u64,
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

/// Whether our video goes out ([`Link::idle`]): the frames the publisher has
/// sent on every rung's track, and when that count last moved.
#[derive(Debug, Default)]
struct VideoFlow {
    frames: u64,
    moved_at: Option<Instant>,
}

impl VideoFlow {
    /// Fold in the publisher's stats: true when no video frame went out for
    /// [`VIDEO_IDLE`] and no rung's encoder reports a current rate, or none
    /// ever went out. The two sources cover for each other: the count moves
    /// with the first frame, and the encoder's rate lasts up to two seconds
    /// past the last.
    fn idle(&mut self, now: Instant, stats: &iroh_live::media::PublishStats) -> bool {
        let frames = stats
            .renditions
            .values()
            .filter_map(|rendition| stats.sent.get(&rendition.track))
            .map(|sent| sent.frames)
            .sum();
        if frames != self.frames {
            self.frames = frames;
            self.moved_at = Some(now);
        }
        let encoding = stats.renditions.values().any(|rendition| rendition.bitrate.is_some());
        let quiet = self
            .moved_at
            .is_none_or(|at| now.saturating_duration_since(at) >= VIDEO_IDLE);
        quiet && !encoding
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
    fn sample(&mut self, now: Instant, stats: &iroh_live::media::PublishStats, rungs: &[(String, u64)]) -> Option<u64> {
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
fn retune(broadcast: &iroh_live::media::LocalBroadcast, rungs: &[(String, u64)], target: Option<u64>) {
    for (name, configured) in rungs {
        let bps = target.map_or(*configured, |target| target.min(*configured));
        if let Err(err) = broadcast.set_video_bitrate(name, Rate::from_bps(bps)) {
            tracing::debug!(target: "idfon.media", rung = %name, error = %err, "video retune refused");
        }
    }
}

/// `link` with the running counts of the path the media rides: packets sent
/// and lost, less MTU probes, and less the losses acknowledged after all
/// (packets that came late or out of order: our noq fork's
/// `spurious_lost_packets`). A new selected path is a new path, and is logged
/// by its kind, never its address: so a call's loss can be matched to path
/// changes (docs/media-adaptation.md item 21) while logs keep no peer's IP.
fn with_path_counts(
    mut link: Link,
    connection: &iroh::endpoint::Connection,
    call: u64,
    last: &mut Option<(usize, iroh::endpoint::PathId)>,
) -> Link {
    use std::hash::{Hash as _, Hasher as _};
    let paths = connection.paths();
    let Some(path) = paths.iter().find(|path| path.is_selected()) else {
        return link;
    };
    let current = (connection.stable_id(), path.id());
    if *last != Some(current) {
        *last = Some(current);
        let kind = match path.remote_addr() {
            iroh::TransportAddr::Ip(addr) if addr.is_ipv6() => "ipv6",
            iroh::TransportAddr::Ip(_) => "ipv4",
            iroh::TransportAddr::Relay(_) => "relay",
            _ => "other",
        };
        tracing::info!(target: "quality", call, path = ?path.id(), kind, open = paths.len(), "video rate: media path");
    }
    let stats = path.stats();
    link.sent_packets = stats.sent_packets.saturating_sub(stats.sent_plpmtud_probes);
    link.lost_packets = stats
        .lost_packets
        .saturating_sub(stats.lost_plpmtud_probes)
        .saturating_sub(stats.spurious_lost_packets);
    let mut key = std::collections::hash_map::DefaultHasher::new();
    (link.path_generation, path.id()).hash(&mut key);
    link.path_generation = key.finish();
    link
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn stats(frames: u64, encoding: bool) -> iroh_live::media::PublishStats {
        let mut stats = iroh_live::media::PublishStats::default();
        let rendition = stats.renditions.entry("high".into()).or_default();
        rendition.track = "high-1".into();
        rendition.bitrate = encoding.then(|| Rate::from_bps(800_000));
        stats.sent.entry("high-1".into()).or_default().frames = frames;
        stats
    }

    #[test]
    fn video_goes_idle_a_second_after_the_last_frame_and_back_at_the_next() {
        let t0 = Instant::now();
        let mut flow = VideoFlow::default();
        assert!(flow.idle(t0, &stats(0, false)), "nothing sent yet");
        // The first frames move the count before the encoder reports a rate.
        assert!(!flow.idle(t0 + TICK, &stats(3, false)));
        assert!(!flow.idle(t0 + TICK * 5, &stats(30, true)));
        // The camera goes off: the count stops, the encoder's rate lingers.
        let off = t0 + TICK * 5;
        assert!(!flow.idle(off + VIDEO_IDLE, &stats(30, true)), "the rate lingers");
        assert!(!flow.idle(off + VIDEO_IDLE - Duration::from_millis(1), &stats(30, false)));
        assert!(flow.idle(off + VIDEO_IDLE, &stats(30, false)));
        assert!(flow.idle(off + VIDEO_IDLE * 10, &stats(30, false)));
        // Back on: the next frame ends it at once.
        assert!(!flow.idle(off + VIDEO_IDLE * 10 + TICK, &stats(31, false)));
    }
}
