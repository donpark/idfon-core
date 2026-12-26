//! What the two ends of a call tell each other about the video between them:
//! how late each one's video reaches the other
//! ([`idfon_adapt::forward_delay`]), and the rate each one sends.
//!
//! Each end measures the video frames it receives from each peer and
//! publishes, in its own call broadcast, a latest-value track ([`TRACK`])
//! holding one report per sender, keyed by the sender's endpoint id, and the
//! rate its own video rate driver (crate::video_rate) sends at while it
//! follows one viewer. Each end reads that track from the broadcasts it
//! subscribes to. It keeps the report under its own id and hands it to its
//! video rate driver in place of the round trip; a peer that publishes no
//! such track sends no reports, and the driver falls back to the round trip.
//! It keeps the peer's sending rate for the rung policy of the video it
//! watches from that peer (`idfon_adapt::slide_down`).
//!
//! WARNING: Regression Zone. The report steers the outgoing video rate.
//! Check in the patchbay lab (`scripts/patchbay/video-call.sh run OUT --cond
//! cap1200-rtt60 --content <clip>`) that both sides climb past 400 kbps:
//! keyframes and decoded audio once read as a queue there and held the rate
//! at the floor (docs/media-adaptation.md item 18). The harness
//! (`scripts/video-pair.sh --cap 62500 --burst 3000 --content <clip>`) shows
//! whether one side's video sits at the floor while the other climbs
//! (item 17).

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use idfon_adapt::forward_delay::{ForwardDelay, Report};
use idfon_adapt::upload_guard::SEVERE;
use idfon_adapt::LinkSample;
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

/// The latest-value track name in each call broadcast.
pub(crate) const TRACK: &str = "rx";
/// The track's delivery priority, as its writer publishes it and its reader
/// subscribes: after audio (hang's 80), ahead of video (60). A few hundred
/// bytes five times a second, it steers the video's rate. Until 2026-12-13
/// it went at moq's default 0, under video on both counts, so on a
/// saturated uplink it could wait behind the very video it should slow.
/// Raising it alone did not bring the report back in the lab; a group per
/// update did ([`create_track`]).
const PRIORITY: i8 = 70;
/// The largest value read from a peer; a call of 64 senders all measured
/// makes about 11 KB. The read decompresses, so without a bound a few
/// kilobytes from a peer could unpack to gigabytes here.
const MAX_BYTES: usize = 16 * 1024;
/// How often each end publishes what it measured.
const PERIOD: Duration = Duration::from_millis(200);
/// A report older than this is not used: the peer stopped measuring (no
/// frames, or a stalled path), and the round trip is all there is.
const FRESH: Duration = Duration::from_millis(1_000);
/// After a failed read, the wait before the track opens again; it doubles
/// with each failure in a row, up to [`REOPEN_MAX`].
const REOPEN_AFTER: Duration = Duration::from_millis(500);
const REOPEN_MAX: Duration = Duration::from_secs(8);

/// What the round trip says of the queue on a path.
///
/// WARNING: Regression Zone. A frame's wait counts from the camera, so it holds
/// the time its encoder took and what a busy phone adds before it looks. That
/// read as a queue: between two Android emulators on a clear link every call
/// went to the lowest rate (docs/media-adaptation.md item 37).
#[derive(Debug, Default)]
pub(crate) struct RoundTrip {
    /// The path (`LinkSample::path_generation`), and the smallest round trip
    /// ever seen on it. The sample's own minimum forgets after 15 s, and a
    /// queue that stood that long would then read as none.
    least: Option<(u64, Duration)>,
}

impl RoundTrip {
    /// The longest queue the path of `link` can hold now: a packet and the
    /// answer to it pass the queues of both directions, so neither is longer
    /// than what the round trip has grown by. `None` when nothing bounds it: no
    /// round trip yet, or a relay, whose rate limit lets a batch through every
    /// 100 ms and so hides a queue from the round trip.
    pub(crate) fn most(&mut self, link: &LinkSample) -> Option<Duration> {
        let (rtt, min_rtt) = (link.rtt?, link.min_rtt?);
        let least = match self.least {
            Some((path, least)) if path == link.path_generation => least.min(min_rtt),
            _ => min_rtt,
        };
        self.least = Some((link.path_generation, least));
        (!link.relayed).then(|| rtt.saturating_sub(least))
    }
}

/// `queue` held to `most`, what the path can hold. A [`SEVERE`] one stays: on
/// a path with little buffer the video waits in its sender's own streams,
/// where the round trip does not show it.
pub(crate) fn held(queue: Duration, most: Option<Duration>) -> Duration {
    match most {
        Some(most) if queue < SEVERE => queue.min(most),
        _ => queue,
    }
}

