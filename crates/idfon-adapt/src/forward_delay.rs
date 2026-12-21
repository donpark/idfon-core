//! How late a peer's video arrives, measured where it lands: the queue the
//! sender's own stream builds on the path to this viewer.
//!
//! A round trip cannot tell the two directions apart (docs/media-adaptation.md
//! item 17). In a two-way call the acks for one side's packets ride the other
//! side's uplink, so each side's round trip carries the other's queue; and a
//! link that delivers in batches (iroh-relay's rate limit refills every
//! 100 ms) hides a sender's queue from its own round-trip samples, which QUIC
//! takes from the newest packet each ack covers. The viewer sees neither
//! fault: it compares each frame's arrival with the sender's timestamp.
//!
//! Each frame gives `arrival − pts`. The sender's clock and ours differ by an
//! unknown offset, so only the excess over the smallest recent value counts:
//! that excess is how long the frame waited beyond the fastest delivery seen
//! in [`BASELINE`]. The standing queue is the smallest excess over
//! [`WINDOW`]: a queue delays every frame, while a keyframe delays only the
//! few frames behind it, a burst to pace rather than a rate to cut
//! (OpenH264's stay 15–25 KB at any rate). The viewer reports each report
//! period, and the sender's [`RateControl`](crate::video_rate::RateControl)
//! acts on the standing queue in place of the round trip.
//!
//! The baseline is the path's: each frame names the path it came over, and a
//! new path starts the baseline (and the standing queue) over. A handover
//! from a direct path to the relay adds the relay's detour to every frame;
//! measured against the direct path's fastest delivery, that read as a
//! standing queue for up to [`BASELINE`], and the sender cut its video
//! toward the floor on a link with no queue at all.
//!
//! A fresh baseline says nothing yet either way: it starts at whatever the
//! new path delivers, queue included, so it reads "no queue" on a congested
//! path, and a path that flaps would restart it on every flap. So after a
//! path change the report says it is settling ([`Report::settling`]) until
//! the new path has carried [`SETTLE_FRAMES`] frames over [`SETTLE`]: the
//! sender then holds its rate, neither climbing on the missing queue nor
//! cutting on the old path's.
//!
//! Only video frames are measured. Decoded audio frames leave the decoder
//! late: it holds later frames while it waits for a missing one, and its
//! playout delay moves. In the lab they read 300–390 ms on a path with no
//! queue while video frames on the same path read 5–10 ms.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back the smallest delay is remembered. Long enough that a queue
/// standing for several seconds does not become the baseline; short enough
/// that clock drift between two phones (tens of ppm) stays under a
/// millisecond.
pub const BASELINE: Duration = Duration::from_secs(30);
/// The baseline is the minimum over buckets this long, so it moves on as old
/// buckets expire.
const BUCKET: Duration = Duration::from_secs(5);
/// A jump in `arrival − pts` this large is a new media clock (the publisher
/// restarted, or the track changed), not delay: the stream starts over.
const DISCONTINUITY_US: i64 = 5_000_000;
/// The standing queue is the smallest wait over this long. Longer than a
/// keyframe takes to drain on a link worth sending video on (20 KB at
/// 500 kbps: 320 ms).
pub const WINDOW: Duration = Duration::from_millis(500);
/// After a path change the baseline settles for at least this long ...
pub const SETTLE: Duration = Duration::from_secs(3);
/// ... and over at least this many frames (a second at 30 fps; longer at a
/// low frame rate), before its queue is a signal again.
pub const SETTLE_FRAMES: u32 = 30;

/// What the viewer saw over one report period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// The smallest wait beyond the baseline over [`WINDOW`]: the standing
    /// queue.
    pub queue: Duration,
    /// The median frame's wait beyond the baseline.
    pub p50: Duration,
    /// The worst frame's wait beyond the baseline.
    pub max: Duration,
    /// Frames measured.
    pub frames: u32,
    /// The path changed within [`SETTLE`] (or [`SETTLE_FRAMES`]): the
    /// baseline is new, and the waits above say nothing of a queue yet.
    /// Neither climb nor cut on them.
    pub settling: bool,
}

