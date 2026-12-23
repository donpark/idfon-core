//! Model simulator: one direction of a 1:1 call over a bottleneck link, in
//! simulated time, driving the real controllers.
//!
//! A publishes audio and a simulcast video ladder; B listens and watches.
//! [`SlideUp`] runs at B and picks the rung, [`RateControl`] runs at A (when
//! the policy enables it) and sets the bitrate, both fed the way iroh-c-ffi
//! feeds them in a call. Everything else is a model, each a simplification
//! to check against the harness (`scripts/video-pair.sh`) and patchbay:
//!
//! - **Link** ([`LinkModel`]): a token-bucket shaper (`burst_bytes` deep; one
//!   packet deep is a plain link) in front of a drop-tail FIFO of `buffer`
//!   at the link rate, then half the round trip of propagation, random loss
//!   and jitter (order kept), and a wander: an extra delay that stands
//!   whatever is sent, with short dips to none ([`LinkModel::wander`]). The
//!   return path never queues.
//! - **Transport** ([`Cc`]): audio before video, as the stream priorities say,
//!   but only among packets not yet sent. With [`Cc::Unlimited`] everything
//!   leaves at once, which is what an estimate that reads the path as
//!   1 Gbps amounts to (BBR through iroh-relay's limiter, 2026-12-03); with
//!   [`Cc::Window`] at most that many round trips of the true link rate is in
//!   flight. Every packet is acknowledged one way-trip after it arrives; the
//!   round trip follows RFC 9002 (smoothed 7/8 old + 1/8 new). A lost packet
//!   is sent again when the packets after it are acknowledged, one eighth of
//!   a round trip later.
//! - **Encoder** ([`EncoderModel`]): a rung encodes only while watched, from
//!   a keyframe, at `efficiency` of its target (VideoToolbox aims about 30%
//!   under its limit), a keyframe every `gop`, keyframes `keyframe_ratio`
//!   times a delta frame, delta frames log-normally spread. A retune applies
//!   from the next frame.
//! - **Switches**: on a climb B subscribes to the new rung and keeps showing
//!   the old one until the new one's first frame arrives, then unsubscribes
//!   the old one. On a drop it lets the old one go at once (moq-ext-player's
//!   `release_incumbent`: "stepping down: letting go of the rendition on
//!   screen so the next can arrive") and shows nothing new until the lower
//!   rung's first frame. Each message takes one way-trip; a rung sends until
//!   its unsubscribe lands.
//! - **Viewer's report** (with [`Scenario::viewer_report`]): B measures every
//!   frame it shows with [`ForwardDelay`] and reports the standing queue
//!   every 200 ms; the report reaches A a one-way trip later and steers the
//!   rate in place of the round trip for 1 s, as iroh-c-ffi's `forward` does.
//! - **Audio** ([`AudioModel`]): 20 ms frames in talk spurts, silence withheld
//!   with a declared pause. Playout is `idfon_media::seam::PacedPlayback`:
//!   it prebuffers to a target that follows the worst arrival jitter over
//!   10 s (60-200 ms), plays 20 ms chunks, re-prebuffers after running dry,
//!   and counts a starvation from when it ran dry outside a pause until a
//!   full chunk plays again; past 400 ms it trims back to the target. In
//!   front of it, the decoder hands frames over in order (one frame per
//!   group, moq-audio's 20 ms join): it waits for a missing frame until the
//!   newest frame here is [`DECODE_MAX_DELAY`] past it (moq-mux's
//!   `Delay::max`, iroh-c-ffi media.rs), then rebuilds it from the next
//!   frame (in-band FEC or DRED, moq-audio's recovering decode) and drops its
//!   late copy. Jitter is measured on the frames the decoder hands over.
//!
//! Not modelled: group skips in the player, CPU, the B→A direction, cross
//! traffic, path changes.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::forward_delay::ForwardDelay;
use crate::slide_down::SlideDown;
use crate::video_rate::{Link, RateControl, RateStats, Tuning, FLOOR_BPS, SENT_SPAN, TICK as RATE_TICK};
use crate::video_rung::{Rung as LadderRung, SlideUp, Step};
use crate::LinkSample;

const MS: Duration = Duration::from_millis(1);
/// How often B reports what it measured (iroh-c-ffi `forward::PERIOD`).
const FORWARD_PERIOD: Duration = Duration::from_millis(200);
/// How long A reads a report (iroh-c-ffi `forward::FRESH`).
const FORWARD_FRESH: Duration = Duration::from_millis(1_000);
/// Payload bytes per packet.
const MTU: u32 = 1_200;
const AUDIO_FRAME: Duration = Duration::from_millis(20);
const PLAYOUT_CHUNK: Duration = Duration::from_millis(20);
/// The link sampler's period (iroh-live).
const SAMPLE_EVERY: Duration = Duration::from_millis(200);
/// How often B's video loop ticks the rung policy (iroh-c-ffi video.rs).
const RUNG_TICK: Duration = Duration::from_millis(100);
/// The link sampler's loss and send-rate window.
const WINDOW: Duration = Duration::from_secs(2);
/// Playout targets (seam.rs ArrivalJitter).
const PLAYOUT_MIN: Duration = Duration::from_millis(60);
const PLAYOUT_MAX: Duration = Duration::from_millis(200);
/// PacedPlayback's queue ceiling: past it, it trims back to the target.
const PLAYOUT_CEILING: Duration = Duration::from_millis(400);
/// How long the audio decoder waits for a missing frame, measured from the
/// newest frame here (iroh-c-ffi media.rs `decode.delay.max`).
pub const DECODE_MAX_DELAY: Duration = Duration::from_millis(250);
const JITTER_SPAN: Duration = Duration::from_secs(10);
/// How often a trace row is kept.
/// The least a rung above the lowest needs to look sharp.
pub const SHARP_BPS: u64 = 300_000;
/// A gap between shown frames longer than this freezes the picture.
pub const FROZEN: Duration = Duration::from_millis(100);
const TRACE_EVERY: Duration = Duration::from_millis(50);

/// The bottleneck.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkModel {
    pub rate_bps: u64,
    /// The round trip with no queue.
    pub rtt: Duration,
    /// How many bytes pass at once after a quiet spell (a policer's bucket,
    /// iroh-relay's limiter). One packet is a plain link.
    pub burst_bytes: u64,
    /// The FIFO's capacity, as time at the link rate.
    pub buffer: Duration,
    /// The fraction of packets lost at random.
    pub loss: f64,
    /// The mean run of consecutive losses, in packets (netem's Gilbert-Elliott
    /// model, as patchbay's `loss_burst_pkts` sets it). At most 1 loses each
    /// packet on its own.
    pub loss_burst: f64,
    /// Extra one-way delay, uniform up to this.
    pub jitter: Duration,
    /// An extra one-way delay up to this, whatever is sent: 60-100% of it,
    /// held 0.3-1.5 s at a time, and one step in ten a dip to none for
    /// 100-200 ms (the dips set the viewer's baseline). A model of the
    /// 10-30 ms a phone's cellular uplink read on 95% of its ticks in two
    /// real calls (2026-12-11, 2026-12-12), not of the radio. Kept under
    /// the rate's overuse threshold (30 ms), as the phone's readings were: the
    /// wander alone never drops the rate.
    pub wander: Duration,
    pub relayed: bool,
    /// Bytes each packet costs beyond its payload: IP, UDP and QUIC on a
    /// direct path, plus relay framing and TLS through a relay.
    pub overhead: u32,
}

impl LinkModel {
    /// A plain link: `rate_bps`, `rtt`, a buffer of `buffer`.
    pub fn plain(rate_bps: u64, rtt: Duration, buffer: Duration) -> Self {
        Self {
            rate_bps,
            rtt,
            burst_bytes: u64::from(MTU + 40),
            buffer,
            loss: 0.0,
            loss_burst: 1.0,
            jitter: Duration::ZERO,
            wander: Duration::ZERO,
            relayed: false,
            overhead: 40,
        }
    }