/// One sender's entry on the wire.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Wire {
    queue_us: u64,
    p50_us: u64,
    max_us: u64,
    frames: u32,
    /// The path changed lately: the queue is no signal yet
    /// ([`Report::settling`]). Absent from older peers, which never say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    settling: bool,
}

/// What a viewer's fresh report says of the path to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Heard {
    /// The standing queue.
    Queue(Duration),
    /// Its path changed lately: no queue signal either way yet.
    Settling,
}

impl Heard {
    /// The standing queue, if this is one.
    pub(crate) fn queue(self) -> Option<Duration> {
        match self {
            Self::Queue(queue) => Some(queue),
            Self::Settling => None,
        }
    }
}

/// Each sender's entry, by endpoint id.
pub(crate) type Reports = BTreeMap<String, Wire>;

/// The track's value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Value {
    /// What this end measured of each sender's video.
    #[serde(default)]
    peers: Reports,
    /// The video rate this end sends at, in bits per second, while it
    /// follows one viewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sending_bps: Option<u64>,
}

/// What one call measures and hears, held by the call.
#[derive(Debug, Default)]
pub(crate) struct Forward {
    /// What we measure of each peer's stream.
    // carried-state: scope=call, ends=drops with its MediaCall (media_call_close); a new path restarts a peer's measure
    measured: Mutex<HashMap<EndpointId, ForwardDelay>>,
    /// The longest queue the path from each peer can hold
    /// ([`RoundTrip::most`]), as of the last look.
    // carried-state: scope=call, ends=each look at the link writes it anew (video.rs); drops with its MediaCall
    bounds: Mutex<HashMap<EndpointId, Option<Duration>>>,
    /// What each viewer last reported of ours, and when it arrived.
    // carried-state: scope=call, ends=read only within FRESH (1 s) of arrival; drops with its MediaCall
    heard: Mutex<HashMap<EndpointId, (Instant, Report)>>,
    /// The rate our video goes out at, while it follows one viewer.
    sending: Mutex<Option<u64>>,
    /// The rate each peer last said it sends its video at, and when.
    // carried-state: scope=call, ends=read only within FRESH (1 s) of arrival; drops with its MediaCall
    senders: Mutex<HashMap<EndpointId, (Instant, u64)>>,
}

impl Forward {
    /// A video frame from `peer` arrived at `arrival` over path `path` (any
    /// value that changes with the path), stamped `pts_us`. Its wait beyond
    /// the fastest recent frame on that path, if it had timing. A new path
    /// starts the measure over ([`ForwardDelay::record`]).
    pub(crate) fn record(&self, peer: EndpointId, arrival: Instant, pts_us: u64, path: u64) -> Option<Duration> {
        lock(&self.measured)
            .entry(peer)
            .or_default()
            .record(arrival, pts_us, path)
    }

    /// The path from `peer` holds a queue of at most `most`, if that is known.
    pub(crate) fn bound(&self, peer: EndpointId, most: Option<Duration>) {
        lock(&self.bounds).insert(peer, most);
    }

    /// What `viewer` last reported on the path to it, if fresh: the
    /// standing queue, or [`Heard::Settling`] while its path's baseline is
    /// new.
    pub(crate) fn queue_to(&self, viewer: &EndpointId, now: Instant) -> Option<Heard> {
        lock(&self.heard)
            .get(viewer)
            .filter(|(at, _)| now.saturating_duration_since(*at) <= FRESH)
            .map(|(_, report)| {
                if report.settling {
                    Heard::Settling
                } else {
                    Heard::Queue(report.queue)
                }
            })
    }

    /// Our video now goes out at `bps`, or follows no one viewer (`None`).
    pub(crate) fn set_sending(&self, bps: Option<u64>) {
        *lock(&self.sending) = bps;
    }

    /// The rate `peer` last said it sends its video at, if fresh.
    pub(crate) fn sending_from(&self, peer: &EndpointId, now: Instant) -> Option<u64> {
        lock(&self.senders)
            .get(peer)
            .filter(|(at, _)| now.saturating_duration_since(*at) <= FRESH)
            .map(|(_, bps)| *bps)
    }

    /// The track's next value, if there is anything to say.
    fn take_value(&self) -> Option<Value> {
        let value = Value {
            peers: self.take_reports(),
            sending_bps: *lock(&self.sending),
        };
        (!value.peers.is_empty() || value.sending_bps.is_some()).then_some(value)
    }