/// The forward delay of one peer's stream. See the module docs.
#[derive(Debug)]
pub struct ForwardDelay {
    /// Arrivals are counted from here.
    origin: Option<Instant>,
    baseline: Baseline,
    /// Waits beyond the baseline since the last report, in microseconds.
    waits: Vec<u64>,
    /// Each wait over [`WINDOW`] and when its frame arrived, oldest first.
    recent: VecDeque<(Instant, u64)>,
    /// The path the last frame came over.
    path: Option<u64>,
    /// While the baseline settles after a path change: when the new path's
    /// first frame arrived, and the frames since.
    settling: Option<(Instant, u32)>,
}

impl Default for ForwardDelay {
    fn default() -> Self {
        Self::new()
    }
}

impl ForwardDelay {
    pub fn new() -> Self {
        Self {
            origin: None,
            baseline: Baseline::default(),
            waits: Vec::new(),
            recent: VecDeque::new(),
            path: None,
            settling: None,
        }
    }

    /// The path the last frame came over, as [`ForwardDelay::record`] was
    /// told.
    pub fn path(&self) -> Option<u64> {
        self.path
    }

    /// One video frame arrived at `arrival` over path `path`, stamped
    /// `pts_us` by the sender. Its wait beyond the baseline; `None` for a
    /// frame stamped 0 (no timing, skipped) or one that starts the stream
    /// over.
    ///
    /// `path` is any value that changes when the path does (a path
    /// generation); a new one starts the baseline, the standing queue and
    /// the waits since the last report over, so the old path's delivery
    /// never reads as the new one's queue, and the reports settle
    /// ([`Report::settling`]) until the new baseline has had its time.
    pub fn record(&mut self, arrival: Instant, pts_us: u64, path: u64) -> Option<Duration> {
        if pts_us == 0 {
            return None;
        }
        if self.path.replace(path).is_some_and(|last| last != path) {
            self.baseline = Baseline::default();
            self.recent.clear();
            self.waits.clear();
            self.settling = Some((arrival, 0));
        }
        if let Some((since, frames)) = self.settling.as_mut() {
            *frames += 1;
            if *frames >= SETTLE_FRAMES && arrival.saturating_duration_since(*since) >= SETTLE {
                self.settling = None;
            }
        }
        let origin = *self.origin.get_or_insert(arrival);
        let arrival_us = arrival
            .saturating_duration_since(origin)
            .as_micros()
            .min(i64::MAX as u128) as i64;
        let delay = arrival_us.saturating_sub(pts_us.min(i64::MAX as u64) as i64);
        let wait = self.baseline.wait(arrival, delay)?;
        self.waits.push(wait);
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| arrival.saturating_duration_since(*at) > WINDOW)
        {
            self.recent.pop_front();
        }
        self.recent.push_back((arrival, wait));
        Some(Duration::from_micros(wait))
    }

    /// What arrived since the last report, or `None` if nothing did.
    pub fn report(&mut self) -> Option<Report> {
        if self.waits.is_empty() {
            return None;
        }
        self.waits.sort_unstable();
        let queue = self.recent.iter().map(|(_, wait)| *wait).min().unwrap_or(0);
        let report = Report {
            queue: Duration::from_micros(queue),
            p50: Duration::from_micros(self.waits[self.waits.len() / 2]),
            max: Duration::from_micros(*self.waits.last().unwrap_or(&0)),
            frames: self.waits.len().min(u32::MAX as usize) as u32,
            settling: self.settling.is_some(),
        };
        self.waits.clear();
        Some(report)
    }
}