    /// `scripts/video-pair.sh --cap <bytes_per_second>`: loopback through
    /// iroh-relay, whose rx limiter lets a quarter second through at once and
    /// queues the rest in TCP buffers. The overhead is calibrated: with it a
    /// climb to medium on `--cap 62500` runs audio dry ~1.4 s in, as the
    /// harness did (2026-12-03); at 40 bytes it took over 3 s.
    pub fn harness_cap(bytes_per_second: u64) -> Self {
        Self {
            rate_bps: bytes_per_second * 8,
            rtt: Duration::from_millis(1),
            burst_bytes: bytes_per_second / 4,
            buffer: Duration::from_secs(4),
            loss: 0.0,
            loss_burst: 1.0,
            jitter: Duration::ZERO,
            wander: Duration::ZERO,
            relayed: true,
            overhead: 80,
        }
    }
}

/// What the transport's delivery-rate estimate reads (the rung policy checks
/// it against the next rung).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Delivery {
    /// A fixed reading: the harness read 100 Mbps to 1 Tbps on a 500 kbps link.
    Fixed(u64),
    /// The link's true rate.
    LinkRate,
    /// This multiple of the link's rate. On patchbay's real bottlenecks the
    /// estimate calls read (cwnd over the round trip) is 2-8x the link, p50
    /// about 3x (2026-12-03).
    Scaled(f64),
}

/// How much the transport lets into the network.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cc {
    /// Everything at once.
    Unlimited,
    /// At most this many round trips (with no queue) of the true link rate in
    /// flight, and never less than four packets.
    Window(f64),
    /// Everything at once, except that video leaves no faster than this
    /// multiple of what its encoders target, as WebRTC's pacer sends (2.5 by
    /// default). Audio is not paced.
    Pace(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncoderModel {
    /// The fraction of its configured rate the encoder actually produces.
    pub efficiency: f64,
    /// The fraction of a retuned (lower) target it produces.
    pub retuned_efficiency: f64,
    /// A keyframe's size over an average delta frame's.
    pub keyframe_ratio: f64,
    pub gop: Duration,
    /// The spread of delta-frame sizes (log-normal sigma).
    pub size_sigma: f64,
    pub fps: u32,
    /// From a subscription landing to the first frame.
    pub startup: Duration,
    /// Stretches where the picture stands still; `None`, a picture that
    /// always moves.
    pub still: Option<Still>,
}

/// Stretches where the picture stands still (a phone set down, a camera
/// flip) and the encoder sends a share of what it sends of a moving one: a
/// real call's (2026-12-13) sent rate fell to a quarter of its target after
/// a flip, and the target's sent cap followed it down.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Still {
    /// One stretch starts this often, the first `every` in.
    pub every: Duration,
    pub lasts: Duration,
    /// The share of its moving size each frame keeps.
    pub share: f64,
}

impl Still {
    /// The picture stands still at `now`.
    fn at(&self, now: Duration) -> bool {
        now >= self.every && now.as_nanos() % self.every.as_nanos() < self.lasts.as_nanos()
    }
}

impl EncoderModel {
    /// What the harness's synthetic camera gives VideoToolbox (2026-12-03):
    /// medium sent 506 kbps of 700, keyframes 3.7 KB against 2.1 KB deltas,
    /// and a retuned rung read a median 0.55-0.6 of its target at every
    /// rate from 200 kbps to 2 Mbps. That 0.6 came off the 2 s sent meter,
    /// which lags a climbing target and which the simulator models on its
    /// own ([`SentMeter`]), so it counts the lag twice; it stays because the
    /// harness calibration (item 13) was made with it. Phones send real
    /// camera pictures: [`Self::videotoolbox`].
    pub fn harness() -> Self {
        Self {
            efficiency: 0.72,
            retuned_efficiency: 0.6,
            keyframe_ratio: 1.8,
            gop: Duration::from_secs(2),
            size_sigma: 0.6,
            fps: 30,
            startup: Duration::from_millis(50),
            still: None,
        }
    }

    /// VideoToolbox on real footage (Xiph's 720p talking head through an
    /// M4, 2026-12-03): 0.68-0.70 of its target at every rung, codec and
    /// rate from 200 kbps to 2 Mbps, before and after a retune, which lands
    /// within the second. A keyframe every 2 s holds about five frames of
    /// the target (its 5-frame `DataRateLimits` window): HEVC about 8x a
    /// delta frame on low and medium (14-15 KB at 700 kbps) and 5x on high;
    /// H.264 9-11x. Phones encode HEVC since the switch (core #69). Not the
    /// default anywhere: against the harness, the simulator with this model
    /// starves 2-3x more than the real calls did (item 16).
    pub fn videotoolbox() -> Self {
        Self {
            efficiency: 0.7,
            retuned_efficiency: 0.7,
            keyframe_ratio: 8.0,
            ..Self::harness()
        }
    }

    /// OpenH264 on patchbay's synthetic camera (2026-12-03): it sends what it
    /// is asked for, before and after a retune (p50 0.95-1.34x), with a
    /// keyframe every 2 s of 20-24 KB on medium at 700 kbps against ~2.6 KB
    /// deltas (3 KB against 0.8 KB on low at 200 kbps). On real footage it
    /// sends 1.0x too, with keyframes of 4.2 KB on low, 15.4 KB on medium
    /// and 34.5 KB on high, so the lab's figures stand.
    pub fn openh264() -> Self {
        Self {
            efficiency: 1.0,
            retuned_efficiency: 1.0,
            keyframe_ratio: 7.0,
            ..Self::harness()
        }
    }
}

/// One rung of the published ladder.
#[derive(Debug, Clone, PartialEq)]
pub struct RungModel {
    pub name: String,
    pub bitrate: u64,
    /// The smallest keyframe the encoder makes at this rung's picture size,
    /// in bytes, however low its target (0: keyframes scale with the target).
    pub keyframe_floor: u32,
}

/// The call ladder (iroh-c-ffi media.rs `live_video_rungs_for`).
pub fn call_ladder() -> Vec<RungModel> {
    [("low", 200_000), ("medium", 700_000), ("high", 2_000_000)]
        .into_iter()
        .map(|(name, bitrate)| RungModel {
            name: name.into(),
            bitrate,
            keyframe_floor: 0,
        })
        .collect()
}

/// The call ladder as OpenH264 encodes it on patchbay (2026-12-03): a
/// keyframe stays 15.5 KB on medium's 720p even at a 170 kbps target, and
/// 1.6 KB on low's 360p at 100 kbps.
pub fn openh264_ladder() -> Vec<RungModel> {
    let floors = [1_600, 15_500, 15_500];
    call_ladder()
        .into_iter()
        .zip(floors)
        .map(|(rung, keyframe_floor)| RungModel { keyframe_floor, ..rung })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioModel {
    /// Bytes per 20 ms frame, before headers.
    pub frame_bytes: u32,
    pub talk: Duration,
    pub pause: Duration,
}

impl AudioModel {
    /// The harness: 2.5 s of talk, 1.5 s of silence, 53 kbps published
    /// (the publisher's `sent` count, before transport headers).
    pub fn harness() -> Self {
        Self {
            frame_bytes: 132,
            talk: Duration::from_millis(2_500),
            pause: Duration::from_millis(1_500),
        }
    }
}

/// Which controllers run.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// [`RateControl`] at the publisher.
    pub rate_control: bool,
    /// The rung the last call settled on, for [`SlideUp`]'s start.
    pub start_hint: Option<String>,
    /// How long the audio decoder waits for a missing frame.
    pub decode_wait: DecodeWait,
    /// The viewer's rung policy.
    pub rungs: RungPolicy,
    /// Where [`RateControl`] starts; `None` starts at the second rung's
    /// configured rate, as the 1:1 driver does today.
    pub rate_start: Option<u64>,
    /// [`RateControl`]'s thresholds.
    pub rate_tuning: Tuning,
}

