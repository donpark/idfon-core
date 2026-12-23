//! The controllers on whatever a peer says (crates/idfon-stress): its frames'
//! timestamps, its catalog's rungs, the rate it says it sends and the queue it
//! says it sees. Nothing panics, and no answer leaves its bounds.

use std::time::{Duration, Instant};

use idfon_adapt::{
    call_quality::CallQuality,
    forward_delay::{ForwardDelay, FrameWaits},
    slide_down::SlideDown,
    tile_budget::WatchTrouble,
    upload_guard::{UploadGuard, Viewers},
    video_rate::{start_from, Link, RateControl, RateMemory},
    video_rung::{Rung, SlideUp},
    LinkSample,
};
use idfon_stress::Rng;

#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

/// The largest timestamp the video watch hands over (µs, iroh-c-ffi video.rs).
const LAST_PTS: u64 = 1 << 62;

/// The next frame's timestamp: mostly a step on, at times anywhere.
fn next_pts(rng: &mut Rng, pts: u64) -> u64 {
    match rng.below(8) {
        0 => rng.number() % LAST_PTS,
        1 => pts,
        _ => (pts + rng.below(200_000) as u64).min(LAST_PTS),
    }
}

/// Ours to measure: some milliseconds, at times half a minute.
fn later(rng: &mut Rng, now: Instant) -> Instant {
    now + Duration::from_millis(if rng.one_in(16) { 30_000 } else { rng.below(300) as u64 })
}

fn maybe(rng: &mut Rng) -> Option<u64> {
    (!rng.one_in(3)).then(|| rng.number())
}

fn rungs(rng: &mut Rng) -> Vec<Rung> {
    let rung = |rng: &mut Rng, n: usize| Rung {
        name: format!("r{}", n % 3),
        bitrate: maybe(rng),
    };
    (0..rng.below(5)).map(|n| rung(rng, n)).collect()
}

#[test]
fn frames_with_any_timestamps() {
    let start = Instant::now();
    idfon_stress::rounds("frame delays", |rng| {
        let (mut now, mut pts, mut path) = (start, rng.number() % LAST_PTS, 0);
        let (mut delay, mut waits, mut trouble) = (ForwardDelay::new(), FrameWaits::default(), WatchTrouble::new(now));
        for _ in 0..24 {
            (now, pts) = (later(rng, now), next_pts(rng, pts));
            path += u64::from(rng.one_in(12));
            if let Some(wait) = delay.record(now, pts, path) {
                waits.record(wait, maybe(rng));
            }
            trouble.frame(now, pts);
            trouble.troubled(now);
            if rng.one_in(6) {
                delay.report();
            }
        }
    });
}

#[test]
fn rungs_of_any_size() {
    let start = Instant::now();
    idfon_stress::rounds("rung policies", |rng| {
        let (rungs, mut now, mut pts) = (rungs(rng), start, rng.number() % LAST_PTS);
        let top = rungs.len().max(1);
        let mut down = SlideDown::new(rungs.clone(), now);
        let mut up = SlideUp::new(rungs, now, None, Some("r1"));
        for _ in 0..24 {
            (now, pts) = (later(rng, now), next_pts(rng, pts));
            let link = LinkSample {
                delivery: maybe(rng),
                throughput: maybe(rng),
                ..LinkSample::default()
            };
            let said = maybe(rng);
            let steps = match rng.below(4) {
                0 => [down.audio_dry(now), up.audio_dry(now)],
                1 => [down.tick(now, said), up.tick(now, Some(&link))],
                _ => [down.frame(now, pts), up.frame(now, pts)],
            };
            for step in steps.into_iter().flatten() {
                assert!(step.to < top, "a rung there is");
            }
            down.set_playing(Some("r0"), now);
            let playing = up.target_name().to_owned();
            up.set_playing(Some(&playing), now);
        }
    });
}

#[test]
fn reports_of_any_queue_or_rate() {
    let start = Instant::now();
    idfon_stress::rounds("viewer reports", |rng| {
        let mut now = start;
        let (floor, ceiling) = (150_000, 1_500_000);
        let mut rate = RateControl::new(start_from(maybe(rng), ceiling), floor, ceiling);
        let (mut memory, mut guard, mut quality) = (
            RateMemory::default(),
            UploadGuard::new(100_000, now),
            CallQuality::new(),
        );
        for _ in 0..24 {
            now = later(rng, now);
            let forward = maybe(rng).map(Duration::from_micros);
            rate.sample(
                now,
                Link {
                    rtt: Some(Duration::from_millis(40)),
                    min_rtt: Some(Duration::from_millis(30)),
                    forward,
                    settling: rng.one_in(8),
                    ..Link::default()
                },
            );
            assert!((floor..=ceiling).contains(&rate.applied()), "within its bounds");
            memory.record(now, rng.number());
            memory.settled(now);
            let queues = [forward, maybe(rng).map(Duration::from_micros)];
            guard.tick(
                now,
                Viewers {
                    queues: &queues,
                    focus_pulled: rng.one_in(2),
                },
            );
            assert!(guard.state().tile_bps <= 100_000);
            quality.video(now, rng.number(), rng.number());
            quality.now(now);
        }
    });
}