/// The upper edges of [`FrameWaits`]' bins, in milliseconds: 2 ms wide to
/// 40 ms, then 60 and 100; a last bin holds 100 ms and more.
pub const WAIT_EDGES_MS: [u64; 22] = [
    2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 60, 100,
];
/// [`FrameWaits`]' bins per rate band.
pub const WAIT_BINS: usize = WAIT_EDGES_MS.len() + 1;
/// The sender rate bands [`FrameWaits`] splits frames by, by their upper
/// edge in kbps; the last band holds 700 kbps and more.
pub const RATE_EDGES_KBPS: [u64; 4] = [150, 250, 400, 700];
/// [`FrameWaits`]' band names, then the band for frames whose sender rate
/// was unknown (no fresh report from the sender).
pub const RATE_BANDS: [&str; 6] = ["<150k", "150-250k", "250-400k", "400-700k", ">=700k", "unknown"];

/// Every video frame's wait beyond the baseline over a call, binned
/// ([`WAIT_EDGES_MS`]) and split by the rate the sender said it sent at
/// ([`RATE_BANDS`]).
///
/// The standing queue the rate acts on is the smallest wait over
/// [`WINDOW`]; this keeps the frames under it. A phone's cellular uplink
/// read 10-30 ms of queue on 60-95% of its rate ticks whatever it sent
/// (2026-12-11, -12, -13), and its rate stalled at 150-400 kbps. The bins
/// tell the causes apart: a delay that stands on every frame leaves few
/// frames near 0 and a tight band above it at any rate; a wait for the
/// cell's grant of airtime spreads frames from 0 to the grant time (a frame
/// rides a grant audio already asked for); a queue the sender builds moves
/// with its rate. On a clear lab link frames already spread 0-14 ms
/// (encoding, decoding, frame size), so only the bins above that tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameWaits {
    pub bins: [[u32; WAIT_BINS]; RATE_BANDS.len()],
}

impl Default for FrameWaits {
    fn default() -> Self {
        Self {
            bins: [[0; WAIT_BINS]; RATE_BANDS.len()],
        }
    }
}

impl FrameWaits {
    /// One frame waited `wait` while its sender sent at `sender_bps`.
    pub fn record(&mut self, wait: Duration, sender_bps: Option<u64>) {
        let band = match sender_bps {
            Some(bps) => RATE_EDGES_KBPS
                .iter()
                .position(|&edge| bps < edge * 1_000)
                .unwrap_or(RATE_EDGES_KBPS.len()),
            None => RATE_BANDS.len() - 1,
        };
        let ms = wait.as_millis() as u64;
        let bin = WAIT_EDGES_MS
            .iter()
            .position(|&edge| ms < edge)
            .unwrap_or(WAIT_EDGES_MS.len());
        self.bins[band][bin] = self.bins[band][bin].saturating_add(1);
    }

    /// Frames recorded.
    pub fn frames(&self) -> u64 {
        self.bins.iter().flatten().map(|&n| n as u64).sum()
    }

    /// Each band that holds a frame, by name, with its bins.
    pub fn bands(&self) -> impl Iterator<Item = (&'static str, &[u32; WAIT_BINS])> {
        RATE_BANDS
            .iter()
            .zip(self.bins.iter())
            .filter(|(_, bins)| bins.iter().any(|&n| n > 0))
            .map(|(name, bins)| (*name, bins))
    }
}

/// The smallest `arrival − pts` over [`BASELINE`].
#[derive(Debug, Default)]
struct Baseline {
    /// Each bucket's start and its smallest delay, oldest first.
    buckets: VecDeque<(Instant, i64)>,
    last: Option<i64>,
}