/// Which rung policy the viewer runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RungPolicy {
    SlideUp,
    SlideDown,
}

/// The viewer's rung policy, either kind.
enum Abr {
    Up(SlideUp),
    Down(SlideDown),
}

impl Abr {
    fn name(&self, rung: usize) -> &str {
        match self {
            Abr::Up(abr) => abr.name(rung),
            Abr::Down(abr) => abr.name(rung),
        }
    }

    fn target_name(&self) -> &str {
        match self {
            Abr::Up(abr) => abr.target_name(),
            Abr::Down(abr) => abr.target_name(),
        }
    }

    fn set_playing(&mut self, name: Option<&str>, now: Instant) {
        match self {
            Abr::Up(abr) => abr.set_playing(name, now),
            Abr::Down(abr) => abr.set_playing(name, now),
        }
    }

    fn frame(&mut self, now: Instant, pts_us: u64) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.frame(now, pts_us),
            Abr::Down(abr) => abr.frame(now, pts_us),
        }
    }

    fn audio_dry(&mut self, now: Instant) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.audio_dry(now),
            Abr::Down(abr) => abr.audio_dry(now),
        }
    }

    /// `sending` is the publisher's rate, which SlideDown reads as the call
    /// reports it (iroh-c-ffi `forward`), here without the report's delay.
    fn tick(&mut self, now: Instant, link: Option<&LinkSample>, sending: Option<u64>) -> Option<Step> {
        match self {
            Abr::Up(abr) => abr.tick(now, link),
            Abr::Down(abr) => {
                if let Some(link) = link {
                    abr.set_path(link.path_generation, now);
                }
                abr.tick(now, sending)
            }
        }
    }
}

/// When the audio decoder gives a missing frame up and rebuilds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodeWait {
    /// Once the newest frame here is this far past it (moq-mux's
    /// `Delay::max`); calls use [`DECODE_MAX_DELAY`].
    Fixed(Duration),
    /// Once the newest frame is playout's prebuffer target less `margin`
    /// past it.
    Target { margin: Duration },
    /// When playout would otherwise run dry and a later frame is here.
    WhenDry,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scenario {
    pub link: LinkModel,
    pub delivery: Delivery,
    pub cc: Cc,
    pub encoder: EncoderModel,
    pub rungs: Vec<RungModel>,
    pub audio: AudioModel,
    pub policy: Policy,
    pub duration: Duration,
    pub seed: u64,
    /// Keep a [`TraceRow`] every 50 ms.
    pub trace: bool,
    /// B reports the queue it measures on A's video, and A's rate reads it
    /// in place of the round trip (calls since 2026-12-04, core #88).
    pub viewer_report: bool,
}

impl Scenario {
    /// The harness on `link`, with today's controllers.
    pub fn harness(link: LinkModel) -> Self {
        Self {
            link,
            delivery: Delivery::Fixed(1_000_000_000),
            cc: Cc::Unlimited,
            encoder: EncoderModel::harness(),
            rungs: call_ladder(),
            audio: AudioModel::harness(),
            policy: Policy {
                rate_control: true,
                start_hint: None,
                decode_wait: DecodeWait::Fixed(DECODE_MAX_DELAY),
                rungs: RungPolicy::SlideUp,
                rate_start: None,
                rate_tuning: Tuning::default(),
            },
            duration: Duration::from_secs(45),
            seed: 1,
            trace: false,
            viewer_report: true,
        }
    }

    /// A `scripts/patchbay/video-call.sh` call on `link`: OpenH264, the
    /// delivery estimate as calls read it there, 50 s.
    pub fn patchbay(link: LinkModel) -> Self {
        Self {
            delivery: Delivery::Scaled(3.0),
            encoder: EncoderModel::openh264(),
            rungs: openh264_ladder(),
            duration: Duration::from_secs(50),
            ..Self::harness(link)
        }
    }
}

/// One audio dropout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Starvation {
    pub at: Duration,
    pub quiet: Duration,
    /// The link queue when playout ran dry, and the smoothed round trip over
    /// its minimum then: what a delay signal could have seen.
    pub queue: Duration,
    pub srtt_excess: Duration,
}

/// A rung change B made.
#[derive(Debug, Clone, PartialEq)]
pub struct Switch {
    pub at: Duration,
    pub from: String,
    pub to: String,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TraceRow {
    pub at: Duration,
    pub queue: Duration,
    pub srtt_excess: Duration,
    pub latest_excess: Duration,
    pub playout: Duration,
    pub target_rung: usize,
    pub playing_rung: Option<usize>,
    pub rate_target: Option<u64>,
    /// Video bits sent into the link over the row.
    pub video_bps: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub starvations: Vec<Starvation>,
    pub switches: Vec<Switch>,
    /// Time B showed each rung, by rung index.
    pub rung_time: Vec<Duration>,
    /// Video bits B received per second, on average.
    pub video_bps: u64,
    pub rate_changes: usize,
    pub dropped_packets: u64,
    /// Audio frames lost and concealed rather than waited for.
    pub concealed: u64,
    /// How long the picture stood still: every gap between shown frames
    /// past [`FROZEN`], summed.
    pub frozen: Duration,
    /// When B showed its first frame.
    pub first_frame: Option<Duration>,
    /// With `trace`: every rate change (when, bps, why, queue, rtt variation).
    pub rate_log: Vec<(Duration, u64, &'static str, Duration, Duration)>,
    /// How long B showed a rung above the lowest encoding at
    /// [`SHARP_BPS`] or more: 720p that looks like 720p.
    pub sharp: Duration,
    pub trace: Vec<TraceRow>,
    /// What the rate control did, tick by tick.
    pub rate_stats: RateStats,
}

impl Report {
    pub fn starved(&self) -> Duration {
        self.starvations.iter().map(|s| s.quiet).sum()
    }

    pub fn longest(&self) -> Duration {
        self.starvations.iter().map(|s| s.quiet).max().unwrap_or_default()
    }
}

/// xorshift64*: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Log-normal with mean 1.
    fn lognormal(&mut self, sigma: f64) -> f64 {
        let (u1, u2) = (self.unit().max(1e-12), self.unit());
        let normal = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
        (sigma * normal - sigma * sigma / 2.0).exp()
    }
}

#[derive(Debug, Clone, Copy)]
enum Payload {
    Audio {
        seq: u64,
    },
    /// The declared pause: a marker group, in order with the frames.
    Pause {
        seq: u64,
    },
    Video {
        rung: usize,
        frame: u64,
        pts: Duration,
    },
}

#[derive(Debug, Clone, Copy)]
struct Packet {
    bytes: u32,
    payload: Payload,
    sent_at: Duration,
}

/// A control message on its way from B to A.
#[derive(Debug, Clone, Copy)]
enum Control {
    Subscribe(usize),
    Unsubscribe(usize),
}

struct Bottleneck {
    model: LinkModel,
    queue: VecDeque<Packet>,
    queued_bytes: u64,
    tokens: f64,
    last_arrival: Duration,
    /// Arrival time at B, the packet, whether it is lost.
    flying: VecDeque<(Duration, Packet, bool)>,
    /// In a loss burst ([`LinkModel::loss_burst`]).
    losing: bool,
    /// The wander's delay now, and when it next changes.
    wander: Duration,
    wander_until: Duration,
}

impl Bottleneck {
    fn new(model: LinkModel) -> Self {
        Self {
            model,
            queue: VecDeque::new(),
            queued_bytes: 0,
            tokens: model.burst_bytes as f64,
            last_arrival: Duration::ZERO,
            flying: VecDeque::new(),
            losing: false,
            wander: Duration::ZERO,
            wander_until: Duration::ZERO,
        }
    }

