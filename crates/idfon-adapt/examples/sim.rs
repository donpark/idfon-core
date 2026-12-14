//! Runs the model simulator over a set of links and policies.
//!
//! ```text
//! cargo run -p idfon-adapt --features sim --example sim -- harness [seeds]
//! cargo run -p idfon-adapt --features sim --example sim -- links [seeds]
//! cargo run -p idfon-adapt --features sim --example sim -- tune [seeds] [decode wait]
//! cargo run -p idfon-adapt --features sim --example sim -- policies [seeds] [decode wait] [pace:<multiple>|none] [bogus]
//! cargo run -p idfon-adapt --features sim --example sim -- trace <link> <off|on|down|jit> [seed] [window rtts]
//! cargo run -p idfon-adapt --features sim --example sim -- patchbay [seeds] [decode wait] [window:<rtts>]
//! ```
//!
//! `harness` mirrors `scripts/video-pair.sh`'s Regression Zone runs (compare
//! with the harness to calibrate); `links` runs realistic links (real round
//! trips, plain bottlenecks); `policies` compares SlideUp and SlideDown;
//! `tune` compares rate tunings (`SIM_VARIANTS=today,combo` picks some);
//! `trace` prints the rate changes, the switches and 50 ms rows around each
//! dropout (`down` and `jit` are SlideDown, untuned and tuned); `patchbay`
//! mirrors `scripts/patchbay/video-call.sh`'s cells (compare with the lab).
//! Add `enc:vt` to any command but `patchbay` to encode as VideoToolbox does
//! real camera pictures (`EncoderModel::videotoolbox`) in place of the
//! harness's synthetic camera. Add `floor:on` to lift the climb threshold
//! by the queue's floor (`video_rate::FLOOR_SHARE`; off in calls, see the
//! controller's docs; `SIM_FLOOR_SHARE=0.1` tries another share), `report:off`
//! to steer the rate by the round trip alone (calls before core #88).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use idfon_adapt::sim::{self, Cc, DecodeWait, Delivery, EncoderModel, LinkModel, Report, RungPolicy, Scenario, Still};
use idfon_adapt::video_rate::{QueueSignal, Tuning, FLOOR_SHARE};

fn harness_links() -> Vec<(&'static str, LinkModel)> {
    let direct = LinkModel {
        relayed: false,
        ..LinkModel::plain(1_000_000_000, Duration::from_millis(1), Duration::from_secs(1))
    };
    let bursty = LinkModel {
        burst_bytes: 400_000,
        ..LinkModel::harness_cap(81_250)
    };
    vec![
        ("direct", direct),
        ("cap500", LinkModel::harness_cap(62_500)),
        ("cap1200", LinkModel::harness_cap(150_000)),
        ("bursty", bursty),
    ]
}

/// `enc:vt`: encode as VideoToolbox does real camera pictures.
static VT: AtomicBool = AtomicBool::new(false);
/// `floor:on`: the queue floor under the climb threshold.
static FLOOR_ON: AtomicBool = AtomicBool::new(false);
/// `report:off`: no viewer's report; the round trip steers the rate.
static REPORT_OFF: AtomicBool = AtomicBool::new(false);
/// `still:on`: the picture stands still for 5 s of every 15, sending a
/// quarter of a moving one's frames.
static STILL_ON: AtomicBool = AtomicBool::new(false);

/// A scenario as `harness` builds it, with `enc:vt`, `floor:on`, `still:on` and
/// `report:off` applied.
fn base_scenario(link: LinkModel) -> Scenario {
    let mut scenario = Scenario::harness(link);
    if VT.load(Ordering::Relaxed) {
        scenario.encoder = EncoderModel::videotoolbox();
    }
    scenario.policy.rate_tuning = base_tuning();
    scenario.viewer_report = !REPORT_OFF.load(Ordering::Relaxed);
    if STILL_ON.load(Ordering::Relaxed) {
        scenario.encoder.still = Some(Still {
            every: Duration::from_secs(15),
            lasts: Duration::from_secs(5),
            share: 0.25,
        });
    }
    scenario
}