impl Baseline {
    /// Fold in one frame's delay; its wait beyond the baseline, in
    /// microseconds, or `None` when the frame starts the stream over.
    fn wait(&mut self, now: Instant, delay: i64) -> Option<u64> {
        if self.last.is_some_and(|last| (delay - last).abs() > DISCONTINUITY_US) {
            self.buckets.clear();
        }
        self.last = Some(delay);
        while self
            .buckets
            .front()
            .is_some_and(|(start, _)| now.saturating_duration_since(*start) > BASELINE)
        {
            self.buckets.pop_front();
        }
        match self.buckets.back_mut() {
            Some((start, min)) if now.saturating_duration_since(*start) < BUCKET => *min = (*min).min(delay),
            _ => self.buckets.push_back((now, delay)),
        }
        let floor = self.buckets.iter().map(|(_, min)| *min).min()?;
        Some(delay.saturating_sub(floor).max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Frames every `spacing`, stamped from a sender clock `offset_us` ahead
    /// of ours, each arriving `delay(n)` after it was stamped.
    fn feed(
        meter: &mut ForwardDelay,
        start: Instant,
        frames: u64,
        spacing: Duration,
        offset_us: u64,
        delay: impl Fn(u64) -> Duration,
    ) {
        for n in 0..frames {
            let sent = spacing * n as u32;
            let arrival = start + sent + delay(n);
            meter.record(arrival, offset_us + sent.as_micros() as u64, 0);
        }
    }

    #[test]
    fn a_clear_path_reads_no_queue_whatever_the_clock_offset() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        feed(&mut meter, start, 30, 33 * MS, 7_000_000_000, |_| 40 * MS);
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.frames, 30);
        assert_eq!(report.max, Duration::ZERO);
    }