    /// The wander's delay at `now` ([`LinkModel::wander`]).
    fn wander(&mut self, now: Duration, rng: &mut Rng) -> Duration {
        if self.model.wander.is_zero() {
            return Duration::ZERO;
        }
        if now >= self.wander_until {
            let (share, held_ms) = if rng.unit() < 0.1 {
                (0.0, 100.0 + rng.unit() * 100.0)
            } else {
                (0.6 + 0.4 * rng.unit(), 300.0 + rng.unit() * 1200.0)
            };
            self.wander = self.model.wander.mul_f64(share);
            self.wander_until = now + Duration::from_millis(held_ms as u64);
        }
        self.wander
    }

    /// Whether the next packet is lost: independently at [`LinkModel::loss`],
    /// or in Gilbert-Elliott runs averaging [`LinkModel::loss_burst`] packets
    /// at the same long-run rate (patchbay: r = 1/B, p = L / (B (1 - L))).
    fn lose(&mut self, rng: &mut Rng) -> bool {
        let (loss, burst) = (self.model.loss, self.model.loss_burst);
        if burst <= 1.0 || loss <= 0.0 {
            return rng.unit() < loss;
        }
        let loss = loss.min(0.999);
        self.losing = if self.losing {
            rng.unit() >= 1.0 / burst
        } else {
            rng.unit() < loss / (burst * (1.0 - loss))
        };
        self.losing
    }

    fn capacity(&self) -> u64 {
        (self.model.rate_bps as f64 / 8.0 * self.model.buffer.as_secs_f64()) as u64
    }

    /// Takes a packet; false when the buffer is full (dropped).
    fn enqueue(&mut self, packet: Packet) -> bool {
        if self.queued_bytes + u64::from(packet.bytes) > self.capacity().max(u64::from(MTU + self.model.overhead)) {
            return false;
        }
        self.queued_bytes += u64::from(packet.bytes);
        self.queue.push_back(packet);
        true
    }

    /// The queue's length as time at the link rate.
    fn delay(&self) -> Duration {
        Duration::from_secs_f64(self.queued_bytes as f64 * 8.0 / self.model.rate_bps as f64)
    }

    fn step(&mut self, now: Duration, rng: &mut Rng) {
        let depth = (self.model.burst_bytes as f64).max(f64::from(MTU + self.model.overhead));
        self.tokens = (self.tokens + self.model.rate_bps as f64 / 8.0 * MS.as_secs_f64()).min(depth);
        while let Some(head) = self.queue.front() {
            if self.tokens < f64::from(head.bytes) {
                break;
            }
            let packet = self.queue.pop_front().expect("head");
            self.tokens -= f64::from(packet.bytes);
            self.queued_bytes -= u64::from(packet.bytes);
            let jitter = self.model.jitter.mul_f64(rng.unit());
            let wander = self.wander(now, rng);
            let arrival = (now + self.model.rtt / 2 + jitter + wander).max(self.last_arrival);
            self.last_arrival = arrival;
            let lost = self.lose(rng);
            self.flying.push_back((arrival, packet, lost));
        }
    }
}

/// RFC 9002 round-trip estimate, as noq keeps it.
#[derive(Default)]
struct RttEstimate {
    smoothed: Option<Duration>,
    latest: Option<Duration>,
    min: Option<Duration>,
    /// The smallest since the sampler last took it.
    recent_min: Option<Duration>,
    /// RFC 9002's variation: 3/4 old + 1/4 |smoothed - latest|.
    var: Option<Duration>,
}

impl RttEstimate {
    fn sample(&mut self, rtt: Duration) {
        self.latest = Some(rtt);
        self.min = Some(self.min.map_or(rtt, |min| min.min(rtt)));
        self.recent_min = Some(self.recent_min.map_or(rtt, |min| min.min(rtt)));
        self.var = Some(match (self.var, self.smoothed) {
            (Some(var), Some(srtt)) => (var * 3 + srtt.abs_diff(rtt)) / 4,
            _ => rtt / 2,
        });
        self.smoothed = Some(match self.smoothed {
            None => rtt,
            Some(srtt) => (srtt * 7 + rtt) / 8,
        });
    }
}

struct Encoder {
    rung: usize,
    configured: u64,
    first_frame: Duration,
    frames: u64,
    /// When each frame was produced and its size in bits.
    produced: VecDeque<(Duration, u64)>,
}

impl Encoder {
    /// Bits per second over the last second, as the publisher's stats say.
    fn bitrate(&self, now: Duration) -> Option<u64> {
        let since = now.saturating_sub(Duration::from_secs(1));
        let bits: u64 = self
            .produced
            .iter()
            .filter(|(at, _)| *at > since)
            .map(|(_, bits)| bits)
            .sum();
        (bits > 0).then_some(bits)
    }
}

/// `PacedPlayback`.
struct Playout {
    queued: Duration,
    started: bool,
    next: Duration,
    paused: bool,
    epoch: u64,
    dry: Option<(Duration, u64)>,
    dry_count: u64,
    last_arrival: Option<Duration>,
    jitter: VecDeque<(Duration, Duration)>,
    /// The next frame to decode, and frames here ahead of it.
    expected: u64,
    /// By sequence: whether it is the pause marker.
    ahead: std::collections::BTreeMap<u64, bool>,
    concealed: u64,
    decode_wait: DecodeWait,
}

/// How many frames past a missing one the decoder waits for before giving
/// it up: until everything it could present (to the next frame's start)
/// trails the newest content by `wait`.
fn give_up_frames(wait: Duration) -> u64 {
    wait.as_micros().div_ceil(AUDIO_FRAME.as_micros()).max(1) as u64
}

impl Playout {
    fn new(decode_wait: DecodeWait) -> Self {
        Self {
            decode_wait,
            queued: Duration::ZERO,
            started: false,
            next: Duration::ZERO,
            paused: false,
            epoch: 0,
            dry: None,
            dry_count: 0,
            last_arrival: None,
            jitter: VecDeque::new(),
            expected: 0,
            ahead: std::collections::BTreeMap::new(),
            concealed: 0,
        }
    }

    /// The decoder hands over what is in order, giving up a missing frame
    /// once the newest frame here is far enough past it.
    fn release(&mut self, now: Duration) {
        loop {
            while let Some(marker) = self.ahead.remove(&self.expected) {
                self.expected += 1;
                if marker {
                    self.pause();
                } else {
                    self.write(now);
                }
            }
            let (Some((&next, _)), Some((&newest, _))) = (self.ahead.first_key_value(), self.ahead.last_key_value())
            else {
                return;
            };
            let wait = match self.decode_wait {
                DecodeWait::Fixed(wait) => wait,
                DecodeWait::Target { margin } => self.target().saturating_sub(margin),
                DecodeWait::WhenDry if self.queued < PLAYOUT_CHUNK => Duration::ZERO,
                DecodeWait::WhenDry => return,
            };
            if newest - self.expected < give_up_frames(wait) {
                return;
            }
            // Rebuilt from the next frame's redundancy.
            while self.expected < next {
                self.expected += 1;
                self.concealed += 1;
                self.write(now);
            }
        }
    }

    /// One frame into `PacedPlayback`.
    fn write(&mut self, now: Duration) {
        self.paused = false;
        if let Some(last) = self.last_arrival {
            let wall = now.saturating_sub(last);
            let deviation = wall.abs_diff(AUDIO_FRAME);
            self.jitter.push_back((now, deviation));
        }
        while self
            .jitter
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > JITTER_SPAN)
        {
            self.jitter.pop_front();
        }
        self.last_arrival = Some(now);
        self.queued += AUDIO_FRAME;
        if self.queued > PLAYOUT_CEILING {
            self.queued = self.target();
        }
    }

