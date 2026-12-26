//! Drives the outgoing video rate ([`idfon_adapt::video_rate`], idfon-core
//! docs/media-adaptation.md §C12) for a 1:1 call: reads the viewer's link and
//! what the encoding rung sends, and retunes every rung's encoder.
//!
//! One viewer only (one peer, over its busiest session: two phones that dial
//! each other at once can keep two). With several viewers every rung keeps
//! its configured rate: each viewer picks its own rung, and one encoding
//! cannot follow two paths.
//!
//! A room's publication is not followed this way, whatever its viewer count:
//! its upload guard ([`idfon_adapt::upload_guard`], [`drive_room`]) owns the
//! rate, from what most viewers report of our video.
//!
//! Either driver also sets a call's video again after its encoders failed
//! ([`Revive`]).
//!
//! WARNING: Regression Zone. See the controller's module docs for the check.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use idfon_adapt::video_rate::{start_from, Link, RateControl, FLOOR_BPS, SENT_SPAN, TICK, VIDEO_IDLE};
use iroh::Watcher as _;
use iroh_live::media::{LocalBroadcast, SlotState, VideoEncoding};
use moq_net::bandwidth::Rate;

/// The running drivers, by call.
// carried-state: scope=call, ends=video_rate::stop (stop_live: media_live_stop,
// media_call_close) removes and aborts it; start() replaces it
static DRIVERS: Mutex<Option<HashMap<u64, tokio::task::JoinHandle<()>>>> = Mutex::new(None);

/// Start following call `call`'s viewer with the encoders of `encoding`, the
/// ladder its video was set with (lowest rung first), replacing any driver the
/// call has; for a room, start its upload guard.
pub(crate) fn start(call: u64, encoding: VideoEncoding, room: bool) {
    let rungs = encoding
        .renditions
        .iter()
        .filter_map(|rung| Some((rung.name.clone(), rung.config.bitrate?.as_bps())))
        .collect();
    let revive = Revive::new(encoding);
    let task = if room {
        crate::util::TOKIO_EXECUTOR.spawn(drive_room(call, rungs, revive))
    } else {
        crate::util::TOKIO_EXECUTOR.spawn(drive(call, rungs, revive))
    };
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

/// The wait before a call's failed video is set again, doubling with each
/// failure up to the longest; back to the first once it ran for [`REVIVED`].
/// Setting it again probes the encoders, so it stays rare: on a device that
/// cannot encode now (its encoder is taken, the app is in the background)
/// that is one probe a minute.
const REVIVE_FIRST: Duration = Duration::from_secs(2);
const REVIVE_MAX: Duration = Duration::from_secs(60);
const REVIVED: Duration = Duration::from_secs(60);

/// Sets a call's video again when every encoder of it failed.
///
/// WARNING: Regression Zone. The publisher leaves a failed slot failed until
/// its source is set again, and until 2026-12-23 nothing did: one encoder
/// failure (hardware, then its fallback) froze our picture at the other end
/// until hang-up, with our own preview running and the camera track saying
/// `on`. While it is down the camera track says `paused`. Check:
/// `a_failed_video_is_set_again`.
struct Revive {
    encoding: VideoEncoding,
    wait: Duration,
    /// When to set the failed video again.
    at: Option<Instant>,
    /// Since when it runs.
    running: Option<Instant>,
}

impl Revive {
    fn new(encoding: VideoEncoding) -> Self {
        Self {
            encoding,
            wait: REVIVE_FIRST,
            at: None,
            running: None,
        }
    }

    /// Whether the video, now in `state`, is due to be set again. A source
    /// that ended did so with the call.
    fn due(&mut self, now: Instant, state: &SlotState) -> bool {
        if *state == SlotState::Running {
            let since = *self.running.get_or_insert(now);
            if now.saturating_duration_since(since) >= REVIVED {
                self.wait = REVIVE_FIRST;
            }
        } else {
            self.running = None;
        }
        if !matches!(state, SlotState::Failed(_)) {
            self.at = None;
            return false;
        }
        let at = *self.at.get_or_insert(now + self.wait);
        if now < at {
            return false;
        }
        self.at = None;
        self.wait = (self.wait * 2).min(REVIVE_MAX);
        true
    }

    /// Looks at call `call`'s video on a driver's tick. True when it was set
    /// again: every rung is back at its configured rate then.
    fn tick(&mut self, call: u64, broadcast: &LocalBroadcast, now: Instant) -> bool {
        // Copied out: the borrow blocks the broadcast's own writes.
        let state = broadcast.status().borrow().video.clone();
        crate::media::note_video_failed(call, matches!(state, SlotState::Failed(_)));
        if !self.due(now, &state) {
            return false;
        }
        let result = crate::media::set_video_again(call, self.encoding.clone());
        tracing::warn!(
            target: "quality",
            call,
            ?state,
            set = ?result,
            next_wait_s = self.wait.as_secs(),
            "our video failed: setting it again"
        );
        result.is_ok()
    }
}

async fn drive(call: u64, rungs: Vec<(String, u64)>, mut revive: Revive) {
    let ceiling = rungs.iter().map(|(_, bps)| *bps).max().unwrap_or(FLOOR_BPS);
    let mut following: Option<(iroh::EndpointId, RateControl)> = None;
    let mut standing_down = None;
    let mut sent = SentMeter::default();
    let mut flow = VideoFlow::default();
    let mut camera = CameraFlow::default();
    // Whether the last tick had no video going out, for the log.
    let mut was_idle = None;
    // The connection and path the media last rode, for the path log.
    let mut media_path = None;
    let mut round_trip = crate::forward::RoundTrip::default();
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
        if revive.tick(call, &broadcast, Instant::now()) {
            retune(
                &broadcast,
                &rungs,
                following.as_ref().map(|(_, control)| control.applied()),
            );
        }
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
        // A gap in the camera's frames says nothing about the path: the rate
        // the encoder reports over its last second then reads low for a
        // second after the frames come back, and the cap would follow it
        // down.
        let stalled = camera.stalled(crate::media::video_frames_pushed());
        if stalled && !idle {
            if !sent.in_gap() {
                tracing::info!(target: "quality", call, bps = control.applied(), "video rate: frame gap");
            }
            sent.gap(now);
        }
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
        let heard = crate::media::lookup(call).and_then(|call| call.forward.queue_to(peer, now));
        let path = crate::video::link_sample(&sample);
        let most = round_trip.most(&path);
        let forward = heard
            .and_then(crate::forward::Heard::queue)
            .map(|queue| crate::forward::held(queue, most));
        let link = Link {
            video,
            rung_bps,
            idle,
            forward,
            settling: heard == Some(crate::forward::Heard::Settling),
            ..with_path_counts(Link::from(&path), session.connection(), call, &mut media_path)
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
            signal = match heard {
                Some(crate::forward::Heard::Queue(_)) => "viewer",
                Some(crate::forward::Heard::Settling) => "settling",
                None => "rtt",
            },
            loss_pct = (change.loss * 100.0).round() as u64,
            sent_kbps = video.map(|bps| bps / 1000),
            "video rate"
        );
        retune(&broadcast, &rungs, Some(change.bps));
        tell(call, Some(change.bps));
    }
}