/// Today's tuning with `floor:on` (and `SIM_FLOOR_SHARE`) applied: what
/// every variant starts from.
fn base_tuning() -> Tuning {
    let floor_share = FLOOR_ON.load(Ordering::Relaxed).then(|| {
        std::env::var("SIM_FLOOR_SHARE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(FLOOR_SHARE)
    });
    Tuning {
        floor_share,
        ..Tuning::default()
    }
}

fn real_links() -> Vec<(&'static str, LinkModel)> {
    let ms = Duration::from_millis;
    vec![
        ("500k-40ms", LinkModel::plain(500_000, ms(40), ms(200))),
        ("1.2M-60ms", LinkModel::plain(1_200_000, ms(60), ms(250))),
        (
            "weak-4g",
            LinkModel {
                jitter: ms(15),
                loss: 0.02,
                ..LinkModel::plain(8_000_000, ms(90), ms(300))
            },
        ),
        (
            "slow-3g",
            LinkModel {
                jitter: ms(30),
                loss: 0.03,
                ..LinkModel::plain(3_000_000, ms(200), ms(600))
            },
        ),
        (
            "cellular-1.5M",
            LinkModel {
                jitter: ms(40),
                loss: 0.05,
                ..LinkModel::plain(1_500_000, ms(300), ms(900))
            },
        ),
        ("bloated-800k", LinkModel::plain(800_000, ms(50), ms(1_500))),
        (
            "cell-wander",
            LinkModel {
                wander: ms(26),
                ..LinkModel::plain(5_000_000, ms(50), ms(300))
            },
        ),
        (
            "policer-600k",
            LinkModel {
                burst_bytes: 150_000,
                ..LinkModel::plain(600_000, ms(50), ms(400))
            },
        ),
        (
            "wifi-0.5%",
            LinkModel {
                jitter: ms(10),
                loss: 0.005,
                ..LinkModel::plain(20_000_000, ms(40), ms(200))
            },
        ),
        (
            "far-relay-0.5%",
            LinkModel {
                jitter: ms(10),
                loss: 0.005,
                relayed: true,
                ..LinkModel::plain(5_000_000, ms(180), ms(400))
            },
        ),
    ]
}

/// `scripts/patchbay/video-call.sh` cells without netem jitter (its per-packet
/// jitter reorders, which QUIC reads as loss). The tbf buffer is one round
/// trip plus its 4 KB burst unless named; losses come in Gilbert-Elliott runs.
fn patchbay_links() -> Vec<(&'static str, LinkModel)> {
    let ms = Duration::from_millis;
    let tbf = |rate: u64, rtt: u64, buffer: Option<u64>| LinkModel {
        burst_bytes: 4096,
        ..LinkModel::plain(rate, ms(rtt), ms(buffer.unwrap_or(rtt + 4096 * 8 * 1000 / rate)))
    };
    let lossy = |rate: u64, rtt: u64, loss: f64, burst: f64| LinkModel {
        loss,
        loss_burst: burst,
        ..tbf(rate, rtt, None)
    };
    vec![
        ("cap500", tbf(500_000, 40, None)),
        ("cap500-buf400", tbf(500_000, 40, Some(400))),
        ("cap1200", tbf(1_200_000, 60, None)),
        ("cap1200-buf400", tbf(1_200_000, 60, Some(400))),
        ("weak-4g", lossy(8_000_000, 90, 0.02, 8.0)),
        ("slow-3g", lossy(3_000_000, 200, 0.03, 10.0)),
        ("cellular", lossy(1_500_000, 300, 0.05, 12.0)),
        // The lab's `-wander` cells: the uplink's delay stands at 16-26 ms, with dips to none.
        (
            "lte-wander",
            LinkModel {
                wander: ms(26),
                ..tbf(40_000_000, 50, Some(100))
            },
        ),
        (
            "cap1200-wander",
            LinkModel {
                wander: ms(26),
                ..tbf(1_200_000, 60, None)
            },
        ),
    ]
}

fn row(name: &str, policy: &str, reports: &[Report], seconds: f64) {
    let n = reports.len() as f64;
    let starved: f64 = reports.iter().map(|r| r.starved().as_secs_f64() * 1000.0).sum::<f64>() / n;
    let count: f64 = reports.iter().map(|r| r.starvations.len() as f64).sum::<f64>() / n;
    let longest = reports.iter().map(|r| r.longest()).max().unwrap_or_default();
    let rungs = reports[0].rung_time.len();
    let share: Vec<String> = (0..rungs)
        .map(|rung| {
            let t: f64 = reports.iter().map(|r| r.rung_time[rung].as_secs_f64()).sum::<f64>() / n;
            format!("{:>3.0}%", 100.0 * t / seconds)
        })
        .collect();
    let switches: f64 = reports.iter().map(|r| r.switches.len() as f64).sum::<f64>() / n;
    let video: f64 = reports.iter().map(|r| r.video_bps as f64).sum::<f64>() / n / 1000.0;
    let concealed: f64 = reports.iter().map(|r| r.concealed as f64).sum::<f64>() / n;
    // Of the rate's ticks, the share held by a middling queue.
    let held: f64 = reports
        .iter()
        .map(|r| f64::from(r.rate_stats.held_queue) / f64::from(r.rate_stats.ticks.max(1)))
        .sum::<f64>()
        / n
        * 100.0;
    println!(
        "{name:>14} {policy:>4} | starved {starved:6.0} ms {count:4.1}x longest {:4} ms | rungs l/m/h {} | switches {switches:4.1} | video {video:5.0} kbps | concealed {concealed:4.0} | held {held:3.0}%",
        longest.as_millis(),
        share.join(" ")
    );
}

fn sweep(links: Vec<(&'static str, LinkModel)>, seeds: u64, prepare: impl Fn(&mut Scenario)) {
    for (name, link) in links {
        for on in [false, true] {
            let reports: Vec<Report> = (1..=seeds)
                .map(|seed| {
                    let mut scenario = base_scenario(link);
                    scenario.policy.rate_control = on;
                    scenario.seed = seed;
                    prepare(&mut scenario);
                    sim::run(&scenario)
                })
                .collect();
            let mut scenario = base_scenario(link);
            prepare(&mut scenario);
            let seconds = scenario.duration.as_secs_f64();
            row(name, if on { "on" } else { "off" }, &reports, seconds);
        }
    }
}

fn trace(link: &str, policy: &str, seed: u64, window: Option<f64>) {
    let link_name = link;
    let links: Vec<_> = harness_links()
        .into_iter()
        .chain(real_links())
        .chain(patchbay_links())
        .collect();
    let Some((_, link)) = links.into_iter().find(|(name, _)| *name == link) else {
        eprintln!("unknown link {link}");
        std::process::exit(2);
    };
    let mut scenario = base_scenario(link);
    scenario.policy.rate_control = policy != "off";
    if policy == "down" {
        scenario.policy.rungs = RungPolicy::SlideDown;
        scenario.policy.rate_start = Some(if link.relayed { 300_000 } else { 700_000 });
    }
    if policy == "jit" {
        let ms = Duration::from_millis;
        scenario.policy.rungs = RungPolicy::SlideDown;
        scenario.policy.rate_start = Some(300_000);
        scenario.policy.rate_tuning = Tuning {
            sent_backoff: Some(0.85),
            overuse: ms(20),
            drop_gap: ms(400),
            jitter_scaled: Some(2.0),
            ..base_tuning()
        };
    }
    scenario.seed = seed;
    scenario.trace = true;
    if real_links().iter().any(|(name, _)| *name == link_name) {
        scenario.delivery = Delivery::LinkRate;
        scenario.duration = Duration::from_secs(60);
    }
    if let Some(rtts) = window {
        scenario.cc = Cc::Window(rtts);
    }
    let report = sim::run(&scenario);
    println!(
        "dropped {} packets, concealed {} frames, mean queue {} ms",
        report.dropped_packets,
        report.concealed,
        report.trace.iter().map(|r| r.queue.as_millis()).sum::<u128>() / report.trace.len().max(1) as u128
    );
    for (at, bps, reason, queue, var) in report.rate_log.iter().take(60) {
        println!(
            "{:6.2}s rate {:5} kbps ({reason}, queue {} ms, rtt var {} ms)",
            at.as_secs_f64(),
            bps / 1000,
            queue.as_millis(),
            var.as_millis()
        );
    }
    for switch in &report.switches {
        println!(
            "{:6.2}s switch {} -> {} ({})",
            switch.at.as_secs_f64(),
            switch.from,
            switch.to,
            switch.reason
        );
    }
    for starvation in &report.starvations {
        println!(
            "{:6.2}s starved {} ms (queue {} ms, srtt over min {} ms when it ran dry)",
            starvation.at.as_secs_f64(),
            starvation.quiet.as_millis(),
            starvation.queue.as_millis(),
            starvation.srtt_excess.as_millis()
        );
        let from = starvation.at.saturating_sub(Duration::from_millis(1_500));
        let to = starvation.at + starvation.quiet + Duration::from_millis(300);
        println!("     t  queue srtt+ late+ playout rung rate video");
        for r in report.trace.iter().filter(|r| r.at >= from && r.at <= to).step_by(2) {
            println!(
                "  {:5.2} {:5} {:5} {:5} {:7} {:>2}/{:<2} {:>5} {:>5}",
                r.at.as_secs_f64(),
                r.queue.as_millis(),
                r.srtt_excess.as_millis(),
                r.latest_excess.as_millis(),
                r.playout.as_millis(),
                r.target_rung,
                r.playing_rung.map_or("-".into(), |p| p.to_string()),
                r.rate_target.map_or("-".into(), |b| (b / 1000).to_string()),
                r.video_bps / 1000
            );
        }
    }
}

/// The rung policies side by side over every link: today's SlideUp with
/// continuous rate, and SlideDown with the rate starting at 300 kbps on a
/// relay and 700 kbps direct.
fn policies(seeds: u64, wait: DecodeWait, cc: Cc, bogus: bool) {
    let harness = harness_links().into_iter().map(|(name, link)| (name, link, false));
    let real = real_links().into_iter().map(|(name, link)| (name, link, true));
    for (name, link, real) in harness.chain(real) {
        for policy in [RungPolicy::SlideUp, RungPolicy::SlideDown] {
            let reports: Vec<Report> = (1..=seeds)
                .map(|seed| {
                    let mut scenario = base_scenario(link);
                    if real {
                        if !bogus {
                            scenario.delivery = Delivery::LinkRate;
                        }
                        scenario.duration = Duration::from_secs(60);
                    }
                    scenario.seed = seed;
                    scenario.cc = cc;
                    scenario.policy.decode_wait = wait;
                    scenario.policy.rungs = policy;
                    if policy == RungPolicy::SlideDown {
                        scenario.policy.rate_start = Some(if link.relayed { 300_000 } else { 700_000 });
                    }
                    sim::run(&scenario)
                })
                .collect();
            let seconds = if real { 60.0 } else { 45.0 };
            let n = reports.len() as f64;
            let mean = |f: &dyn Fn(&Report) -> f64| reports.iter().map(f).sum::<f64>() / n;
            let starved = mean(&|r| r.starved().as_secs_f64() * 1000.0);
            let count = mean(&|r| r.starvations.len() as f64);
            let longest = reports.iter().map(|r| r.longest()).max().unwrap_or_default();
            let frozen = mean(&|r| r.frozen.as_secs_f64() * 1000.0);
            let first = mean(&|r| r.first_frame.map_or(seconds, |at| at.as_secs_f64()) * 1000.0);
            let hd = mean(&|r| r.rung_time[1..].iter().map(Duration::as_secs_f64).sum::<f64>()) / seconds * 100.0;
            let switches = mean(&|r| r.switches.len() as f64);
            let video = mean(&|r| r.video_bps as f64) / 1000.0;
            println!(
                "{name:>14} {:>4} | starved {starved:5.0} ms {count:4.1}x longest {:4} | frozen {frozen:5.0} ms | first {first:4.0} ms | 720p {hd:3.0}% | switches {switches:4.1} | video {video:5.0} kbps",
                if policy == RungPolicy::SlideUp { "up" } else { "down" },
                longest.as_millis(),
            );
        }
    }
}

/// A tuning experiment: name, rung policy, rate tuning, the rate's start on
/// a relay and direct (`None`: today's), the transport.
type Variant = (&'static str, RungPolicy, Tuning, Option<(u64, u64)>, Cc);

/// RateControl variants under SlideDown, over every link with the delivery
/// estimate as BBR reads it through the relay: per link, then a total.
fn tune(seeds: u64, wait: DecodeWait) {
    let ms = Duration::from_millis;
    let base = base_tuning();
    let deep = Tuning {
        backoff: 0.7,
        severe_backoff: 0.5,
        drop_gap: ms(400),
        ..base
    };
    let sent = Tuning {
        sent_backoff: Some(0.85),
        ..base
    };
    let latest = Tuning {
        signal: QueueSignal::Latest,
        ..base
    };
    let early = Tuning {
        overuse: ms(20),
        ..base
    };
    let combo = Tuning {
        sent_backoff: Some(0.85),
        signal: QueueSignal::Latest,
        overuse: ms(20),
        drop_gap: ms(400),
        ..base
    };
    let no_latest = Tuning {
        signal: QueueSignal::Smoothed,
        ..combo
    };
    let recent = Tuning {
        signal: QueueSignal::RecentMin,
        ..combo
    };
    let recent_fast = Tuning {
        climb_free: 0.25,
        ..recent
    };
    let safe = Tuning {
        sent_backoff: Some(0.85),
        drop_gap: ms(400),
        ..base
    };
    let jit = Tuning {
        jitter_scaled: Some(2.0),
        ..no_latest
    };
    let jit_latest = Tuning {
        jitter_scaled: Some(2.0),
        ..combo
    };
    let delivered = Tuning {
        delivered_backoff: Some(0.85),
        ..base
    };
    let delivered_latest = Tuning {
        delivered_backoff: Some(0.85),
        signal: QueueSignal::Latest,
        overuse: ms(20),
        drop_gap: ms(400),
        ..base
    };
    let delivered_fast = Tuning {
        climb_free: 0.25,
        ..delivered_latest
    };
    let fast = Tuning {
        climb_free: 0.25,
        ..combo
    };
    let fast_no_latest = Tuning {
        climb_free: 0.25,
        ..no_latest
    };
    let only = std::env::var("SIM_VARIANTS").ok();
    // (name, rung policy, tuning, start on a relay / direct, transport)
    let variants: Vec<Variant> = vec![
        ("today", RungPolicy::SlideUp, base, None, Cc::Unlimited),
        (
            "base",
            RungPolicy::SlideDown,
            base,
            Some((300_000, 700_000)),
            Cc::Unlimited,
        ),
        (
            "start300",
            RungPolicy::SlideDown,
            base,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "deep",
            RungPolicy::SlideDown,
            deep,
            Some((300_000, 700_000)),
            Cc::Unlimited,
        ),
        (
            "sent",
            RungPolicy::SlideDown,
            sent,
            Some((300_000, 700_000)),
            Cc::Unlimited,
        ),
        (
            "latest",
            RungPolicy::SlideDown,
            latest,
            Some((300_000, 700_000)),
            Cc::Unlimited,
        ),
        (
            "early",
            RungPolicy::SlideDown,
            early,
            Some((300_000, 700_000)),
            Cc::Unlimited,
        ),
        (
            "combo",
            RungPolicy::SlideDown,
            combo,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "no-latest",
            RungPolicy::SlideDown,
            no_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "combo+pace",
            RungPolicy::SlideDown,
            combo,
            Some((300_000, 300_000)),
            Cc::Pace(2.5),
        ),
        (
            "up+no-latest",
            RungPolicy::SlideUp,
            no_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "safe",
            RungPolicy::SlideDown,
            safe,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "jit",
            RungPolicy::SlideDown,
            jit,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "jit-latest",
            RungPolicy::SlideDown,
            jit_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+jit",
            RungPolicy::SlideUp,
            jit,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+jit-l",
            RungPolicy::SlideUp,
            jit_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+combo",
            RungPolicy::SlideUp,
            combo,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "recent",
            RungPolicy::SlideDown,
            recent,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "recent-fast",
            RungPolicy::SlideDown,
            recent_fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+recent",
            RungPolicy::SlideUp,
            recent,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+recent-f",
            RungPolicy::SlideUp,
            recent_fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "dlv",
            RungPolicy::SlideDown,
            delivered,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "dlv-latest",
            RungPolicy::SlideDown,
            delivered_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "dlv-fast",
            RungPolicy::SlideDown,
            delivered_fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+dlv-l",
            RungPolicy::SlideUp,
            delivered_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+dlv-f",
            RungPolicy::SlideUp,
            delivered_fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "fast",
            RungPolicy::SlideDown,
            fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "fast-nl",
            RungPolicy::SlideDown,
            fast_no_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+fast",
            RungPolicy::SlideUp,
            fast,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
        (
            "up+fast-nl",
            RungPolicy::SlideUp,
            fast_no_latest,
            Some((300_000, 300_000)),
            Cc::Unlimited,
        ),
    ]
    .into_iter()
    .filter(|(name, ..)| only.as_deref().is_none_or(|only| only.split(',').any(|o| o == *name)))
    .collect();
    let links: Vec<(&str, LinkModel, bool)> = harness_links()
        .into_iter()
        .map(|(name, link)| (name, link, false))
        .chain(real_links().into_iter().map(|(name, link)| (name, link, true)))
        .collect();
    let mut totals = vec![(0.0, 0.0, 0.0, 0.0, 0.0); variants.len()];
    for (name, link, real) in &links {
        for (index, (variant, policy, tuning, start, cc)) in variants.iter().enumerate() {
            let reports: Vec<Report> = (1..=seeds)
                .map(|seed| {
                    let mut scenario = base_scenario(*link);
                    if *real {
                        scenario.duration = Duration::from_secs(60);
                    }
                    scenario.seed = seed;
                    scenario.cc = *cc;
                    scenario.policy.decode_wait = wait;
                    scenario.policy.rungs = *policy;
                    scenario.policy.rate_start = start.map(|(relay, direct)| if link.relayed { relay } else { direct });
                    scenario.policy.rate_tuning = *tuning;
                    sim::run(&scenario)
                })
                .collect();
            let seconds = if *real { 60.0 } else { 45.0 };
            let n = reports.len() as f64;
            let mean = |f: &dyn Fn(&Report) -> f64| reports.iter().map(f).sum::<f64>() / n;
            // Per minute, so links of either length add up.
            let per_min = 60.0 / seconds;
            let starved = mean(&|r| r.starved().as_secs_f64() * 1000.0) * per_min;
            let count = mean(&|r| r.starvations.len() as f64) * per_min;
            let frozen = mean(&|r| r.frozen.as_secs_f64() * 1000.0) * per_min;
            let hd = mean(&|r| r.rung_time[1..].iter().map(Duration::as_secs_f64).sum::<f64>()) / seconds * 100.0;
            let video = mean(&|r| r.video_bps as f64) / 1000.0;
            let sharp = mean(&|r| r.sharp.as_secs_f64()) / seconds * 100.0;
            let total = &mut totals[index];
            total.4 += sharp / links.len() as f64;
            total.0 += starved;
            total.1 += count;
            total.2 += frozen;
            total.3 += hd / links.len() as f64;
            println!(
                "{name:>14} {variant:>10} | starved {starved:5.0} ms/min {count:4.1}x | frozen {frozen:5.0} ms/min | 720p {hd:3.0}% sharp {sharp:3.0}% | video {video:5.0} kbps"
            );
        }
    }
    println!();
    for ((variant, ..), (starved, count, frozen, hd, sharp)) in variants.iter().zip(totals) {
        println!(
            "{:>14} {variant:>10} | starved {starved:5.0} ms/min {count:4.1}x | frozen {frozen:5.0} ms/min | 720p {hd:3.0}% sharp {sharp:3.0}%",
            "all links"
        );
    }
}

fn decode_wait(spec: &str) -> DecodeWait {
    let ms = |v: &str| Duration::from_millis(v.parse().expect("milliseconds"));
    match spec.split_once(':') {
        Some(("fixed", v)) => DecodeWait::Fixed(ms(v)),
        Some(("target", v)) => DecodeWait::Target { margin: ms(v) },
        _ if spec == "dry" => DecodeWait::WhenDry,
        _ => {
            eprintln!("decode wait: fixed:<ms> | target:<margin ms> | dry");
            std::process::exit(2);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    VT.store(args.iter().any(|a| a == "enc:vt"), Ordering::Relaxed);
    FLOOR_ON.store(args.iter().any(|a| a == "floor:on"), Ordering::Relaxed);
    REPORT_OFF.store(args.iter().any(|a| a == "report:off"), Ordering::Relaxed);
    STILL_ON.store(args.iter().any(|a| a == "still:on"), Ordering::Relaxed);
    let seeds = |at: usize| args.get(at).and_then(|s| s.parse().ok()).unwrap_or(8);
    match args.first().map(String::as_str) {
        Some("harness") => sweep(harness_links(), seeds(1), |_| {}),
        Some("links") => sweep(real_links(), seeds(1), |s| {
            s.delivery = Delivery::LinkRate;
            s.cc = Cc::Unlimited;
            s.duration = Duration::from_secs(60);
        }),
        Some("links-window") => sweep(real_links(), seeds(1), |s| {
            s.delivery = Delivery::LinkRate;
            s.cc = Cc::Window(2.0);
            s.duration = Duration::from_secs(60);
        }),
        // When the audio decoder gives a missing frame up: fixed:<ms>,
        // target:<margin ms>, or dry.
        Some("patchbay") => {
            // [seeds] [decode wait] [window:<rtts>]
            let wait = decode_wait(args.get(2).map_or("fixed:250", String::as_str));
            let cc = args
                .iter()
                .find_map(|a| a.strip_prefix("window:"))
                .map_or(Cc::Unlimited, |rtts| Cc::Window(rtts.parse().expect("window:<rtts>")));
            sweep(patchbay_links(), seeds(1), |s| {
                let patchbay = Scenario::patchbay(s.link);
                s.delivery = patchbay.delivery;
                s.encoder = patchbay.encoder;
                s.rungs = patchbay.rungs;
                s.duration = patchbay.duration;
                s.cc = cc;
                s.policy.decode_wait = wait;
            })
        }
        Some("links-wait") => {
            let wait = decode_wait(args.get(1).map_or("dry", String::as_str));
            sweep(real_links(), seeds(2), |s| {
                s.delivery = Delivery::LinkRate;
                s.cc = Cc::Unlimited;
                s.duration = Duration::from_secs(60);
                s.policy.decode_wait = wait;
            })
        }
        Some("policies") => policies(
            seeds(1),
            decode_wait(args.get(2).map_or("fixed:250", String::as_str)),
            match args.get(3).and_then(|v| v.strip_prefix("pace:")) {
                Some(multiple) => Cc::Pace(multiple.parse().expect("pace multiple")),
                None => Cc::Unlimited,
            },
            // The delivery estimate on real links: right, or what BBR read
            // through the relay (1.1 Gbps).
            args.iter().any(|a| a == "bogus"),
        ),
        Some("tune") => tune(seeds(1), decode_wait(args.get(2).map_or("fixed:250", String::as_str))),
        Some("harness-wait") => {
            let wait = decode_wait(args.get(1).map_or("dry", String::as_str));
            sweep(harness_links(), seeds(2), |s| s.policy.decode_wait = wait)
        }
        Some("spread") => {
            for (name, link) in harness_links() {
                for on in [false, true] {
                    let mut ms: Vec<u128> = (1..=seeds(1))
                        .map(|seed| {
                            let mut scenario = base_scenario(link);
                            scenario.policy.rate_control = on;
                            scenario.seed = seed;
                            sim::run(&scenario).starved().as_millis()
                        })
                        .collect();
                    ms.sort();
                    let n = ms.len();
                    let mean = ms.iter().sum::<u128>() as f64 / n as f64;
                    let sd = (ms.iter().map(|&m| (m as f64 - mean).powi(2)).sum::<f64>() / n as f64).sqrt();
                    println!(
                        "{name:>8} {:>3} | mean {mean:5.0} sd {sd:5.0} | min {:4} p25 {:4} p50 {:4} p75 {:4} max {:4} ms",
                        if on { "on" } else { "off" },
                        ms[0], ms[n / 4], ms[n / 2], ms[3 * n / 4], ms[n - 1]
                    );
                }
            }
        }
        Some("trace") => trace(
            args.get(1).map_or("cap500", String::as_str),
            args.get(2).map_or("on", String::as_str),
            args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1),
            args.get(4).and_then(|s| s.parse().ok()),
        ),
        _ => {
            eprintln!("usage: sim harness [seeds] | links [seeds] | trace <link> <on|off> [seed]");
            std::process::exit(2);
        }
    }
}