    fn target(&self) -> Duration {
        self.jitter
            .iter()
            .map(|(_, dev)| *dev)
            .max()
            .unwrap_or_default()
            .clamp(PLAYOUT_MIN, PLAYOUT_MAX)
    }

    fn frame(&mut self, now: Duration, seq: u64) {
        if seq < self.expected {
            // A late copy of a frame already rebuilt.
            return;
        }
        self.ahead.insert(seq, false);
        self.release(now);
    }

    fn marker(&mut self, now: Duration, seq: u64) {
        if seq >= self.expected {
            self.ahead.insert(seq, true);
            self.release(now);
        }
    }

    fn pause(&mut self) {
        self.paused = true;
        self.epoch += 1;
        self.last_arrival = None;
    }

    /// Plays out to `now`; returns a finished starvation (start, quiet).
    fn step(&mut self, now: Duration) -> Option<(Duration, Duration)> {
        if !self.started {
            if self.queued < self.target() {
                return None;
            }
            self.started = true;
            self.next = now;
        }
        if now < self.next {
            return None;
        }
        if self.queued < PLAYOUT_CHUNK && self.decode_wait == DecodeWait::WhenDry {
            self.release(now);
        }
        let take = self.queued.min(PLAYOUT_CHUNK);
        self.queued -= take;
        if take < PLAYOUT_CHUNK && self.dry.is_none() && !self.paused {
            self.dry = Some((now + take, self.epoch));
            self.dry_count += 1;
        }
        if take.is_zero() {
            self.started = false;
            return None;
        }
        let mut finished = None;
        if take == PLAYOUT_CHUNK {
            if let Some((since, epoch)) = self.dry.take() {
                let quiet = now.saturating_sub(since);
                if !self.paused && self.epoch == epoch && !quiet.is_zero() {
                    finished = Some((since, quiet));
                }
            }
        }
        self.next += PLAYOUT_CHUNK;
        if self.next < now {
            self.next = now;
        }
        finished
    }
}

/// The publisher's sent meter (iroh-c-ffi video_rate.rs `SentMeter`).
#[derive(Default)]
struct SentMeter {
    rung: Option<usize>,
    samples: VecDeque<(Duration, u64)>,
}

impl SentMeter {
    fn sample(&mut self, now: Duration, encoders: &[Encoder]) -> Option<u64> {
        let encoding = encoders
            .iter()
            .filter_map(|encoder| Some((encoder.rung, encoder.bitrate(now)?)))
            .max_by_key(|(_, bps)| *bps);
        let Some((rung, bps)) = encoding else {
            self.rung = None;
            self.samples.clear();
            return None;
        };
        if self.rung != Some(rung) {
            self.rung = Some(rung);
            self.samples.clear();
        }
        self.samples.push_back((now, bps));
        if now.saturating_sub(self.samples.front()?.0) > SENT_SPAN {
            self.samples.pop_front();
        }
        if now.saturating_sub(self.samples.front()?.0) < SENT_SPAN - RATE_TICK {
            return None;
        }
        Some(self.samples.iter().map(|(_, bps)| bps).sum::<u64>() / self.samples.len() as u64)
    }
}

/// Runs `scenario` and reports what B heard and saw.
pub fn run(scenario: &Scenario) -> Report {
    Sim::new(scenario).run()
}

struct Sim<'a> {
    s: &'a Scenario,
    rng: Rng,
    epoch: Instant,
    now: Duration,
    link: Bottleneck,
    rtt: RttEstimate,
    audio_q: VecDeque<Packet>,
    video_q: VecDeque<Packet>,
    in_flight: u64,
    /// [`Cc::Pace`]'s bucket for video, in bytes.
    pace_tokens: f64,
    audio_seq: u64,
    /// Acknowledgements on their way back: when, the packet's send time, its size.
    acks: VecDeque<(Duration, Duration, u32)>,
    /// Lost packets, by when the loss is noticed.
    losses: Vec<(Duration, Packet)>,
    sent_log: VecDeque<(Duration, u32, bool)>,
    /// Packets A sent, and those noticed lost, running counts (what noq's
    /// path statistics give the rate control).
    sent_packets: u64,
    lost_packets: u64,
    controls: VecDeque<(Duration, Control)>,
    encoders: Vec<Encoder>,
    rate: Option<RateControl>,
    rate_target: Option<u64>,
    meter: SentMeter,
    sample: LinkSample,
    playout: Playout,
    dry_seen: u64,
    abr: Abr,
    /// The rung B's player is pinned to and the one it shows.
    target: usize,
    playing: Option<usize>,
    /// Packets still missing per frame, and how many each frame was split into.
    assembling: HashMap<(usize, u64), u32>,
    frame_sizes: HashMap<(usize, u64), u32>,
    report: Report,
    video_bits_received: u64,
    /// What arrived at B, by when, over the sampler's window.
    received_log: VecDeque<(Duration, u32)>,
    /// What A saw acknowledged, by when, over the last sample period.
    acked_log: VecDeque<(Duration, u32)>,
    /// When B last showed a frame.
    last_shown: Option<Duration>,
    trace_video_bits: u64,
    /// B's measure of A's video ([`Scenario::viewer_report`]), its reports on
    /// their way to A (when they land, the queue, whether it settles), and
    /// the last one A has.
    forward: ForwardDelay,
    forward_flying: VecDeque<(Duration, Duration, bool)>,
    forward_latest: Option<(Duration, Duration, bool)>,
}

impl<'a> Sim<'a> {
    fn new(s: &'a Scenario) -> Self {
        let epoch = Instant::now();
        let ladder: Vec<LadderRung> = s
            .rungs
            .iter()
            .map(|rung| LadderRung {
                name: rung.name.clone(),
                bitrate: Some(rung.bitrate),
            })
            .collect();
        let sample = LinkSample {
            rtt: Some(s.link.rtt),
            min_rtt: Some(s.link.rtt),
            loss: Some(0.0),
            delivery: Some(match s.delivery {
                Delivery::Fixed(bps) => bps,
                Delivery::LinkRate => s.link.rate_bps,
                Delivery::Scaled(times) => (s.link.rate_bps as f64 * times) as u64,
            }),
            relayed: s.link.relayed,
            ..LinkSample::default()
        };
        let hint = s.policy.start_hint.as_deref();
        let abr = match s.policy.rungs {
            RungPolicy::SlideUp => Abr::Up(SlideUp::new(ladder, epoch, Some(&sample), hint)),
            RungPolicy::SlideDown => Abr::Down(SlideDown::new(ladder, epoch)),
        };
        let mut rungs: Vec<&RungModel> = s.rungs.iter().collect();
        rungs.sort_by_key(|rung| rung.bitrate);
        let rate = s.policy.rate_control.then(|| {
            let ceiling = rungs.last().map_or(FLOOR_BPS, |rung| rung.bitrate);
            let start = rungs.get(1).or(rungs.first()).map_or(ceiling, |rung| rung.bitrate);
            RateControl::new(s.policy.rate_start.unwrap_or(start), FLOOR_BPS, ceiling).with_tuning(s.policy.rate_tuning)
        });
        let rate_target = rate.as_ref().map(RateControl::applied);
        let target = s
            .rungs
            .iter()
            .position(|rung| rung.name == abr.target_name())
            .unwrap_or(0);
        let mut sim = Self {
            s,
            rng: Rng::new(s.seed),
            epoch,
            now: Duration::ZERO,
            link: Bottleneck::new(s.link),
            rtt: RttEstimate::default(),
            audio_q: VecDeque::new(),
            video_q: VecDeque::new(),
            in_flight: 0,
            pace_tokens: 0.0,
            audio_seq: 0,
            acks: VecDeque::new(),
            losses: Vec::new(),
            sent_log: VecDeque::new(),
            sent_packets: 0,
            lost_packets: 0,
            controls: VecDeque::new(),
            encoders: Vec::new(),
            rate,
            rate_target,
            meter: SentMeter::default(),
            sample,
            playout: Playout::new(s.policy.decode_wait),
            dry_seen: 0,
            abr,
            target,
            playing: None,
            assembling: HashMap::new(),
            frame_sizes: HashMap::new(),
            report: Report {
                rung_time: vec![Duration::ZERO; s.rungs.len()],
                ..Report::default()
            },
            video_bits_received: 0,
            received_log: VecDeque::new(),
            acked_log: VecDeque::new(),
            last_shown: None,
            trace_video_bits: 0,
            forward: ForwardDelay::new(),
            forward_flying: VecDeque::new(),
            forward_latest: None,
        };
        sim.control(Control::Subscribe(target));
        sim
    }