    /// What we measured since the last call, per sender, for the track.
    fn take_reports(&self) -> Reports {
        let bounds = lock(&self.bounds);
        lock(&self.measured)
            .iter_mut()
            .filter_map(|(peer, meter)| {
                let mut report = meter.report()?;
                report.queue = held(report.queue, bounds.get(peer).copied().flatten());
                Some((
                    peer.to_string(),
                    Wire {
                        queue_us: report.queue.as_micros() as u64,
                        p50_us: report.p50.as_micros() as u64,
                        max_us: report.max.as_micros() as u64,
                        frames: report.frames,
                        settling: report.settling,
                    },
                ))
            })
            .collect()
    }

    fn heard(&self, viewer: EndpointId, wire: Wire) {
        let report = Report {
            queue: Duration::from_micros(wire.queue_us),
            p50: Duration::from_micros(wire.p50_us),
            max: Duration::from_micros(wire.max_us),
            frames: wire.frames,
            settling: wire.settling,
        };
        lock(&self.heard).insert(viewer, (Instant::now(), report));
    }

    fn sends(&self, peer: EndpointId, bps: u64) {
        lock(&self.senders).insert(peer, (Instant::now(), bps));
    }
}

/// Create the report track (milliseconds, the value track's default
/// timescale) on a call broadcast being published: at [`PRIORITY`], each
/// update a group of its own.
///
/// Not deltas (the writer's default), which keep every change of the call in
/// the group the first value opened, one stream. A reader joins at the live
/// edge, and one whose subscribe arrived after that group opened (late on a
/// congested link) waited for a next group that never came: in the lab, on
/// a 250 kbps link, one side in five heard no report all call, with no
/// error. A group per update costs a full value each time (about 200 bytes,
/// 8 kbps) and gives a late or behind reader the next one within
/// [`PERIOD`].
pub(crate) fn create_track(
    broadcast: &iroh_live::moq_net::broadcast::Producer,
) -> Result<iroh_live::ValueWriter<Value>, iroh_live::ValueError> {
    let opts = iroh_live::ValueOpts::default()
        .with_priority(PRIORITY)
        .with_deltas(false);
    iroh_live::ValueWriter::with_opts(broadcast, TRACK, opts)
}

/// Publish call `call`'s measurements and sending rate every [`PERIOD`] until
/// the call or the writer goes.
pub(crate) fn spawn_reporter(call: u64, writer: iroh_live::ValueWriter<Value>) -> tokio::task::JoinHandle<()> {
    crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut interval = tokio::time::interval(PERIOD);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Some(call) = crate::media::lookup(call) else {
                return;
            };
            let Some(value) = call.forward.take_value() else {
                continue;
            };
            if let Err(error) = writer.update(&value) {
                tracing::info!(target: "quality", call = call.id, %error, "forward reports: not published, stopping");
                return;
            }
        }
    })
}

/// Read what `peer` reports of our stream (`me`), and the rate it sends at,
/// from its broadcast into call `call`, until the subscription ends.
/// The reader stops when the returned guard drops.
///
/// The reader subscribes at [`PRIORITY`] (iroh-live's `value_track` reads at
/// 0, under video). A failed read, or a track that ends (the peer published
/// a new broadcast), opens the track again on the broadcast that serves the
/// subscription then, after [`reopen_wait`]; until 2026-12-13 the first
/// error ended the reader for the rest of the call. A peer that publishes no
/// such track is asked again, less and less often.
pub(crate) fn spawn_reader(
    call: u64,
    peer: EndpointId,
    me: EndpointId,
    subscription: &iroh_live::Subscription,
) -> Reader {
    let subscription = subscription.clone();
    let me = me.to_string();
    Reader(crate::util::TOKIO_EXECUTOR.spawn(async move {
        let mut failures = 0u32;
        loop {
            let error = match open(&subscription) {
                Ok(mut reader) => loop {
                    match reader.latest().await {
                        Ok(Some(value)) => {
                            if failures > 0 {
                                tracing::info!(target: "quality", call, failures, "forward reports: reading again");
                                failures = 0;
                            }
                            let Some(call) = crate::media::lookup(call) else {
                                return;
                            };
                            if let Some(wire) = value.value.peers.get(&me) {
                                call.forward.heard(peer, *wire);
                            }
                            if let Some(bps) = value.value.sending_bps {
                                call.forward.sends(peer, bps);
                            }
                        }
                        Ok(None) => break "the track ended".to_string(),
                        Err(error) => break error.to_string(),
                    }
                },
                Err(error) => error.to_string(),
            };
            failures += 1;
            if failures == 1 {
                tracing::info!(target: "quality", call, %error, "forward reports: track lost, opening again");
            }
            tokio::select! {
                () = subscription.closed() => return,
                () = tokio::time::sleep(reopen_wait(failures)) => {}
            }
        }
    }))
}

