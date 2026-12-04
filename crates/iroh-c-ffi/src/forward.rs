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
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

/// The latest-value track name in each call broadcast.
pub(crate) const TRACK: &str = "rx";
/// How often each end publishes what it measured.
const PERIOD: Duration = Duration::from_millis(200);
/// A report older than this is not used: the peer stopped measuring (no
/// frames, or a stalled path), and the round trip is all there is.
const FRESH: Duration = Duration::from_millis(1_000);

/// One sender's entry on the wire.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Wire {
    queue_us: u64,
    p50_us: u64,
    max_us: u64,
    frames: u32,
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
    measured: Mutex<HashMap<EndpointId, ForwardDelay>>,
    /// What each viewer last reported of ours, and when it arrived.
    heard: Mutex<HashMap<EndpointId, (Instant, Report)>>,
    /// The rate our video goes out at, while it follows one viewer.
    sending: Mutex<Option<u64>>,
    /// The rate each peer last said it sends its video at, and when.
    senders: Mutex<HashMap<EndpointId, (Instant, u64)>>,
}

impl Forward {
    /// A video frame from `peer` arrived at `arrival`, stamped `pts_us`.
    pub(crate) fn record(&self, peer: EndpointId, arrival: Instant, pts_us: u64) {
        lock(&self.measured)
            .entry(peer)
            .or_default()
            .record(arrival, pts_us);
    }

    /// The standing queue `viewer` last reported on the path to it, if fresh.
    pub(crate) fn queue_to(&self, viewer: &EndpointId, now: Instant) -> Option<Duration> {
        lock(&self.heard)
            .get(viewer)
            .filter(|(at, _)| now.saturating_duration_since(*at) <= FRESH)
            .map(|(_, report)| report.queue)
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
        lock(&self.measured)
            .iter_mut()
            .filter_map(|(peer, meter)| {
                let report = meter.report()?;
                Some((
                    peer.to_string(),
                    Wire {
                        queue_us: report.queue.as_micros() as u64,
                        p50_us: report.p50.as_micros() as u64,
                        max_us: report.max.as_micros() as u64,
                        frames: report.frames,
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
        };
        lock(&self.heard).insert(viewer, (Instant::now(), report));
    }

    fn sends(&self, peer: EndpointId, bps: u64) {
        lock(&self.senders).insert(peer, (Instant::now(), bps));
    }
}

/// Create the report track on a call broadcast being published.
pub(crate) fn create_track(
    broadcast: &iroh_live::moq_net::broadcast::Producer,
) -> Result<iroh_live::ValueWriter<Value>, iroh_live::moq_net::Error> {
    let info = iroh_live::moq_net::track::Info::default()
        .with_timescale(iroh_live::moq_net::Timescale::MILLI);
    let track = broadcast
        .create_track(TRACK, info)
        .ok_or(iroh_live::moq_net::Error::Duplicate)?;
    Ok(iroh_live::ValueWriter::new(track, Default::default()))
}

/// Publish call `call`'s measurements and sending rate every [`PERIOD`] until
/// the call or the writer goes.
pub(crate) fn spawn_reporter(
    call: u64,
    writer: iroh_live::ValueWriter<Value>,
) -> tokio::task::JoinHandle<()> {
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
                tracing::debug!(target: "quality", call = call.id, %error, "forward report not published");
                return;
            }
        }
    })
}

/// Read what `peer` reports of our stream (`me`), and the rate it sends at,
/// from its broadcast into call `call`, until the subscription ends.
/// The reader stops when the returned guard drops.
pub(crate) fn spawn_reader(
    call: u64,
    peer: EndpointId,
    me: EndpointId,
    subscription: &iroh_live::Subscription,
) -> Option<Reader> {
    let mut reader = subscription.value_track::<Value>(TRACK).ok()?;
    let me = me.to_string();
    Some(Reader(crate::util::TOKIO_EXECUTOR.spawn(async move {
        loop {
            match reader.latest().await {
                Ok(Some(value)) => {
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
                // The subscription closed, or the peer publishes no reports.
                Ok(None) | Err(_) => return,
            }
        }
    })))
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
    fn a_viewers_report_reaches_its_sender_while_fresh() {
        let sender = id(1);
        let viewer = Forward::default();
        let start = Instant::now();
        for n in 0..10u32 {
            let sent = Duration::from_millis(33) * n;
            viewer.record(sender, start + sent, 1_000 + sent.as_micros() as u64);
        }
        let reports = viewer.take_reports();
        let wire = reports
            .get(&sender.to_string())
            .expect("the sender's entry");
        assert_eq!((wire.queue_us, wire.frames), (0, 10));
        assert!(viewer.take_reports().is_empty(), "nothing new arrived");

        // Across the wire and into the sender's call.
        let value = Value { peers: reports, sending_bps: None };
        let text = serde_json::to_string(&value).expect("encodes");
        let back: Value = serde_json::from_str(&text).expect("decodes");
        let ours = Forward::default();
        let from = id(2);
        ours.heard(from, back.peers[&sender.to_string()]);
        let now = Instant::now();
        assert_eq!(ours.queue_to(&from, now), Some(Duration::ZERO));
        assert_eq!(
            ours.queue_to(&id(3), now),
            None,
            "another viewer reported nothing"
        );
        assert_eq!(
            ours.queue_to(&from, now + FRESH * 2),
            None,
            "a stale report is not used"
        );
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
}