    fn instant(&self) -> Instant {
        self.epoch + self.now
    }

    fn one_way(&self) -> Duration {
        self.s.link.rtt / 2
    }

    fn control(&mut self, control: Control) {
        let at = self.now + self.one_way();
        self.controls.push_back((at, control));
    }

    fn run(mut self) -> Report {
        let mut dry_noted = 0;
        let mut at_dry = (Duration::ZERO, Duration::ZERO);
        while self.now < self.s.duration {
            self.publish();
            self.transmit();
            self.link.step(self.now, &mut self.rng);
            self.receive();
            self.acknowledge();
            let finished = self.playout.step(self.now);
            if self.playout.dry_count != dry_noted {
                dry_noted = self.playout.dry_count;
                at_dry = (self.link.delay(), self.srtt_excess());
            }
            if let Some((at, quiet)) = finished {
                let (queue, srtt_excess) = at_dry;
                self.report.starvations.push(Starvation {
                    at,
                    quiet,
                    queue,
                    srtt_excess,
                });
            }
            self.tick();
            if let Some(playing) = self.playing {
                self.report.rung_time[playing] += MS;
                let lowest = self.s.rungs.iter().map(|rung| rung.bitrate).min();
                let configured = self.s.rungs[playing].bitrate;
                let target = self.rate_target.map_or(configured, |t| t.min(configured));
                if Some(configured) != lowest && target >= SHARP_BPS {
                    self.report.sharp += MS;
                }
            }
            self.now += MS;
        }
        self.report.concealed = self.playout.concealed;
        let seconds = self.s.duration.as_secs_f64();
        self.report.video_bps = (self.video_bits_received as f64 / seconds) as u64;
        self.report.rate_stats = self.rate.as_ref().map(RateControl::stats).unwrap_or_default();
        self.report
    }

    fn srtt_excess(&self) -> Duration {
        match (self.rtt.smoothed, self.rtt.min) {
            (Some(srtt), Some(min)) => srtt.saturating_sub(min),
            _ => Duration::ZERO,
        }
    }

    fn latest_excess(&self) -> Duration {
        match (self.rtt.latest, self.rtt.min) {
            (Some(latest), Some(min)) => latest.saturating_sub(min),
            _ => Duration::ZERO,
        }
    }

    /// A: control messages land, audio and video frames are produced.
    fn publish(&mut self) {
        while self.controls.front().is_some_and(|(at, _)| *at <= self.now) {
            let (_, control) = self.controls.pop_front().expect("front");
            match control {
                Control::Subscribe(rung) => {
                    if !self.encoders.iter().any(|e| e.rung == rung) {
                        self.encoders.push(Encoder {
                            rung,
                            configured: self.s.rungs[rung].bitrate,
                            first_frame: self.now + self.s.encoder.startup,
                            frames: 0,
                            produced: VecDeque::new(),
                        });
                    }
                }
                Control::Unsubscribe(rung) => self.encoders.retain(|e| e.rung != rung),
            }
        }
        // Audio: a frame every 20 ms in a talk spurt, a declared pause at its end.
        let period = self.s.audio.talk + self.s.audio.pause;
        let phase = Duration::from_nanos((self.now.as_nanos() % period.as_nanos()) as u64);
        if self.now.as_millis().is_multiple_of(AUDIO_FRAME.as_millis()) {
            if phase < self.s.audio.talk {
                self.audio_q.push_back(Packet {
                    bytes: self.s.audio.frame_bytes + self.s.link.overhead,
                    payload: Payload::Audio { seq: self.audio_seq },
                    sent_at: self.now,
                });
                self.audio_seq += 1;
            } else if phase < self.s.audio.talk + AUDIO_FRAME {
                self.audio_q.push_back(Packet {
                    bytes: self.s.link.overhead + 8,
                    payload: Payload::Pause { seq: self.audio_seq },
                    sent_at: self.now,
                });
                self.audio_seq += 1;
            }
        }
        // Video.
        let model = self.s.encoder;
        let frame_interval = Duration::from_secs(1) / model.fps;
        let per_gop = (model.gop.as_secs_f64() * f64::from(model.fps)).round().max(1.0) as u64;
        for index in 0..self.encoders.len() {
            let encoder = &self.encoders[index];
            let due = encoder.first_frame + frame_interval * encoder.frames as u32;
            if self.now < due {
                continue;
            }
            let target = self
                .rate_target
                .map_or(encoder.configured, |t| t.min(encoder.configured));
            let efficiency = if target < encoder.configured {
                model.retuned_efficiency
            } else {
                model.efficiency
            };
            let gop_bits = efficiency * target as f64 * model.gop.as_secs_f64();
            let scaled = gop_bits / (per_gop as f64 - 1.0 + model.keyframe_ratio);
            // A keyframe floor takes its excess out of the deltas, so the rung
            // still averages its target.
            let floor = f64::from(self.s.rungs[encoder.rung].keyframe_floor) * 8.0;
            let key_bits = (scaled * model.keyframe_ratio).max(floor);
            let delta = ((gop_bits - key_bits) / (per_gop as f64 - 1.0).max(1.0)).max(8.0);
            let key = encoder.frames.is_multiple_of(per_gop);
            let bits = if key {
                key_bits
            } else {
                delta * self.rng.lognormal(model.size_sigma)
            };
            let bits = match model.still {
                Some(still) if still.at(self.now) => bits * still.share,
                _ => bits,
            };
            let bytes = (bits / 8.0).max(1.0) as u32;
            let (rung, frame) = (encoder.rung, encoder.frames);
            let packets = bytes.div_ceil(MTU);
            self.frame_sizes.insert((rung, frame), packets);
            for n in 0..packets {
                let size = if n + 1 == packets {
                    bytes - MTU * (packets - 1)
                } else {
                    MTU
                };
                self.video_q.push_back(Packet {
                    bytes: size + self.s.link.overhead,
                    payload: Payload::Video { rung, frame, pts: due },
                    sent_at: self.now,
                });
            }
            let encoder = &mut self.encoders[index];
            encoder.frames += 1;
            encoder.produced.push_back((self.now, u64::from(bytes) * 8));
            while encoder
                .produced
                .front()
                .is_some_and(|(at, _)| self.now.saturating_sub(*at) > Duration::from_secs(2))
            {
                encoder.produced.pop_front();
            }
        }
    }