/// Track [`TRACK`] of the broadcast that serves `subscription` now, read at
/// [`PRIORITY`], refusing a value over [`MAX_BYTES`].
fn open(
    subscription: &iroh_live::Subscription,
) -> Result<iroh_live::json::snapshot::Consumer<Value>, iroh_live::moq_net::Error> {
    let track = subscription.broadcast().track(TRACK)?;
    Ok(iroh_live::json::snapshot::Consumer::new(track, read_config()))
}

/// The reader's settings: a value over [`MAX_BYTES`] is refused before it
/// is parsed (the Security invariant in AGENTS.md).
fn read_config() -> iroh_live::json::snapshot::consumer::Config {
    let mut config = iroh_live::json::snapshot::consumer::Config::default();
    config.priority = PRIORITY;
    config.max_size = Some(MAX_BYTES);
    config
}

/// The wait before the track opens again after `failures` failed reads in a
/// row (one or more).
fn reopen_wait(failures: u32) -> Duration {
    REOPEN_AFTER
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(REOPEN_MAX)
}

/// A running report reader; dropping it stops the reader.
pub(crate) struct Reader(tokio::task::JoinHandle<()>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(seed: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn a_delay_report_past_the_bound_is_refused() {
        assert_eq!(read_config().max_size, Some(MAX_BYTES));
        let worst = Wire {
            queue_us: 99_000_000,
            p50_us: 99_000_000,
            max_us: 99_000_000,
            frames: 99_999,
            settling: true,
        };
        let value = Value {
            peers: (1..=64).map(|n| (id(n).to_string(), worst)).collect(),
            sending_bps: Some(99_000_000),
        };
        let size = serde_json::to_string(&value).expect("encodes").len();
        assert!(size < MAX_BYTES * 3 / 4, "a large call's value fits: {size}");
    }

    #[test]
    fn a_viewers_report_reaches_its_sender_while_fresh() {
        let sender = id(1);
        let viewer = Forward::default();
        let start = Instant::now();
        for n in 0..10u32 {
            let sent = Duration::from_millis(33) * n;
            viewer.record(sender, start + sent, 1_000 + sent.as_micros() as u64, 0);
        }
        let reports = viewer.take_reports();
        let wire = reports.get(&sender.to_string()).expect("the sender's entry");
        assert_eq!((wire.queue_us, wire.frames), (0, 10));
        assert!(viewer.take_reports().is_empty(), "nothing new arrived");

        // Across the wire and into the sender's call.
        let value = Value {
            peers: reports,
            sending_bps: None,
        };
        let text = serde_json::to_string(&value).expect("encodes");
        assert!(!text.contains("settling"), "only said while true: {text}");
        let back: Value = serde_json::from_str(&text).expect("decodes");
        let ours = Forward::default();
        let from = id(2);
        ours.heard(from, back.peers[&sender.to_string()]);
        let now = Instant::now();
        assert_eq!(ours.queue_to(&from, now), Some(Heard::Queue(Duration::ZERO)));
        assert_eq!(ours.queue_to(&id(3), now), None, "another viewer reported nothing");
        assert_eq!(
            ours.queue_to(&from, now + FRESH * 2),
            None,
            "a stale report is not used"
        );
    }

    /// What a viewer reports of frames that turned `late_ms` late on a path
    /// that `bound`s its queue so.
    fn reported(late_ms: u64, bound: Option<Duration>) -> Duration {
        let sender = id(1);
        let viewer = Forward::default();
        let start = Instant::now();
        for n in 0..60u32 {
            let sent = Duration::from_millis(33) * n;
            let late = Duration::from_millis(if n < 10 { 0 } else { late_ms });
            viewer.record(sender, start + sent + late, 1_000 + sent.as_micros() as u64, 0);
        }
        viewer.bound(sender, bound);
        Duration::from_micros(viewer.take_reports()[&sender.to_string()].queue_us)
    }

    /// Frames 40 ms late on a path whose round trip grew by 4 ms: the phones
    /// were slow, not the path. A relay's round trip says nothing of it, and
    /// 300 ms is late whatever the round trip says.
    #[test]
    fn a_wait_the_round_trip_does_not_show_is_no_queue() {
        let ms = Duration::from_millis;
        let link = LinkSample {
            rtt: Some(ms(11)),
            min_rtt: Some(ms(7)),
            ..LinkSample::default()
        };
        let direct = RoundTrip::default().most(&link);
        let relayed = RoundTrip::default().most(&LinkSample { relayed: true, ..link });
        assert_eq!(reported(40, direct), ms(4));
        assert_eq!(reported(40, relayed), ms(40));
        assert_eq!(reported(300, direct), ms(300));
    }

    /// A queue that stands so long that the sample's minimum holds it too
    /// still shows; another path starts over.
    #[test]
    fn a_queue_that_stands_does_not_become_the_least_round_trip() {
        let ms = Duration::from_millis;
        let link = |rtt, min_rtt, path_generation| LinkSample {
            rtt: Some(ms(rtt)),
            min_rtt: Some(ms(min_rtt)),
            path_generation,
            ..LinkSample::default()
        };
        let mut path = RoundTrip::default();
        assert_eq!(path.most(&link(10, 10, 0)), Some(ms(0)));
        assert_eq!(path.most(&link(35, 35, 0)), Some(ms(25)));
        assert_eq!(path.most(&link(60, 60, 1)), Some(ms(0)));
    }

    /// A viewer whose path just changed says so, and its sender reads no
    /// queue from it; an older viewer's entry (no such field) reads as
    /// settled.
    #[test]
    fn a_new_path_reaches_the_sender_as_settling() {
        let sender = id(1);
        let viewer = Forward::default();
        let start = Instant::now();
        for n in 0..10u32 {
            let sent = Duration::from_millis(33) * n;
            viewer.record(sender, start + sent, 1_000 + sent.as_micros() as u64, 0);
        }
        viewer.take_reports();
        for n in 10..20u32 {
            let sent = Duration::from_millis(33) * n;
            viewer.record(
                sender,
                start + sent + Duration::from_millis(150),
                1_000 + sent.as_micros() as u64,
                1,
            );
        }
        let value = Value {
            peers: viewer.take_reports(),
            sending_bps: None,
        };
        let text = serde_json::to_string(&value).expect("encodes");
        let back: Value = serde_json::from_str(&text).expect("decodes");
        let ours = Forward::default();
        let from = id(2);
        ours.heard(from, back.peers[&sender.to_string()]);
        let now = Instant::now();
        assert_eq!(ours.queue_to(&from, now), Some(Heard::Settling));
        assert_eq!(ours.queue_to(&from, now).and_then(Heard::queue), None);

        let old: Wire =
            serde_json::from_str(r#"{"queue_us":40000,"p50_us":0,"max_us":0,"frames":5}"#).expect("decodes");
        ours.heard(from, old);
        assert_eq!(ours.queue_to(&from, now), Some(Heard::Queue(Duration::from_millis(40))));
    }

    #[test]
    fn a_failed_read_opens_the_track_again_less_and_less_often() {
        assert_eq!(reopen_wait(1), REOPEN_AFTER);
        assert_eq!(reopen_wait(2), REOPEN_AFTER * 2);
        assert_eq!(reopen_wait(4), REOPEN_AFTER * 8);
        assert_eq!(reopen_wait(5), REOPEN_MAX);
        assert_eq!(reopen_wait(u32::MAX), REOPEN_MAX);
    }

    #[test]
    fn a_senders_rate_reaches_its_viewer_while_fresh() {
        let sender = Forward::default();
        assert!(sender.take_value().is_none(), "nothing to say");
        sender.set_sending(Some(450_000));
        let value = sender.take_value().expect("the rate alone is worth sending");
        let text = serde_json::to_string(&value).expect("encodes");
        assert!(!text.contains("queue_us"), "{text}");

        let back: Value = serde_json::from_str(&text).expect("decodes");
        let viewer = Forward::default();
        let from = id(1);
        viewer.sends(from, back.sending_bps.expect("the rate"));
        let now = Instant::now();
        assert_eq!(viewer.sending_from(&from, now), Some(450_000));
        assert_eq!(viewer.sending_from(&id(2), now), None);
        assert_eq!(viewer.sending_from(&from, now + FRESH * 2), None, "stale");

        sender.set_sending(None);
        assert!(sender.take_value().is_none(), "following no one viewer");
    }

    /// Any report a peer can publish (crates/idfon-stress).
    #[test]
    fn any_report() {
        let sample = r#"{"peers":{"me":{"queue_us":4000,"p50_us":9000,"max_us":20000,"frames":6,"settling":true}},"sending_bps":300000}"#;
        idfon_stress::text("delay reports", &[sample], |text| {
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                return;
            };
            let ours = Forward::default();
            for wire in value.peers.values() {
                ours.heard(id(1), *wire);
            }
            if let Some(bps) = value.sending_bps {
                ours.sends(id(1), bps);
            }
            ours.queue_to(&id(1), Instant::now());
            assert_eq!(ours.sending_from(&id(1), Instant::now()), value.sending_bps);
        });
    }
}
