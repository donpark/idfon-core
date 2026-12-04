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
        }
    }

    /// One video frame arrived at `arrival`, stamped `pts_us` by the sender.
    /// A frame stamped 0 carries no timing and is skipped.
    pub fn record(&mut self, arrival: Instant, pts_us: u64) {
        if pts_us == 0 {
            return;
        }
        let origin = *self.origin.get_or_insert(arrival);
        let arrival_us = arrival
            .saturating_duration_since(origin)
            .as_micros()
            .min(i64::MAX as u128) as i64;
        let delay = arrival_us.saturating_sub(pts_us.min(i64::MAX as u64) as i64);
        let Some(wait) = self.baseline.wait(arrival, delay) else {
            return;
        };
        self.waits.push(wait);
        while self
            .recent
            .front()
            .is_some_and(|(at, _)| arrival.saturating_duration_since(*at) > WINDOW)
        {
            self.recent.pop_front();
        }
        self.recent.push_back((arrival, wait));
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
        };
        self.waits.clear();
        Some(report)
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
        if self
            .last
            .is_some_and(|last| (delay - last).abs() > DISCONTINUITY_US)
        {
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
            Some((start, min)) if now.saturating_duration_since(*start) < BUCKET => {
                *min = (*min).min(delay)
            }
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
            meter.record(arrival, offset_us + sent.as_micros() as u64);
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
            if n < 60 { 20 * MS } else { 80 * MS }
        });
        meter.report();
        let later = start + 33 * MS * 120;
        feed(
            &mut meter,
            later,
            6,
            33 * MS,
            1_000 + (33_000 * 120),
            |_| 80 * MS,
        );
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
                meter.record(
                    start + sent + 20 * MS + behind(n),
                    1_000 + sent.as_micros() as u64,
                );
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
        feed(&mut meter, later, 6, 33 * MS, 1_000 + 33_000 * 60, |_| {
            100 * MS
        });
        let early = meter.report().expect("frames arrived");
        assert_eq!(early.queue, Duration::ZERO, "{early:?}");
        assert_eq!(early.p50, 80 * MS);
        let after = later + 33 * MS * 6;
        feed(&mut meter, after, 12, 33 * MS, 1_000 + 33_000 * 66, |_| {
            100 * MS
        });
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
        meter.record(start, 1_000);
        let slower = |n: u64| if n == 0 { Duration::ZERO } else { 50 * MS };
        feed(&mut meter, start, 2_000, 20 * MS, 1_000, slower);
        meter.report();
        let later = start + 20 * MS * 2_000;
        feed(
            &mut meter,
            later,
            10,
            20 * MS,
            1_000 + 20_000 * 2_000,
            |_| 50 * MS,
        );
        let report = meter.report().expect("frames arrived");
        assert_eq!(
            report.max,
            Duration::ZERO,
            "40 s later the slower path is the baseline"
        );
    }

    #[test]
    fn nothing_arrived_reports_nothing() {
        let mut meter = ForwardDelay::new();
        assert_eq!(meter.report(), None);
        meter.record(Instant::now(), 0);
        assert_eq!(meter.report(), None);
    }
}