    /// A's transport: audio first, as much as the window lets in.
    fn transmit(&mut self) {
        let window = match self.s.cc {
            Cc::Unlimited | Cc::Pace(_) => u64::MAX,
            Cc::Window(rtts) => {
                let bdp = self.s.link.rate_bps as f64 / 8.0 * self.s.link.rtt.as_secs_f64() * rtts;
                (bdp as u64).max(4 * u64::from(MTU + self.s.link.overhead))
            }
        };
        let paced = if let Cc::Pace(multiple) = self.s.cc {
            let bps = self
                .encoders
                .iter()
                .map(|encoder| {
                    self.rate_target
                        .map_or(encoder.configured, |t| t.min(encoder.configured))
                })
                .sum::<u64>();
            let depth = 2.0 * f64::from(MTU + self.s.link.overhead);
            self.pace_tokens = (self.pace_tokens + multiple * bps as f64 / 8.0 * MS.as_secs_f64()).min(depth);
            true
        } else {
            false
        };
        loop {
            let audio = !self.audio_q.is_empty();
            let queue = if audio { &mut self.audio_q } else { &mut self.video_q };
            let Some(head) = queue.front() else { break };
            if self.in_flight + u64::from(head.bytes) > window {
                break;
            }
            if paced && !audio {
                if self.pace_tokens < f64::from(head.bytes) {
                    break;
                }
                self.pace_tokens -= f64::from(head.bytes);
            }
            let mut packet = queue.pop_front().expect("head");
            packet.sent_at = self.now;
            self.in_flight += u64::from(packet.bytes);
            let accepted = self.link.enqueue(packet);
            self.sent_log.push_back((self.now, packet.bytes, !accepted));
            self.sent_packets += 1;
            if matches!(packet.payload, Payload::Video { .. }) {
                self.trace_video_bits += u64::from(packet.bytes) * 8;
            }
            if !accepted {
                self.report.dropped_packets += 1;
                // Noticed when the next packets are acknowledged.
                let noticed = self.now + self.s.link.rtt + self.link.delay() + self.rtt_slack();
                self.losses.push((noticed, packet));
            }
        }
        while self
            .sent_log
            .front()
            .is_some_and(|(at, _, _)| self.now.saturating_sub(*at) > WINDOW)
        {
            self.sent_log.pop_front();
        }
    }

    fn rtt_slack(&self) -> Duration {
        self.rtt.smoothed.unwrap_or(self.s.link.rtt) / 8 + MS
    }

    /// B: packets land.
    fn receive(&mut self) {
        while self.link.flying.front().is_some_and(|(at, _, _)| *at <= self.now) {
            let (arrived, packet, lost) = self.link.flying.pop_front().expect("front");
            if !lost {
                self.received_log.push_back((arrived, packet.bytes));
            }
            if lost {
                let noticed = arrived + self.one_way() + self.rtt_slack();
                self.losses.push((noticed, packet));
                continue;
            }
            self.acks
                .push_back((arrived + self.one_way(), packet.sent_at, packet.bytes));
            match packet.payload {
                Payload::Audio { seq } => self.playout.frame(self.now, seq),
                Payload::Pause { seq } => self.playout.marker(self.now, seq),
                Payload::Video { rung, frame, pts } => self.video_packet(rung, frame, pts, packet),
            }
        }
    }

    fn video_packet(&mut self, rung: usize, frame: u64, pts: Duration, packet: Packet) {
        self.video_bits_received += u64::from(packet.bytes) * 8;
        // How many packets the frame has is known from the encoder's sizes;
        // the model counts down from the packets it queued.
        let key = (rung, frame);
        let remaining = match self.assembling.get(&key) {
            Some(remaining) => *remaining,
            None => {
                let total = self.frame_packets(rung, frame);
                self.assembling.insert(key, total);
                total
            }
        };
        let remaining = remaining.saturating_sub(1);
        if remaining > 0 {
            self.assembling.insert(key, remaining);
            return;
        }
        self.assembling.remove(&key);
        self.frame_sizes.remove(&key);
        // A whole frame.
        if rung == self.target && self.playing != Some(rung) {
            // The new rung's first frame: show it, let the old one go.
            if let Some(old) = self.playing {
                self.control(Control::Unsubscribe(old));
            }
            self.playing = Some(rung);
        }
        if self.playing != Some(rung) {
            return;
        }
        if let Some(last) = self.last_shown {
            self.report.frozen += self.now.saturating_sub(last).saturating_sub(FROZEN);
        } else {
            self.report.first_frame = Some(self.now);
        }
        self.last_shown = Some(self.now);
        let now = self.instant();
        if self.s.viewer_report {
            // One path for the whole run.
            self.forward.record(now, pts.as_micros() as u64, 0);
        }
        self.abr.set_playing(Some(&self.s.rungs[rung].name), now);
        if let Some(step) = self.abr.frame(now, pts.as_micros() as u64) {
            self.step(step.to, step.reason);
        }
    }

    /// How many packets frame `frame` of `rung` was split into.
    fn frame_packets(&mut self, rung: usize, frame: u64) -> u32 {
        *self.frame_sizes.get(&(rung, frame)).unwrap_or(&1)
    }

    /// A: acknowledgements and noticed losses.
    fn acknowledge(&mut self) {
        while self.acks.front().is_some_and(|(at, _, _)| *at <= self.now) {
            let (_, sent_at, bytes) = self.acks.pop_front().expect("front");
            self.in_flight = self.in_flight.saturating_sub(u64::from(bytes));
            self.rtt.sample(self.now.saturating_sub(sent_at));
            self.acked_log.push_back((self.now, bytes));
        }
        let now = self.now;
        let mut noticed = Vec::new();
        self.losses.retain(|(at, packet)| {
            if *at <= now {
                noticed.push(*packet);
                false
            } else {
                true
            }
        });
        for packet in noticed {
            self.lost_packets += 1;
            self.in_flight = self.in_flight.saturating_sub(u64::from(packet.bytes));
            match packet.payload {
                Payload::Audio { .. } | Payload::Pause { .. } => self.audio_q.push_back(packet),
                Payload::Video { .. } => self.video_q.push_back(packet),
            }
        }
    }