    #[test]
    fn a_standing_queue_reads_as_its_length() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        // 2 s clear, then every frame waits 60 ms more.
        feed(&mut meter, start, 120, 33 * MS, 1_000, |n| {
            if n < 60 {
                20 * MS
            } else {
                80 * MS
            }
        });
        meter.report();
        let later = start + 33 * MS * 120;
        feed(&mut meter, later, 6, 33 * MS, 1_000 + (33_000 * 120), |_| 80 * MS);
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.queue, 60 * MS);
        assert_eq!(report.p50, 60 * MS);
        assert_eq!(report.max, 60 * MS);
    }

    #[test]
    fn a_keyframe_is_not_a_standing_queue() {
        // 30 fps on a clear path; every 2 s a keyframe takes 130 ms to send,
        // and the next frames wait behind it.
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        let behind = |n: u64| match n % 60 {
            0 => 130 * MS,
            1 => 100 * MS,
            2 => 70 * MS,
            3 => 40 * MS,
            4 => 10 * MS,
            _ => Duration::ZERO,
        };
        for period in 0..30u64 {
            let first = period * 6;
            for n in first..first + 6 {
                let sent = 33 * MS * n as u32;
                meter.record(start + sent + 20 * MS + behind(n), 1_000 + sent.as_micros() as u64, 0);
            }
            let report = meter.report().expect("frames arrived");
            if period >= 2 {
                assert!(report.queue <= 10 * MS, "period {period}: {report:?}");
            }
        }
    }

    #[test]
    fn the_standing_queue_waits_out_its_window() {
        // A queue that appears at once reads only when it has held a window.
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        feed(&mut meter, start, 60, 33 * MS, 1_000, |_| 20 * MS);
        meter.report();
        let later = start + 33 * MS * 60;
        feed(&mut meter, later, 6, 33 * MS, 1_000 + 33_000 * 60, |_| 100 * MS);
        let early = meter.report().expect("frames arrived");
        assert_eq!(early.queue, Duration::ZERO, "{early:?}");
        assert_eq!(early.p50, 80 * MS);
        let after = later + 33 * MS * 6;
        feed(&mut meter, after, 12, 33 * MS, 1_000 + 33_000 * 66, |_| 100 * MS);
        let held = meter.report().expect("frames arrived");
        assert_eq!(held.queue, 80 * MS, "{held:?}");
    }

    #[test]
    fn batched_delivery_reads_its_spread() {
        // A relay that releases a batch every 100 ms: frames wait 0-99 ms.
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        feed(&mut meter, start, 100, 20 * MS, 5_000, |n| {
            let sent = 20 * n;
            Duration::from_millis(100 - sent % 100)
        });
        let report = meter.report().expect("frames arrived");
        assert!(report.p50 >= 40 * MS && report.p50 <= 60 * MS, "{report:?}");
        assert_eq!(report.max, 80 * MS);
        // Each batch's last frame waits for nothing: no queue stands.
        assert_eq!(report.queue, Duration::ZERO);
    }

    #[test]
    fn a_new_media_clock_starts_over() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        feed(&mut meter, start, 30, 33 * MS, 1_000, |_| 10 * MS);
        meter.report();
        // The publisher restarted: its stamps start again near zero.
        let later = start + Duration::from_secs(20);
        feed(&mut meter, later, 30, 33 * MS, 1_000, |_| 10 * MS);
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.max, Duration::ZERO);
    }

    #[test]
    fn the_baseline_forgets_after_its_window() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        // One very fast frame, then a path 50 ms slower for good.
        meter.record(start, 1_000, 0);
        let slower = |n: u64| if n == 0 { Duration::ZERO } else { 50 * MS };
        feed(&mut meter, start, 2_000, 20 * MS, 1_000, slower);
        meter.report();
        let later = start + 20 * MS * 2_000;
        feed(&mut meter, later, 10, 20 * MS, 1_000 + 20_000 * 2_000, |_| 50 * MS);
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.max, Duration::ZERO, "40 s later the slower path is the baseline");
    }

    /// A handover from a direct path to the relay adds the detour to every
    /// frame. On the same path that reads as a standing queue for up to the
    /// baseline's 30 s; over a new path it starts the baseline over, and no
    /// queue stands.
    #[test]
    fn a_new_path_starts_the_baseline_over() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        let frame = |n: u64| (start + 33 * MS * n as u32, 1_000 + 33_000 * n);
        for n in 0..60 {
            let (sent, pts) = frame(n);
            meter.record(sent + 20 * MS, pts, 1);
        }
        meter.report();
        // The relay's detour: 50 ms more on every frame, on the old path ...
        let mut same = ForwardDelay::new();
        for n in 0..60 {
            let (sent, pts) = frame(n);
            same.record(sent + 20 * MS, pts, 1);
        }
        same.report();
        for n in 60..90 {
            let (sent, pts) = frame(n);
            same.record(sent + 70 * MS, pts, 1);
        }
        let stale = same.report().expect("frames arrived");
        assert_eq!(stale.queue, 50 * MS, "the same path reads the detour as queue");
        // ... and on the new one.
        for n in 60..90 {
            let (sent, pts) = frame(n);
            meter.record(sent + 70 * MS, pts, 2);
        }
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.frames, 30, "only the new path's frames");
        assert_eq!(report.max, Duration::ZERO, "{report:?}");
        assert!(report.settling, "a new baseline says nothing yet: {report:?}");
        assert_eq!(meter.path(), Some(2));
        // Settled once the new path has had its frames and its time.
        for n in 90..160 {
            let (sent, pts) = frame(n);
            meter.record(sent + 70 * MS, pts, 2);
        }
        let report = meter.report().expect("frames arrived");
        assert!(!report.settling, "{report:?}");
        assert_eq!(report.queue, Duration::ZERO, "{report:?}");
        // A queue that then builds on the new path reads.
        for n in 160..190 {
            let (sent, pts) = frame(n);
            meter.record(sent + 130 * MS, pts, 2);
        }
        let report = meter.report().expect("frames arrived");
        assert_eq!(report.queue, 60 * MS, "{report:?}");
        assert!(!report.settling);
    }

    /// A path that flaps on a congested link restarts the baseline at the
    /// congested delivery each time; until a path holds, every report
    /// settles (no signal either way), never a "no queue" the sender would
    /// climb on.
    #[test]
    fn a_flapping_path_reports_settling_until_it_holds() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        let frame = |n: u64| (start + 33 * MS * n as u32, 1_000 + 33_000 * n);
        // Clear on path 1 for 4 s.
        for n in 0..120 {
            let (sent, pts) = frame(n);
            meter.record(sent + 20 * MS, pts, 1);
        }
        assert!(!meter.report().expect("frames arrived").settling);
        // Congested (150 ms more), and the path flips every second.
        let mut n = 120;
        for flap in 0..8u64 {
            for _ in 0..30 {
                let (sent, pts) = frame(n);
                meter.record(sent + 170 * MS, pts, 2 + flap % 2);
                n += 1;
                if n % 6 == 0 {
                    let report = meter.report().expect("frames arrived");
                    assert!(report.settling, "flap {flap}: {report:?}");
                }
            }
        }
        // A path that holds (one more change, then none): once settled, the
        // reports are a signal again.
        let path = 2;
        let mut settled_at = None;
        for k in 0..150 {
            let (sent, pts) = frame(n);
            meter.record(sent + 170 * MS, pts, path);
            n += 1;
            if n % 6 == 0 && settled_at.is_none() && !meter.report().expect("frames arrived").settling {
                settled_at = Some(k);
            }
        }
        let settled_at = settled_at.expect("a held path settles");
        assert!(
            settled_at as u32 >= SETTLE_FRAMES && 33 * MS * settled_at as u32 >= SETTLE - 33 * MS,
            "settled after {settled_at} frames"
        );
    }

    #[test]
    fn nothing_arrived_reports_nothing() {
        let mut meter = ForwardDelay::new();
        assert_eq!(meter.report(), None);
        assert_eq!(meter.record(Instant::now(), 0, 0), None);
        assert_eq!(meter.report(), None);
    }

    #[test]
    fn each_frame_gives_its_wait_beyond_the_baseline() {
        let mut meter = ForwardDelay::new();
        let start = Instant::now();
        assert_eq!(meter.record(start + 20 * MS, 1_000, 0), Some(Duration::ZERO));
        assert_eq!(meter.record(start + 33 * MS + 37 * MS, 34_000, 0), Some(17 * MS));
    }

    #[test]
    fn frame_waits_bin_by_wait_and_sender_rate() {
        let mut waits = FrameWaits::default();
        waits.record(Duration::from_micros(1_999), Some(149_999));
        waits.record(2 * MS, Some(150_000));
        waits.record(19 * MS, Some(262_000));
        waits.record(39 * MS, Some(699_000));
        waits.record(40 * MS, Some(700_000));
        waits.record(99 * MS, Some(2_000_000));
        waits.record(100 * MS, None);
        waits.record(Duration::from_secs(3), None);
        assert_eq!(waits.frames(), 8);
        let bands: Vec<_> = waits.bands().collect();
        let names: Vec<_> = bands.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["<150k", "150-250k", "250-400k", "400-700k", ">=700k", "unknown"]
        );
        let at = |band: usize, bin: usize| waits.bins[band][bin];
        assert_eq!(at(0, 0), 1, "under 2 ms");
        assert_eq!(at(1, 1), 1, "2-4 ms");
        assert_eq!(at(2, 9), 1, "18-20 ms");
        assert_eq!(at(3, 19), 1, "38-40 ms");
        assert_eq!(at(4, 20), 1, "40-60 ms");
        assert_eq!(at(4, 21), 1, "60-100 ms");
        assert_eq!(at(5, WAIT_BINS - 1), 2, "100 ms and more");
    }

    #[test]
    fn frame_waits_list_only_bands_that_hold_frames() {
        let mut waits = FrameWaits::default();
        assert_eq!(waits.bands().count(), 0);
        waits.record(12 * MS, Some(300_000));
        let bands: Vec<_> = waits.bands().map(|(name, bins)| (name, bins[6])).collect();
        assert_eq!(bands, [("250-400k", 1)]);
    }
}