/// A room's video rate: the upload guard reads what each viewer reports of
/// our video and sets the tile level's rate, whether the focus level is
/// offered (when not, it encodes at the tile rate), and whether our video is
/// held back (the camera track then says `paused`). One encoding feeds
/// every viewer, so one late viewer moves nothing: most must agree.
async fn drive_room(call: u64, rungs: Vec<(String, u64)>, mut revive: Revive) {
    use idfon_adapt::upload_guard::{UploadGuard, Viewers};
    let tile = rungs
        .iter()
        .find(|(name, _)| name == crate::media::TILE_RUNG)
        .map_or(FLOOR_BPS, |(_, bps)| *bps);
    let mut guard = UploadGuard::new(tile, Instant::now());
    let mut applied = None;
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
        let Some(media_call) = crate::media::lookup(call) else {
            return;
        };
        let now = Instant::now();
        if revive.tick(call, &broadcast, now) {
            applied = None;
        }
        let mut viewers: Vec<_> = node
            .sessions()
            .get()
            .iter()
            .map(|session| session.peer())
            .filter(|peer| members.contains(peer))
            .collect();
        viewers.sort();
        viewers.dedup();
        let queues: Vec<_> = viewers
            .iter()
            // A viewer whose path settles has no queue to say yet.
            .map(|viewer| {
                media_call
                    .forward
                    .queue_to(viewer, now)
                    .and_then(crate::forward::Heard::queue)
            })
            .collect();
        let focus_pulled = broadcast
            .stats()
            .renditions
            .get(crate::media::FOCUS_RUNG)
            .is_some_and(|rendition| rendition.bitrate.is_some());
        let change = guard.tick(
            now,
            Viewers {
                queues: &queues,
                focus_pulled,
            },
        );
        let state = guard.state();
        if applied != Some(state) {
            applied = Some(state);
            for (name, configured) in &rungs {
                let bps = if name == crate::media::TILE_RUNG || !state.focus {
                    state.tile_bps
                } else {
                    *configured
                };
                if let Err(err) = broadcast.set_video_bitrate(name, Rate::from_bps(bps.min(*configured))) {
                    tracing::debug!(target: "idfon.media", rung = %name, error = %err, "video retune refused");
                }
            }
            media_call.hold_video(state.paused);
        }
        if let Some(change) = change {
            tracing::info!(
                target: "quality",
                call,
                tile_kbps = change.to.tile_bps / 1000,
                focus = change.to.focus,
                paused = change.to.paused,
                viewers = viewers.len(),
                late = queues
                    .iter()
                    .flatten()
                    .filter(|queue| **queue >= idfon_adapt::upload_guard::OVERUSE)
                    .count(),
                reason = change.reason.as_str(),
                "upload guard"
            );
        }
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

/// The camera's frames (`media_video_push_frame`), counted as they come in:
/// a gap in them is the camera's, not the path's.
#[derive(Debug, Default)]
struct CameraFlow {
    /// The count at this driver's first reading. The count runs since
    /// launch, so frames before it were an earlier call's.
    first: Option<u64>,
    pushed: Option<u64>,
}

impl CameraFlow {
    /// The camera pushed frames in this call and none since the last tick:
    /// it stopped for a moment at least (a tick sees 3-6 frames at 15-30
    /// fps). A camera flip rebuilds the capture session: on a real call
    /// (2026-12-13) three flips lost about 1 s of frames in 6 s. The frames
    /// the publisher sent would stall too on a backed-up path or while a
    /// rung's encoder starts, so they are not the count: in the lab they
    /// read a gap 2-3 times a side per call on a 500 kbps link. A camera
    /// that has not started in this call is no gap, whatever earlier calls
    /// pushed.
    fn stalled(&mut self, pushed: u64) -> bool {
        let first = *self.first.get_or_insert(pushed);
        let stalled = self.pushed.is_some_and(|before| before > first && before == pushed);
        self.pushed = Some(pushed);
        stalled
    }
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
    /// After a gap in the frames, no rate is read until then.
    quiet_until: Option<Instant>,
}

/// The span the encoder's own rate covers (`EncodeStats::bitrate`: bits
/// published over the last second).
const BITRATE_WINDOW: Duration = Duration::from_secs(1);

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
        if self.in_gap_at(now) {
            return None;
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

    /// The frames stopped at `now`: forget what was read, and read nothing
    /// until the encoder's own rate no longer covers the gap. The rung must
    /// then encode for [`SENT_SPAN`] again before its rate caps the target:
    /// about 3 s in all, during which the target holds (no rate, no cap and
    /// no climb; a queue still drops it). Until 2026-12-13 the gap counted
    /// as sending little: during camera flips on a real call the average
    /// fell from 948 to 423 kbps in 2.4 s and the cap took the target from
    /// 2 Mbps to 846 kbps with no queue (a dark picture from the back
    /// camera then took it to 461 kbps; the climb's return rule in
    /// `idfon_adapt::video_rate` covers that part).
    fn gap(&mut self, now: Instant) {
        self.samples.clear();
        self.quiet_until = Some(now + BITRATE_WINDOW);
    }

    /// Within a gap's quiet, as of the last tick.
    fn in_gap(&self) -> bool {
        self.quiet_until.is_some() && self.samples.is_empty()
    }

    fn in_gap_at(&mut self, now: Instant) -> bool {
        match self.quiet_until {
            Some(until) if now < until => true,
            _ => {
                self.quiet_until = None;
                false
            }
        }
    }
}

/// Retune every rung to `target`, capped at its configured rate, or back to
/// its configured rate.
fn retune(broadcast: &LocalBroadcast, rungs: &[(String, u64)], target: Option<u64>) {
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

    /// Each failure doubles the wait, up to a minute; only a video that ran for
    /// one starts over, and the call's end is no failure.
    #[test]
    fn a_failed_video_is_retried_less_and_less_often() {
        let failed = || {
            let error = iroh_live::media::LocalBroadcast::new().set_video_bitrate("none", Rate::from_bps(1));
            SlotState::Failed(std::sync::Arc::new(error.expect_err("no video is set")).into())
        };
        let mut revive = Revive::new(VideoEncoding::ladder(Vec::new()));
        let start = Instant::now();
        // An hour of a device that cannot encode, a look every tick.
        let mut tries = Vec::new();
        for n in 0..3_600 * 5 {
            let now = start + TICK * n;
            if revive.due(now, &failed()) {
                tries.push(now.duration_since(start).as_secs());
            }
        }
        assert_eq!(tries[..5], [2, 6, 14, 30, 62], "{tries:?}");
        assert!(tries.len() < 70, "{} probes in an hour", tries.len());

        // A minute's running starts the wait over; a moment's does not.
        let now = start + Duration::from_secs(3_600);
        assert!(!revive.due(now, &SlotState::Running));
        assert!(!revive.due(now + Duration::from_secs(5), &failed()));
        assert!(!revive.due(now + Duration::from_secs(30), &failed()), "still a minute");
        let now = now + Duration::from_secs(100);
        assert!(!revive.due(now, &SlotState::Running));
        assert!(!revive.due(now + REVIVED, &SlotState::Running));
        assert!(!revive.due(now + REVIVED, &failed()));
        assert!(revive.due(now + REVIVED + REVIVE_FIRST, &failed()));
        assert!(
            !revive.due(now + REVIVED + REVIVE_FIRST * 9, &SlotState::Ended),
            "the call's end"
        );
    }

    /// A camera flip (2026-12-13) stops the frames for 0.3-0.5 s. The tick
    /// that sees none forgets the rate read so far, and none is read until
    /// the encoder's last second no longer holds the gap, and then
    /// [`SENT_SPAN`] of it: the gap never reads as sending little.
    #[test]
    fn a_gap_in_the_frames_is_not_read_as_sending_little() {
        let t0 = Instant::now();
        let rungs = [("high".to_string(), 2_000_000)];
        let (mut flow, mut camera, mut sent) = (VideoFlow::default(), CameraFlow::default(), SentMeter::default());
        let at = |tick: u32| t0 + TICK * tick;
        // Streaming: 6 frames a tick, 800 kbps.
        let mut read = None;
        for tick in 0..20 {
            assert!(!flow.idle(at(tick), &stats(u64::from(tick) * 6, true)));
            assert!(!camera.stalled(u64::from(tick) * 6));
            read = sent.sample(at(tick), &stats(u64::from(tick) * 6, true), &rungs);
        }
        assert_eq!(read, Some(800_000));
        // The camera flips: one tick with no new frame.
        let gap = stats(19 * 6, true);
        assert!(!flow.idle(at(20), &gap));
        assert!(camera.stalled(19 * 6), "a tick with no frame");
        sent.gap(at(20));
        assert!(sent.in_gap());
        assert_eq!(sent.sample(at(20), &gap, &rungs), None);
        // Frames again: nothing read for the encoder's second, then for the
        // span, while the encoder's rate holds the gap.
        let mut first = None;
        for tick in 21..40 {
            let frames = stats(u64::from(tick) * 6, true);
            assert!(!flow.idle(at(tick), &frames));
            assert!(!camera.stalled(u64::from(tick) * 6));
            if sent.sample(at(tick), &frames, &rungs).is_some() && first.is_none() {
                first = Some(tick);
            }
        }
        let first = at(first.expect("read again"));
        assert!(first >= at(20) + BITRATE_WINDOW + SENT_SPAN - TICK, "read too soon");
        assert!(!sent.in_gap());
    }

    /// The camera's frames, not the frames sent, tell a gap: on a backed-up
    /// path or while a rung's encoder starts the sent count stalls with the
    /// camera running, and the cap must keep reading the rate.
    #[test]
    fn only_the_camera_stopping_is_a_gap() {
        let mut camera = CameraFlow::default();
        assert!(!camera.stalled(0), "no frame yet");
        assert!(!camera.stalled(0), "still none: the camera never started");
        assert!(!camera.stalled(6));
        assert!(!camera.stalled(12), "frames came: whatever was sent");
        assert!(camera.stalled(12), "none came");
        assert!(!camera.stalled(18));
    }

    /// The camera's count runs since launch: a new call's driver counts from
    /// its own first reading, so a camera that has not started in this call
    /// is no gap, however many frames earlier calls pushed.
    #[test]
    fn frames_from_an_earlier_call_are_not_this_calls() {
        let mut camera = CameraFlow::default();
        assert!(!camera.stalled(900), "an earlier call pushed 900");
        assert!(!camera.stalled(900), "this call's camera has not started");
        assert!(!camera.stalled(900));
        assert!(!camera.stalled(906), "it started");
        assert!(camera.stalled(906), "and stopped for a tick");
        assert!(!camera.stalled(912));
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