    /// The periodic work: the link sampler, A's rate control, B's rung policy,
    /// the trace.
    fn tick(&mut self) {
        let ms = self.now.as_millis();
        if self.s.viewer_report {
            if ms.is_multiple_of(FORWARD_PERIOD.as_millis()) {
                if let Some(report) = self.forward.report() {
                    let lands = self.now + self.one_way();
                    self.forward_flying.push_back((lands, report.queue, report.settling));
                }
            }
            while self
                .forward_flying
                .front()
                .is_some_and(|(lands, _, _)| *lands <= self.now)
            {
                let (_, queue, settling) = self.forward_flying.pop_front().expect("front");
                self.forward_latest = Some((self.now, queue, settling));
            }
        }
        if ms.is_multiple_of(SAMPLE_EVERY.as_millis()) {
            let (sent, lost) = self
                .sent_log
                .iter()
                .fold((0u64, 0u64), |(sent, lost), (_, _, dropped)| {
                    (sent + 1, lost + u64::from(*dropped))
                });
            let bits: u64 = self.sent_log.iter().map(|(_, bytes, _)| u64::from(*bytes) * 8).sum();
            while self
                .received_log
                .front()
                .is_some_and(|(at, _)| self.now.saturating_sub(*at) > WINDOW)
            {
                self.received_log.pop_front();
            }
            let received: u64 = self.received_log.iter().map(|(_, bytes)| u64::from(*bytes) * 8).sum();
            let throughput = (received as f64 / WINDOW.as_secs_f64()) as u64;
            while self
                .acked_log
                .front()
                .is_some_and(|(at, _)| self.now.saturating_sub(*at) > SAMPLE_EVERY)
            {
                self.acked_log.pop_front();
            }
            let acked_bits: u64 = self.acked_log.iter().map(|(_, bytes)| u64::from(*bytes) * 8).sum();
            let acked = (acked_bits as f64 / SAMPLE_EVERY.as_secs_f64()) as u64;
            self.sample = LinkSample {
                rtt: self.rtt.smoothed.or(Some(self.s.link.rtt)),
                latest_rtt: self.rtt.latest,
                recent_min_rtt: self.rtt.recent_min.take().or(self.rtt.latest),
                acked: Some(acked),
                rtt_var: self.rtt.var,
                min_rtt: self.rtt.min.or(Some(self.s.link.rtt)),
                loss: Some(if sent == 0 { 0.0 } else { lost as f64 / sent as f64 }),
                delivery: self.sample.delivery,
                path_generation: 0,
                relayed: self.s.link.relayed,
                send_rate: Some((bits as f64 / WINDOW.as_secs_f64()) as u64),
                throughput: Some(throughput),
            };
        }
        if ms.is_multiple_of(RATE_TICK.as_millis()) {
            if let Some(rate) = self.rate.as_mut() {
                let video = self.meter.sample(self.now, &self.encoders);
                let rung_bps = self.meter.rung.map(|rung| self.s.rungs[rung].bitrate);
                let now = self.now;
                let heard = self
                    .forward_latest
                    .filter(|(at, _, _)| now.saturating_sub(*at) <= FORWARD_FRESH);
                let settling = heard.is_some_and(|(_, _, settling)| settling);
                let forward = heard.filter(|_| !settling).map(|(_, queue, _)| queue);
                let link = Link {
                    video,
                    rung_bps,
                    forward,
                    settling,
                    sent_packets: self.sent_packets,
                    lost_packets: self.lost_packets,
                    ..Link::from(&self.sample)
                };
                if let Some(change) = rate.sample(self.epoch + self.now, link) {
                    self.rate_target = Some(change.bps);
                    self.report.rate_changes += 1;
                    if self.s.trace {
                        let var = self.sample.rtt_var.unwrap_or_default();
                        self.report
                            .rate_log
                            .push((self.now, change.bps, change.reason, change.queue, var));
                    }
                }
            }
        }
        if ms.is_multiple_of(RUNG_TICK.as_millis()) {
            let now = self.instant();
            let name = self.playing.map(|rung| self.s.rungs[rung].name.clone());
            self.abr.set_playing(name.as_deref(), now);
            if self.playout.dry_count != self.dry_seen {
                self.dry_seen = self.playout.dry_count;
                if let Some(step) = self.abr.audio_dry(now) {
                    self.step(step.to, step.reason);
                }
            }
            let sample = self.sample;
            if let Some(step) = self.abr.tick(now, Some(&sample), self.rate_target) {
                self.step(step.to, step.reason);
            }
        }
        if self.s.trace && ms.is_multiple_of(TRACE_EVERY.as_millis()) {
            let bits = std::mem::take(&mut self.trace_video_bits);
            self.report.trace.push(TraceRow {
                at: self.now,
                queue: self.link.delay(),
                srtt_excess: self.srtt_excess(),
                latest_excess: self.latest_excess(),
                playout: self.playout.queued,
                target_rung: self.target,
                playing_rung: self.playing,
                rate_target: self.rate_target,
                video_bps: (bits as f64 / TRACE_EVERY.as_secs_f64()) as u64,
            });
        }
    }

    /// B pins rung `to` (a rung index into the policy's ladder, which is
    /// sorted like `Scenario::rungs` is expected to be).
    fn step(&mut self, to: usize, reason: &'static str) {
        let to_name = self.abr.name(to).to_owned();
        let Some(to) = self.s.rungs.iter().position(|rung| rung.name == to_name) else {
            return;
        };
        if to == self.target {
            return;
        }
        self.report.switches.push(Switch {
            at: self.now,
            from: self.s.rungs[self.target].name.clone(),
            to: to_name,
            reason,
        });
        let down = self.s.rungs[to].bitrate < self.s.rungs[self.target].bitrate;
        self.target = to;
        if down && self.playing != Some(to) {
            // The player lets the rung on screen go at once.
            for rung in 0..self.s.rungs.len() {
                if rung != to && self.encoders.iter().any(|e| e.rung == rung) {
                    self.control(Control::Unsubscribe(rung));
                }
            }
            self.playing = None;
            self.control(Control::Subscribe(to));
        } else if self.playing == Some(to) {
            // Back to the rung it shows (a cancelled climb): drop the new one.
            for rung in 0..self.s.rungs.len() {
                if rung != to && self.encoders.iter().any(|e| e.rung == rung) {
                    self.control(Control::Unsubscribe(rung));
                }
            }
        } else {
            self.control(Control::Subscribe(to));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_loss_keeps_the_rate_in_runs_of_the_mean_length() {
        let model = LinkModel {
            loss: 0.05,
            loss_burst: 12.0,
            ..LinkModel::plain(1_500_000, Duration::from_millis(300), Duration::from_millis(300))
        };
        let mut link = Bottleneck::new(model);
        let mut rng = Rng::new(7);
        let (mut lost, mut runs, mut was) = (0u32, 0u32, false);
        let packets = 400_000;
        for _ in 0..packets {
            let now = link.lose(&mut rng);
            lost += u32::from(now);
            runs += u32::from(now && !was);
            was = now;
        }
        let rate = f64::from(lost) / f64::from(packets);
        let mean_run = f64::from(lost) / f64::from(runs);
        assert!((rate - 0.05).abs() < 0.005, "rate {rate}");
        assert!((mean_run - 12.0).abs() < 1.0, "mean run {mean_run}");
    }

    #[test]
    fn a_wide_link_never_starves_and_climbs_to_the_top() {
        let mut scenario = Scenario::harness(LinkModel::plain(
            50_000_000,
            Duration::from_millis(20),
            Duration::from_millis(200),
        ));
        scenario.duration = Duration::from_secs(30);
        let report = run(&scenario);
        assert!(report.starvations.is_empty(), "{:?}", report.starvations);
        assert_eq!(
            report.switches.last().map(|s| s.to.as_str()),
            Some("high"),
            "{:?}",
            report.switches
        );
    }

    /// Lost audio on a path whose round trip outlasts the prebuffer: the
    /// decoder's 250 ms wait runs playout dry; giving the frame up before
    /// playout runs out rebuilds it instead (docs/media-adaptation.md §C13).
    #[test]
    fn lost_audio_given_up_before_playout_runs_out_does_not_starve() {
        let lossy = LinkModel {
            loss: 0.01,
            jitter: Duration::from_millis(10),
            ..LinkModel::plain(5_000_000, Duration::from_millis(180), Duration::from_millis(400))
        };
        let starved = |wait: DecodeWait| -> (Duration, u64) {
            (1..=4)
                .map(|seed| {
                    let mut scenario = Scenario::harness(lossy);
                    scenario.delivery = Delivery::LinkRate;
                    scenario.seed = seed;
                    scenario.policy.decode_wait = wait;
                    let report = run(&scenario);
                    (report.starved(), report.concealed)
                })
                .fold((Duration::ZERO, 0), |(a, b), (c, d)| (a + c, b + d))
        };
        let (today, rebuilt_today) = starved(DecodeWait::Fixed(DECODE_MAX_DELAY));
        let (early, rebuilt_early) = starved(DecodeWait::Target {
            margin: Duration::from_millis(40),
        });
        assert_eq!(rebuilt_today, 0, "the retransmit beats a 250 ms wait");
        assert!(rebuilt_early > 0);
        assert!(today > Duration::from_millis(400), "today starves {today:?}");
        assert!(early * 5 < today, "early {early:?} vs today {today:?}");
    }

    #[test]
    fn the_same_seed_gives_the_same_call() {
        let scenario = Scenario::harness(LinkModel::harness_cap(62_500));
        assert_eq!(run(&scenario), run(&scenario));
    }
}
