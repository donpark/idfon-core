//! Connection health-check tracing (docs/media-adaptation.md §B2.2).
//!
//! The pure tracing feature: fold what each endpoint measured about its own
//! downlink over a check window into one report with a verdict and the
//! actions that would improve the call. Presentation is per app; this module
//! owns no UI. The report schema and [`Progress`] events are the contract
//! between this module and any shell, CLI, or agent that runs a check.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One network sample: the transport's view of its own downlink at an instant.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    /// Round-trip time in milliseconds.
    pub rtt_ms: u64,
    /// The path's idle round trip in milliseconds, for reading `rtt_ms` as queueing.
    pub min_rtt_ms: u64,
    /// Recent packet loss, percent.
    pub loss_pct: f64,
    /// Downlink goodput in kbps, or `None` while too little arrives to measure.
    pub goodput_kbps: Option<u64>,
    /// The publisher's current delivery-rate estimate in bits per second.
    pub delivery_bps: Option<u64>,
}

/// What one endpoint measured over the check window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Leg {
    /// Smallest round trip seen: the path's idle delay.
    pub rtt_ms_min: u64,
    /// Largest round trip seen: queueing shows here.
    pub rtt_ms_max: u64,
    /// Mean packet loss, percent.
    pub loss_pct_mean: f64,
    /// Mean downlink goodput in kbps, or `None` when never measurable.
    pub goodput_kbps_mean: Option<u64>,
    /// Mean publisher delivery-rate estimate in bits per second.
    pub delivery_bps_mean: Option<u64>,
    /// Mic-capture samples the send pump had to pad during the window, once
    /// the mic first delivered. Diagnosis: the verdict reads the gaps below.
    pub audio_underrun_samples: u64,
    /// Mic gaps during the window: runs of padded send frames that add up to
    /// a frame (20 ms) or more, each counted once. The far side heard each as
    /// a hole in this side's audio.
    pub audio_mic_gaps: u64,
    /// How long those gaps ran in all, in milliseconds.
    pub audio_mic_gap_ms: u64,
    /// Cuts in this side's audio during the window: mic audio the send queue
    /// dropped because its pump fell behind capture. Diagnosis only.
    pub audio_mic_trims: u64,
    /// How much those cuts dropped in all, in milliseconds.
    pub audio_mic_trim_ms: u64,
    /// Send-pump wake-ups more than 5 ms late during the window: how late
    /// this device ran the pump's thread. Diagnosis only.
    pub audio_pump_late_wakes: u64,
    /// How late those wake-ups were in all, in milliseconds.
    pub audio_pump_late_ms: u64,
    /// Decoded audio arrival gaps longer than 100 ms during the window.
    pub audio_stalls_over_100ms: u64,
    /// Audio frames inferred missing from PTS discontinuities in the window.
    pub audio_missing_frames: u64,
    /// Times playout ran dry outside a declared pause during the window: the
    /// dropouts the listener heard. The verdict reads these, not arrival gaps.
    pub audio_starvations: u64,
    /// Video frames actually presented during the window.
    pub video_frames_received: u64,
    /// Rendition currently presented, when the shell reports one.
    pub video_rendition: Option<String>,
    /// Milliseconds since the receiver last presented a video frame.
    pub video_frame_age_ms: Option<u64>,
    /// How long the window ran, in milliseconds: the verdict reads
    /// dropouts per minute of it. Zero (a peer that sends none) reads the
    /// count alone.
    pub window_ms: u64,
}

impl Leg {
    /// Fold network samples and local audio-health deltas for one window.
    pub fn fold(samples: &[Sample], audio_underrun_samples: u64) -> Self {
        Self::fold_with_audio(samples, audio_underrun_samples, 0, 0)
    }

    /// Fold the window's samples, including decoded audio gaps measured over
    /// the same interval.
    pub fn fold_with_audio(
        samples: &[Sample],
        audio_underrun_samples: u64,
        audio_stalls_over_100ms: u64,
        audio_missing_frames: u64,
    ) -> Self {
        Self::fold_with_media(
            samples,
            audio_underrun_samples,
            audio_stalls_over_100ms,
            audio_missing_frames,
            0,
        )
    }

    /// Fold network, audio, and presented-video measurements for one window.
    pub fn fold_with_media(
        samples: &[Sample],
        audio_underrun_samples: u64,
        audio_stalls_over_100ms: u64,
        audio_missing_frames: u64,
        video_frames_received: u64,
    ) -> Self {
        let mut leg = Self {
            audio_underrun_samples,
            audio_stalls_over_100ms,
            audio_missing_frames,
            video_frames_received,
            ..Self::default()
        };
        if samples.is_empty() {
            return leg;
        }
        leg.rtt_ms_min = samples.iter().map(|s| s.rtt_ms).min().unwrap_or(0);
        leg.rtt_ms_max = samples.iter().map(|s| s.rtt_ms).max().unwrap_or(0);
        leg.loss_pct_mean = samples.iter().map(|s| s.loss_pct).sum::<f64>() / samples.len() as f64;
        let goodputs: Vec<u64> = samples.iter().filter_map(|s| s.goodput_kbps).collect();
        if !goodputs.is_empty() {
            leg.goodput_kbps_mean = Some(goodputs.iter().sum::<u64>() / goodputs.len() as u64);
        }
        let deliveries: Vec<u64> = samples.iter().filter_map(|s| s.delivery_bps).collect();
        if !deliveries.is_empty() {
            leg.delivery_bps_mean = Some(deliveries.iter().sum::<u64>() / deliveries.len() as u64);
        }
        leg
    }
}

/// A call's media state, so a tip never suggests an action already taken.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Context {
    /// Whether the call carries video.
    pub video_on: bool,
    /// Whether the call is stereo.
    pub stereo: bool,
}

/// An action that improves the call on a weak link. The same actions the
/// automatic policy degrades along: a button and the policy call one seam.
///
/// No "relay only" (until 2026-12-19 a round trip that queued suggested
/// one): a leg's round trips cannot say where the queue sits, and it most
/// often sits at either end's own link (Wi-Fi, a cell's radio), which a
/// relayed path crosses too. On 2026-12-19 a phone on cellular in a parking
/// garage had round trips of 50-730 ms on one direct path; the relay would
/// have added its own distance to the same radio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Turn off this side's camera.
    TurnOffVideo,
    TurnOffStereo,
    /// Lower this side's video quality.
    LowerVideo,
}

/// One suggestion, with the measurement that motivates it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tip {
    pub action: Action,
    /// Human-readable motive. A shell renders it; an agent narrates it.
    pub reason: String,
}

/// How the link fared over the check window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Good,
    Fair,
    Poor,
}

/// The check result: what was measured and what would improve it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub local: Leg,
    /// The far leg once the two-end exchange lands; `None` is a one-sided check.
    pub remote: Option<Leg>,
    pub verdict: Verdict,
    pub tips: Vec<Tip>,
}

/// Progress a runner emits while a check runs. Shells get it as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Progress {
    /// Sampling is running: `elapsed_ms` of `total_ms` done.
    Sampling { elapsed_ms: u64, total_ms: u64 },
    /// The check is over.
    Done { report: Box<Report> },
}

// --- Per-call quality record (docs/media-adaptation.md §C1) --------------

/// One timeline point: the transport's own numbers at an instant.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NetPoint {
    /// Milliseconds since sampling started.
    pub t_ms: u64,
    /// Round-trip time in milliseconds.
    pub rtt_ms: u64,
    /// The path's idle round trip in milliseconds.
    pub min_rtt_ms: u64,
    /// Recent packet loss, percent.
    pub loss_pct: f64,
    /// Downlink goodput in kbps, or `None` while too little arrives to measure.
    pub goodput_kbps: Option<u64>,
    /// The publisher's current delivery-rate estimate in bits per second.
    pub delivery_bps: Option<u64>,
    /// Whether the selected path is a relay path (false = direct).
    pub relay: bool,
}

/// A selected-path change during the call; the first entry is the path
/// sampling started on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PathSwitch {
    /// Milliseconds since sampling started.
    pub t_ms: u64,
    /// The newly selected path's id (debug form).
    pub path: String,
    /// Whether the new path is a relay path.
    pub relay: bool,
    /// The selected path's local address (debug form). This is what tells a
    /// Wi-Fi switch from a cellular one after the fact: `PathId(n)` alone
    /// cannot (2026-11-04: a Wi-Fi return moved the path silently and the
    /// record could not prove it).
    pub local_addr: String,
    /// The selected path's remote address (debug form).
    pub remote_addr: String,
}

/// ListenStats-style measurements of the call's downlink decode path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct AudioStats {
    /// Decoded frames.
    pub frames: u64,
    /// Decoded audio duration in milliseconds.
    pub duration_ms: u64,
    /// Subscribe start to the first decoded frame (ms).
    pub startup_ms: u64,
    /// Standard deviation of frame-arrival intervals (ms), declared pauses
    /// left out.
    pub arrival_jitter_ms: f64,
    /// Largest interval between consecutive frames (ms), declared pauses left
    /// out.
    pub max_gap_ms: u64,
    /// Arrival gaps longer than 100 ms (would drain any small play buffer),
    /// declared pauses left out.
    pub stalls_over_100ms: u64,
    /// Frames missing from pts discontinuities, declared pauses left out.
    pub missing_frames: u64,
    /// The media those frames held (ms), whatever the codec's frame length:
    /// a shell reads this, not `missing_frames` times a guessed frame.
    #[serde(default)]
    pub missing_ms: u64,
    /// Pauses the sender declared: a voice encode withholds silence, so a
    /// silent talker sends nothing. The quiet each leaves is not a stall.
    #[serde(default)]
    pub pauses: u64,
    /// Capture-side starvation samples: mic samples the encoder had to pad.
    pub underrun_samples: u64,
    /// Lost packets the decoder rebuilt from redundancy a later packet carried
    /// (Opus in-band FEC or DRED, LiquidCodec's previous-frame copy).
    #[serde(default)]
    pub recovered_packets: u64,
    /// Lost packets the decoder concealed: nothing later carried them.
    #[serde(default)]
    pub concealed_packets: u64,
    /// Holes in the stream too long for the decoder to bridge.
    #[serde(default)]
    pub unbridged_gaps: u64,
    /// Times playout ran dry outside a declared pause: each one a dropout the
    /// listener heard, whatever the arrival counters say.
    #[serde(default)]
    pub starvations: u64,
    /// Total and longest silence those dropouts caused (ms).
    #[serde(default)]
    pub starved_ms: u64,
    #[serde(default)]
    pub longest_starved_ms: u64,
    /// Chunks the pacing thread handed the sink more than a chunk late (it woke
    /// late); a sink holding one chunk ahead ran dry for each.
    #[serde(default)]
    pub late_emits: u64,
    /// Quiet audio playout skipped to bring a queue that stood over its
    /// target back down (ms): the delay a stall's burst left, taken back.
    #[serde(default)]
    pub caught_up_ms: u64,
    /// Playout depth: audio buffered ahead of the speaker right after each
    /// write, so how long a frame that just arrived waits before it plays
    /// (the device's own output latency comes on top). Median, 90th
    /// percentile and largest, in 10 ms steps; `None` when nothing played.
    #[serde(default)]
    pub playout_p50_ms: Option<u64>,
    #[serde(default)]
    pub playout_p90_ms: Option<u64>,
    #[serde(default)]
    pub playout_max_ms: Option<u64>,
}

/// Playout depths fold into 10 ms buckets up to this many; deeper ones share
/// the last bucket (the sink trims above 400 ms).
const PLAYOUT_BUCKETS: usize = 60;
const PLAYOUT_BUCKET_US: u64 = 10_000;

/// Running fold of the decode path's frame arrivals. Fed per decoded frame
/// (across re-subscribes too), folded at hangup into [`AudioStats`]. Gaps and
/// pts discontinuities are computed here from consecutive frames, so a
/// re-subscribe attempt boundary shows up as the stall it was.
#[derive(Debug, Clone, Copy)]
pub struct AudioArrival {
    frames: u64,
    startup_us: u64,
    media_us: u64,
    gap_sum_us: u128,
    gap_sq_sum: f64,
    max_gap_us: u64,
    stalls_over_100ms: u64,
    missing_frames: u64,
    missing_us: u64,
    /// Arrival gaps folded into the jitter (declared pauses are not).
    gaps: u64,
    /// A declared pause is on: the next frame's arrival gap is its quiet.
    paused: bool,
    /// Frames after a declared pause whose pts jump may still be its quiet.
    /// The decode path can hand over a short tail on the old timeline first
    /// (2.75 ms in the harness), and the frame after it carries the jump:
    /// on 2026-12-06 that counted every pause as 10-19 missing frames.
    pause_frames_left: u8,
    pauses: u64,
    last_arrival_us: u64,
    last_pts_us: u64,
    last_pts_gap_us: u64,
    recovered_packets: u64,
    concealed_packets: u64,
    unbridged_gaps: u64,
    starvations: u64,
    starved_us: u64,
    longest_starved_us: u64,
    late_emits: u64,
    caught_up_us: u64,
    playout: [u32; PLAYOUT_BUCKETS],
    playout_max_us: u64,
}

impl AudioArrival {
    /// Starts an empty fold.
    pub const fn new() -> Self {
        Self {
            frames: 0,
            startup_us: 0,
            media_us: 0,
            gap_sum_us: 0,
            gap_sq_sum: 0.0,
            max_gap_us: 0,
            stalls_over_100ms: 0,
            missing_frames: 0,
            missing_us: 0,
            gaps: 0,
            paused: false,
            pause_frames_left: 0,
            pauses: 0,
            last_arrival_us: 0,
            last_pts_us: 0,
            last_pts_gap_us: 0,
            recovered_packets: 0,
            concealed_packets: 0,
            unbridged_gaps: 0,
            starvations: 0,
            starved_us: 0,
            longest_starved_us: 0,
            late_emits: 0,
            caught_up_us: 0,
            playout: [0; PLAYOUT_BUCKETS],
            playout_max_us: 0,
        }
    }

    /// One playback write left `depth_us` of audio buffered ahead of the
    /// speaker.
    pub fn record_playout(&mut self, depth_us: u64) {
        let bucket = ((depth_us / PLAYOUT_BUCKET_US) as usize).min(PLAYOUT_BUCKETS - 1);
        self.playout[bucket] = self.playout[bucket].saturating_add(1);
        self.playout_max_us = self.playout_max_us.max(depth_us);
    }

    /// The depth `fraction` of writes stayed within: its bucket's upper edge,
    /// never above the largest depth seen. `None` before any write.
    fn playout_ms(&self, fraction: f64) -> Option<u64> {
        let total: u64 = self.playout.iter().map(|&n| n as u64).sum();
        let want = ((total as f64 * fraction).ceil() as u64).max(1);
        let mut seen = 0;
        self.playout.iter().enumerate().find_map(|(i, &n)| {
            seen += n as u64;
            let edge_us = if i == PLAYOUT_BUCKETS - 1 {
                u64::MAX
            } else {
                (i as u64 + 1) * PLAYOUT_BUCKET_US
            };
            (seen >= want).then_some(edge_us.min(self.playout_max_us) / 1_000)
        })
    }

    /// Adds lost packets the decoder rebuilt (`recovered`) or concealed, and
    /// holes too long to bridge (`unbridged`).
    pub fn record_losses(&mut self, recovered: u64, concealed: u64, unbridged: u64) {
        self.recovered_packets += recovered;
        self.concealed_packets += concealed;
        self.unbridged_gaps += unbridged;
    }

    /// The sender declared a pause: the gap before the next frame, and its pts
    /// jump, are the silence it withheld.
    pub fn record_pause(&mut self) {
        if !self.paused && self.frames > 0 {
            self.paused = true;
            self.pause_frames_left = PAUSE_TAIL_FRAMES;
            self.pauses += 1;
        }
    }

    /// Playout ran dry outside a declared pause for `quiet_us`.
    pub fn record_starvation(&mut self, quiet_us: u64) {
        self.starvations += 1;
        self.starved_us += quiet_us;
        self.longest_starved_us = self.longest_starved_us.max(quiet_us);
    }

    /// The pacing thread handed the sink `count` more chunks late.
    pub fn record_late_emits(&mut self, count: u64) {
        self.late_emits += count;
    }

    /// Playout skipped `us` of quiet audio to catch up.
    pub fn record_caught_up(&mut self, us: u64) {
        self.caught_up_us += us;
    }

    /// Counts accrued since a prior snapshot, for a bounded health-check
    /// window: arrival stalls, missing frames, and starvations.
    pub fn window_counts_since(&self, prior: &Self) -> (u64, u64, u64) {
        (
            self.stalls_over_100ms.saturating_sub(prior.stalls_over_100ms),
            self.missing_frames.saturating_sub(prior.missing_frames),
            self.starvations.saturating_sub(prior.starvations),
        )
    }

    /// One decoded frame: `arrival_us` since subscribe start, `pts_us` on the
    /// media clock, `pts_gap_us` of media the frame carries.
    pub fn record(&mut self, arrival_us: u64, pts_us: u64, pts_gap_us: u64) {
        if self.frames == 0 {
            self.startup_us = arrival_us;
        } else {
            if self.paused {
                // The quiet of a declared pause is not a stall.
                self.paused = false;
            } else {
                let gap = arrival_us.saturating_sub(self.last_arrival_us);
                self.gaps += 1;
                self.gap_sum_us += gap as u128;
                self.gap_sq_sum += (gap as f64) * (gap as f64);
                self.max_gap_us = self.max_gap_us.max(gap);
                if gap > 100_000 {
                    self.stalls_over_100ms += 1;
                }
            }
            // A pts jump beyond the frame's own duration is lost media,
            // counted in whole frames, unless it is a pause's withheld quiet.
            // The longer of the two frames divides: the first frame after a
            // pause is short (~13.5 ms), and dividing by it counted ~1.5
            // frames for every one missing.
            // The timestamps are the sender's: they may jump by any amount.
            let expected = self.last_pts_us.saturating_add(self.last_pts_gap_us);
            let jump_us = pts_us.saturating_sub(expected);
            if self.pause_frames_left > 0 {
                self.pause_frames_left = if jump_us > 0 { 0 } else { self.pause_frames_left - 1 };
            } else {
                let frame_us = self.last_pts_gap_us.max(pts_gap_us).max(1);
                let frames = jump_us / frame_us;
                self.missing_frames = self.missing_frames.saturating_add(frames);
                if frames > 0 {
                    self.missing_us = self.missing_us.saturating_add(jump_us);
                }
            }
        }
        self.frames += 1;
        self.media_us += pts_gap_us;
        self.last_arrival_us = arrival_us;
        self.last_pts_us = pts_us;
        self.last_pts_gap_us = pts_gap_us;
    }

    /// The fold, with `underrun_samples` (the capture-side counter) attached.
    pub fn stats(&self, underrun_samples: u64) -> AudioStats {
        let n = self.gaps as f64;
        let mean = if n > 0.0 { self.gap_sum_us as f64 / n } else { 0.0 };
        let var = if n > 0.0 {
            self.gap_sq_sum / n - mean * mean
        } else {
            0.0
        };
        AudioStats {
            frames: self.frames,
            duration_ms: self.media_us / 1_000,
            startup_ms: self.startup_us / 1_000,
            arrival_jitter_ms: var.max(0.0).sqrt() / 1_000.0,
            max_gap_ms: self.max_gap_us / 1_000,
            stalls_over_100ms: self.stalls_over_100ms,
            missing_frames: self.missing_frames,
            missing_ms: self.missing_us / 1_000,
            pauses: self.pauses,
            underrun_samples,
            recovered_packets: self.recovered_packets,
            concealed_packets: self.concealed_packets,
            unbridged_gaps: self.unbridged_gaps,
            starvations: self.starvations,
            starved_ms: self.starved_us / 1_000,
            longest_starved_ms: self.longest_starved_us / 1_000,
            late_emits: self.late_emits,
            caught_up_ms: self.caught_up_us / 1_000,
            playout_p50_ms: self.playout_ms(0.5),
            playout_p90_ms: self.playout_ms(0.9),
            playout_max_ms: self
                .playout
                .iter()
                .any(|&n| n > 0)
                .then_some(self.playout_max_us / 1_000),
        }
    }
}

impl Default for AudioArrival {
    fn default() -> Self {
        Self::new()
    }
}

/// How long Liquid took per 80 ms frame on this phone, one direction (encode:
/// the microphone's frames; decode: the peer's, lost-frame recovery included).
/// Liquid runs a model through the shell's callbacks, so a busy or hot phone
/// can slow it; a frame over 80 ms means the codec fell behind real time. A
/// 2026-12-10 call starved both ways on a clean 9 ms LAN, and the record
/// couldn't tell slow decoding from bursty delivery: arrival is timed after
/// decode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CodecTiming {
    pub frames: u64,
    pub mean_ms: f64,
    pub max_ms: f64,
    /// Frames that took over a quarter of their 80 ms.
    pub over_20ms: u64,
    /// Frames that took longer than the 80 ms they hold.
    pub over_80ms: u64,
}

/// Liquid's timing over a call (absent when neither direction ran Liquid).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LiquidTiming {
    pub encode: CodecTiming,
    pub decode: CodecTiming,
}

/// Running fold behind [`CodecTiming`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CodecClock {
    frames: u64,
    total_us: u64,
    max_us: u64,
    over_20ms: u64,
    over_80ms: u64,
}

impl CodecClock {
    /// Starts an empty fold.
    pub const fn new() -> Self {
        Self {
            frames: 0,
            total_us: 0,
            max_us: 0,
            over_20ms: 0,
            over_80ms: 0,
        }
    }

    /// One frame took `us`.
    pub fn record(&mut self, us: u64) {
        self.frames += 1;
        self.total_us = self.total_us.saturating_add(us);
        self.max_us = self.max_us.max(us);
        if us > 20_000 {
            self.over_20ms += 1;
        }
        if us > 80_000 {
            self.over_80ms += 1;
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn timing(&self) -> CodecTiming {
        let ms = |us: u64| (us as f64 / 1_000.0 * 10.0).round() / 10.0;
        CodecTiming {
            frames: self.frames,
            mean_ms: self.total_us.checked_div(self.frames).map_or(0.0, ms),
            max_ms: ms(self.max_us),
            over_20ms: self.over_20ms,
            over_80ms: self.over_80ms,
        }
    }
}

/// The per-call quality record (media-adaptation §C1): what the call measured
/// about itself, folded at hangup and shipped to telemetry and `Diag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRecord {
    /// Wall-clock (ms since epoch) when sampling started.
    pub started_ms: u64,
    /// Sampling span in milliseconds.
    pub duration_ms: u64,
    /// The call's media form (video, stereo).
    pub context: Context,
    /// Downlink decode-path audio stats.
    pub audio: AudioStats,
    /// The health fold: verdict and the actions that would improve the call.
    pub report: Report,
    /// Network signals over the call, decimated to [`TIMELINE_CAP`] points.
    pub timeline: Vec<NetPoint>,
    /// Selected-path changes, the first entry being the path at sampling start.
    pub path_switches: Vec<PathSwitch>,
    /// What this side sent and lost on the call's connection, at hangup.
    #[serde(default)]
    pub packets: Option<PacketCounts>,
    /// Short labels for how the call ran, for a shell to show as badges:
    /// `PQC` (post-quantum key exchange), the received video codec (`HEVC`,
    /// `H.264`), the received audio codec (`Liquid`, `Opus`), `Stereo`.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Liquid's per-frame timing on this phone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquid: Option<LiquidTiming>,
    /// What this side's outgoing video rate did, tick by tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_rate: Option<VideoRateRecord>,
    /// How late each video frame from the peers arrived beyond the fastest
    /// recent one (`idfon_adapt::forward_delay::FrameWaits`): per sender
    /// rate band (`<150k`, `150-250k`, `250-400k`, `400-700k`, `>=700k`,
    /// `unknown`), the frame count in each wait bin: 2 ms wide up to 40 ms,
    /// then 40-60, 60-100 and 100 ms or more (23 bins). Bands with no frame
    /// are left out. It shows whether a sender's standing queue moves with
    /// its rate (a queue it builds) or stands whatever it sends (a cellular
    /// uplink's grant wait, 2026-12-13).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub frame_waits: BTreeMap<String, Vec<u32>>,
    /// A group call's tile budget over the call (idfon-home
    /// `docs/group-video-tiles.md` §5.7): each change, when and why, and how
    /// many tiles were up then. Empty for a 1:1 call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiles: Vec<TileStep>,
}

/// One change of a group call's tile budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileStep {
    /// Since sampling started.
    pub at_ms: u64,
    pub from: u8,
    pub to: u8,
    /// `audio dry`, `video late`, `estimate` or `clean`.
    pub reason: String,
    /// Tile watches running when it changed.
    pub showing: u8,
}

/// What this side's outgoing video rate did over a call, tick by tick
/// (`idfon_adapt::video_rate::RateStats`): why it climbed or held, and what
/// the queue read. Absent when no rate followed one viewer (no publication,
/// or several viewers); a camera off while one is followed counts its ticks
/// in `no_video`. On 2026-12-12 a phone's video stayed under 400 kbps on
/// cellular, and with only the rate's changes in the log the hold had to be
/// found by ruling the other rules out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoRateRecord {
    /// Every sample; the counts below add up to it.
    pub ticks: u32,
    pub climbed: u32,
    /// Climbs only the queue's floor allowed (the queue at 10 ms or more).
    /// Zero while calls run without the floor (the simulator's option).
    pub climbed_over_floor: u32,
    /// Climbs cut short by the cap at twice what the rung sent (never under
    /// the 450 kbps a call starts at). Many, on a phone, means the encoder
    /// sent about half its target and the cap, not the link, held the rate.
    #[serde(default)]
    pub climb_capped: u32,
    /// Climbs past the 8%-a-second step, back to the highest rate the rung
    /// sent enough for within 30 s (a still picture or a camera flip had
    /// pulled the cap down).
    #[serde(default)]
    pub returned: u32,
    /// Held by a queue between the climb threshold and the drop's.
    pub held_queue: u32,
    /// Held after a drop, or a drop held back within its gap.
    pub held_drop: u32,
    /// Held while the viewer's path settled: it changed lately, and its
    /// forward delay's new baseline was no queue signal yet. Many means the
    /// path to the viewer flapped.
    #[serde(default)]
    pub held_settling: u32,
    /// Held: no video going out, or no rung's rate yet.
    pub no_video: u32,
    /// Pulled down to twice what the rung sent (never under 450 kbps).
    pub capped: u32,
    pub dropped_queue: u32,
    pub dropped_loss: u32,
    /// The queue readings by band: under 10, 10-20, 20-30, 30-100 and
    /// 100 ms or more.
    pub queue_bands: [u32; 5],
    /// The highest floor under the climb threshold, in milliseconds; zero
    /// without the floor.
    pub floor_max_ms: u32,
    /// Readings from the viewer's report; the rest came from the round trip.
    /// Few means the report did not arrive (an old peer, or a stalled path).
    #[serde(default)]
    pub viewer_readings: u32,
}

/// What one side sent and lost on a call's connection, read at hangup: over
/// every path the connection had, and on the path selected at the end. A
/// real call (2026-12-04) showed loss bursts of 16-21% on a clean 9 ms LAN
/// path, and its record could not tell loss on the media's path from loss on
/// paths that opened and closed, or real loss from reordering.
///
/// `sent - path_sent` is mostly not media. Every path the connection ever had
/// counts, including the dialer's hole-punch paths to the peer's addresses
/// that never answer (a phone offers its cellular IPv6 addresses and
/// 192.0.0.2 while on Wi-Fi); a path dropped with packets in flight declares
/// them lost. Only the dialing side punches, again at most every 5 s while
/// candidates stay unanswered. A 2026-12-06 group call: 348 of 411 such
/// packets lost on the side that dialed, 4 lost on the media's path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PacketCounts {
    /// Packets sent over every path, MTU probes included.
    pub sent: u64,
    /// Packets lost over every path, MTU probes included.
    pub lost: u64,
    /// Packets sent on the selected path.
    pub path_sent: u64,
    /// Packets lost on the selected path, its MTU probes included.
    pub path_lost: u64,
    /// Of those, the ones acknowledged after all: late or out of order.
    pub path_spurious: u64,
    /// Of those, the path's MTU probes.
    pub path_mtu_probes: u64,
    /// The paths open at hangup.
    pub open_paths: u32,
}

/// Cap for [`CallRecord::timeline`]: on overflow the fold keeps every
/// `stride`-th point (and the last), so the whole call stays covered.
/// shortcut: full resolution only covers ~5 min at the 500 ms sample step; a
/// short transition can fall between points on longer calls — windowed
/// min/max buckets if that bites (media-adaptation C2).
pub const TIMELINE_CAP: usize = 600;

/// Uniformly decimate `points` to at most `cap`, keeping the last point.
pub fn decimate(points: &[NetPoint], cap: usize) -> Vec<NetPoint> {
    if points.len() <= cap || cap == 0 {
        return points.to_vec();
    }
    let stride = points.len().div_ceil(cap);
    let mut out: Vec<NetPoint> = points.iter().step_by(stride).copied().collect();
    if out.last() != points.last() {
        out.push(points[points.len() - 1]);
    }
    out
}

// Rule thresholds. Percent loss and kbps are the knobs a future calibration
// pass (C1 records) may move; keep them together and named.
const LOSS_FAIR_PCT: f64 = 1.0;
const LOSS_POOR_PCT: f64 = 5.0;
const LOSS_VIDEO_OFF_PCT: f64 = 3.0;
const GOODPUT_LOW_KBPS: u64 = 600;
const GOODPUT_CRITICAL_KBPS: u64 = 300;
const QUEUE_RATIO: u64 = 3;
const QUEUE_MIN_MS: u64 = 150;
/// Dropouts in one leg that make it poor, at [`DROPOUTS_POOR_PER_MIN`] or
/// more; fewer make it fair. Playout dropouts (what this side heard) and mic
/// gaps (what the far side heard of this side) each count on their own.
/// Arrival gaps over 100 ms no longer count (2026-12-06): LiquidCodec frames
/// arrive every 80 ms, so ordinary Wi-Fi jitter made 17-27 of them in a 30 s
/// call that played out with one 163 ms dropout, and every call read poor.
const DROPOUTS_POOR: u64 = 3;
/// Dropouts a minute that make a leg poor, once there are
/// [`DROPOUTS_POOR`]: a 30 s check with three is poor, a 4.5 min call with
/// five is fair. Until 2026-12-13 the count alone set it, and a call record
/// covers the whole call: that call, five dropouts of 130 ms on average (0.24%
/// of it silent), read poor and told its user to turn the video off.
const DROPOUTS_POOR_PER_MIN: f64 = 2.0;
/// Mic gaps this long in all make a leg poor, when they are also
/// [`MIC_GAP_POOR_PCT`] of its window: a mic that went quiet for a stretch.
/// Until 2026-12-14 any 4,800 padded samples made a leg poor (meant as 100 ms
/// at 48 kHz; calls send 24 kHz, so 200 ms), and told its user to turn the
/// video off. The answering phone's audio engine restarts as its mic starts
/// sending (iOS reconfigures it), and that one 0.5 s gap at the start of a
/// 75 s call read poor.
const MIC_GAP_POOR_MS: u64 = 1_000;
const MIC_GAP_POOR_PCT: u64 = 5;
/// Frames after a declared pause that may carry its pts jump
/// ([`AudioArrival::record`]).
const PAUSE_TAIL_FRAMES: u8 = 2;

impl Report {
    /// A one-sided check: local measurements only.
    pub fn one_sided(local: Leg, context: Context) -> Self {
        Self::build(local, None, context)
    }

    /// A merged check: both legs measured. The verdict takes the worse leg,
    /// and either leg may motivate a tip.
    pub fn merged(local: Leg, remote: Leg, context: Context) -> Self {
        Self::build(local, Some(remote), context)
    }

    fn build(local: Leg, remote: Option<Leg>, context: Context) -> Self {
        let mut verdict = Verdict::Good;
        let mut tips = Vec::new();
        let mut legs = vec![("local", &local)];
        if let Some(remote) = &remote {
            legs.push(("remote", remote));
        }
        for (who, leg) in legs {
            let worse = leg_verdict(leg);
            if rank(worse) > rank(verdict) {
                verdict = worse;
            }

            // Video tips come from the far leg alone, and only while it gets
            // this side's video. A leg measures its own downlink: its audio
            // shares the way only with the video going the same way, and the
            // video actions turn off or lower this side's camera, which only
            // the far leg receives. Until 2026-12-19 any weak leg on a call
            // with video asked for it: on a call to a phone on cellular whose
            // camera was off, the local leg got about 1 kbps (audio alone),
            // starved on that phone's uplink, and told its user to turn off
            // his own video, which went the other way. They did, and the
            // audio kept breaking up. The local leg's incoming video is the
            // far side's to lower, and its rung already drops on dry audio.
            // Not for mic gaps: the mic's audio engine, not the network,
            // makes them, and less video would not fill them.
            let gets_our_video = who == "remote" && context.video_on && leg.video_frames_received > 0;
            if gets_our_video
                && (leg.loss_pct_mean >= LOSS_VIDEO_OFF_PCT
                    || starving(leg)
                    || leg.goodput_kbps_mean.is_some_and(|k| k < GOODPUT_CRITICAL_KBPS))
            {
                tips.push(Tip {
                    action: Action::TurnOffVideo,
                    reason: format!(
                        "{who} leg: your video carries the most bytes there; their audio would stop breaking up"
                    ),
                });
            } else if gets_our_video && leg.goodput_kbps_mean.is_some_and(|k| k < GOODPUT_LOW_KBPS) {
                tips.push(Tip {
                    action: Action::LowerVideo,
                    reason: format!(
                        "{who} leg: goodput is under {GOODPUT_LOW_KBPS} kbps; a lower video quality would hold"
                    ),
                });
            }
            if context.stereo && leg.loss_pct_mean >= LOSS_FAIR_PCT {
                tips.push(Tip {
                    action: Action::TurnOffStereo,
                    reason: format!(
                        "{who} leg: mono halves the audio bitrate and turns on loss recovery (FEC); loss is {:.1}%",
                        leg.loss_pct_mean
                    ),
                });
            }
        }
        Self {
            local,
            remote,
            verdict,
            tips,
        }
    }
}

fn leg_verdict(leg: &Leg) -> Verdict {
    if leg.loss_pct_mean >= LOSS_POOR_PCT || starving(leg) || mic_failing(leg) {
        Verdict::Poor
    } else if leg.loss_pct_mean >= LOSS_FAIR_PCT || leg.audio_mic_gaps > 0 || leg.audio_starvations > 0 || queues(leg) {
        Verdict::Fair
    } else {
        Verdict::Good
    }
}

/// The listener heard dropouts often enough to make the leg poor.
fn starving(leg: &Leg) -> bool {
    often(leg.audio_starvations, leg.window_ms)
}

/// The far side heard this side's mic drop out often enough, or for long
/// enough, to make the leg poor. One gap, or a few in a long call, is fair.
fn mic_failing(leg: &Leg) -> bool {
    // A leg without a window (an older peer's) reads the length alone. The
    // far side's leg may hold any number.
    let long = leg.audio_mic_gap_ms >= MIC_GAP_POOR_MS
        && leg.audio_mic_gap_ms.saturating_mul(100) >= leg.window_ms.saturating_mul(MIC_GAP_POOR_PCT);
    often(leg.audio_mic_gaps, leg.window_ms) || long
}

/// `count` dropouts make a leg poor: at least [`DROPOUTS_POOR`], and
/// [`DROPOUTS_POOR_PER_MIN`] a minute of the window when it says how long it
/// ran.
fn often(count: u64, window_ms: u64) -> bool {
    let per_min = match window_ms {
        0 => f64::INFINITY,
        ms => count as f64 * 60_000.0 / ms as f64,
    };
    count >= DROPOUTS_POOR && per_min >= DROPOUTS_POOR_PER_MIN
}

/// The round trip queued: fair at worst. No tip: the round trips cannot say
/// where the queue sits ([`Action`]).
fn queues(leg: &Leg) -> bool {
    leg.rtt_ms_max >= QUEUE_MIN_MS && leg.rtt_ms_max >= leg.rtt_ms_min.max(1).saturating_mul(QUEUE_RATIO)
}

fn rank(verdict: Verdict) -> u8 {
    match verdict {
        Verdict::Good => 0,
        Verdict::Fair => 1,
        Verdict::Poor => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(rtt_ms: u64, loss_pct: f64) -> Sample {
        Sample {
            rtt_ms,
            min_rtt_ms: 20,
            loss_pct,
            goodput_kbps: Some(2_000),
            delivery_bps: Some(3_000_000),
        }
    }

    #[test]
    fn a_healthy_link_verdicts_good_with_no_tips() {
        let leg = Leg::fold(&[sample(25, 0.0), sample(30, 0.1)], 0);
        let report = Report::one_sided(
            leg,
            Context {
                video_on: true,
                stereo: true,
            },
        );
        assert_eq!(report.verdict, Verdict::Good);
        assert!(report.tips.is_empty());
    }

    const VIDEO: Context = Context {
        video_on: true,
        stereo: false,
    };

    /// A far leg that presented this side's video over the window.
    fn watching(leg: Leg) -> Leg {
        Leg {
            video_frames_received: 900,
            ..leg
        }
    }

    #[test]
    fn loss_where_our_video_goes_suggests_dropping_video() {
        let local = Leg::fold(&[sample(25, 0.0)], 0);
        let report = Report::merged(local.clone(), watching(Leg::fold(&[sample(60, 4.0)], 0)), VIDEO);
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.iter().any(|t| t.action == Action::TurnOffVideo));

        // The same loss on our own downlink: our camera does not cross it.
        let report = Report::one_sided(watching(Leg::fold(&[sample(60, 4.0)], 0)), VIDEO);
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.is_empty(), "{:?}", report.tips);
    }

    /// 2026-12-19: she called from her car in a parking garage on cellular,
    /// camera off; his phone was on home Wi-Fi with its camera on. His leg
    /// got about 1 kbps (her audio alone), heard nine dropouts in 51 s from
    /// her uplink's 50-730 ms round trips, and told him to turn off his
    /// video and to try the relay. They turned the video off and the audio
    /// kept breaking up.
    #[test]
    fn a_starving_leg_without_our_video_gives_no_video_or_relay_tip() {
        let garage = Leg {
            audio_starvations: 9,
            window_ms: 51_320,
            ..Leg::fold(
                &[
                    Sample {
                        goodput_kbps: Some(1),
                        ..sample(48, 0.0)
                    },
                    Sample {
                        goodput_kbps: Some(1),
                        ..sample(730, 4.8)
                    },
                ],
                0,
            )
        };
        let report = Report::one_sided(garage.clone(), VIDEO);
        assert_eq!(report.verdict, Verdict::Poor);
        assert!(report.tips.is_empty(), "{:?}", report.tips);

        // Her leg got his video and was fine: still nothing he could do.
        let fine = watching(Leg::fold(&[sample(60, 0.0)], 0));
        let report = Report::merged(garage.clone(), fine, VIDEO);
        assert_eq!(report.verdict, Verdict::Poor);
        assert!(report.tips.is_empty(), "{:?}", report.tips);

        // Had her leg starved on his video, turning it off would help her.
        let report = Report::merged(garage.clone(), watching(garage.clone()), VIDEO);
        let tips: Vec<_> = report.tips.iter().map(|t| t.action).collect();
        assert_eq!(tips, vec![Action::TurnOffVideo], "{:?}", report.tips);
        assert!(report.tips[0].reason.starts_with("remote leg"));

        // A far leg that got none of his video (his camera was off, or it
        // never arrived) asks for none of it.
        let report = Report::merged(garage.clone(), garage, VIDEO);
        assert!(report.tips.is_empty(), "{:?}", report.tips);
    }

    /// A far leg on audio alone measures a few kbps: no reason to lower video
    /// it does not get.
    #[test]
    fn low_goodput_without_our_video_is_no_tip() {
        let audio_only = Leg::fold(
            &[Sample {
                goodput_kbps: Some(2),
                ..sample(30, 0.0)
            }],
            0,
        );
        let local = Leg::fold(&[sample(25, 0.0)], 0);
        assert!(Report::merged(local.clone(), audio_only.clone(), VIDEO).tips.is_empty());
        let report = Report::merged(local, watching(audio_only), VIDEO);
        assert!(report.tips.iter().any(|t| t.action == Action::TurnOffVideo));
    }

    #[test]
    fn stereo_on_a_lossy_link_suggests_mono() {
        let leg = Leg::fold(&[sample(60, 1.5)], 0);
        let report = Report::one_sided(
            leg,
            Context {
                video_on: false,
                stereo: true,
            },
        );
        assert!(report.tips.iter().any(|t| t.action == Action::TurnOffStereo));
    }

    #[test]
    fn queueing_reads_fair_with_no_tip() {
        let leg = Leg::fold(&[sample(20, 0.0), sample(200, 0.0)], 0);
        let report = Report::one_sided(leg, Context::default());
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.is_empty(), "{:?}", report.tips);
    }

    /// Padding inside a frame (the mic's bursts landing just after a tick)
    /// is no gap: no hole the far side could hear.
    #[test]
    fn padded_samples_without_a_gap_do_not_set_the_verdict() {
        let leg = Leg::fold(&[sample(25, 0.0)], 5_000);
        assert_eq!(Report::one_sided(leg, Context::default()).verdict, Verdict::Good);
    }

    /// 2026-12-14: the answering phone's audio engine restarted as its mic
    /// started sending, one 516 ms gap in a 75 s video call. The record read
    /// poor and told its user to turn the video off. One gap is fair, and mic
    /// gaps never suggest less video.
    #[test]
    fn one_mic_gap_is_fair_and_does_not_turn_video_off() {
        let leg = Leg {
            audio_mic_gaps: 1,
            audio_mic_gap_ms: 516,
            window_ms: 75_258,
            ..Leg::fold(&[sample(10, 0.0)], 12_392)
        };
        let report = Report::one_sided(
            leg,
            Context {
                video_on: true,
                stereo: false,
            },
        );
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.is_empty(), "{:?}", report.tips);
    }

    #[test]
    fn frequent_or_long_mic_gaps_are_poor() {
        let gaps = |count, ms, window_ms| Leg {
            audio_mic_gaps: count,
            audio_mic_gap_ms: ms,
            window_ms,
            ..Leg::fold(&[sample(10, 0.0)], 0)
        };
        let verdict = |leg| {
            Report::one_sided(
                leg,
                Context {
                    video_on: true,
                    stereo: false,
                },
            )
            .verdict
        };
        assert_eq!(verdict(gaps(3, 600, 60_000)), Verdict::Poor, "three a minute");
        assert_eq!(verdict(gaps(3, 600, 600_000)), Verdict::Fair, "three in ten minutes");
        assert_eq!(
            verdict(gaps(1, 30_000, 120_000)),
            Verdict::Poor,
            "a mic quiet for a stretch"
        );
        assert_eq!(verdict(gaps(1, 1_200, 120_000)), Verdict::Fair, "1.2 s of a 2 min call");
        assert_eq!(verdict(gaps(1, 900, 10_000)), Verdict::Fair, "under a second");
        assert_eq!(verdict(gaps(1, 1_000, 0)), Verdict::Poor, "no window: the length alone");
    }

    #[test]
    fn delivery_and_audio_window_metrics_are_folded() {
        let leg = Leg::fold_with_media(&[sample(25, 0.0), sample(30, 0.0)], 12, 1, 2, 3);
        assert_eq!(leg.delivery_bps_mean, Some(3_000_000));
        assert_eq!(leg.audio_underrun_samples, 12);
        assert_eq!(leg.audio_stalls_over_100ms, 1);
        assert_eq!(leg.audio_missing_frames, 2);
        assert_eq!(leg.video_frames_received, 3);
        assert_eq!(leg.video_rendition, None);
        assert_eq!(leg.video_frame_age_ms, None);
        // Twelve padded samples are no gap, and the arrival stall alone is
        // not heard: neither sets the verdict.
        assert_eq!(Report::one_sided(leg, Context::default()).verdict, Verdict::Good);
    }

    /// 2026-12-06: a 30 s LiquidCodec call (frames every 80 ms) had 17-27
    /// arrival gaps over 100 ms from Wi-Fi jitter and one 163 ms dropout, and
    /// read poor. The listener hears dropouts: one or two are fair, three poor.
    #[test]
    fn dropouts_set_the_verdict_and_arrival_stalls_do_not() {
        let jittery = Leg {
            audio_stalls_over_100ms: 27,
            ..Leg::fold(&[sample(10, 0.0)], 0)
        };
        assert_eq!(
            Report::one_sided(jittery.clone(), Context::default()).verdict,
            Verdict::Good
        );
        let video = Context {
            video_on: true,
            stereo: false,
        };
        assert!(Report::one_sided(jittery.clone(), video).tips.is_empty());

        let one = watching(Leg {
            audio_starvations: 1,
            ..jittery.clone()
        });
        let report = Report::merged(jittery.clone(), one, video);
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.is_empty(), "one dropout is no reason to turn the video off");

        let three = watching(Leg {
            audio_starvations: 3,
            ..jittery.clone()
        });
        let report = Report::merged(jittery, three, video);
        assert_eq!(report.verdict, Verdict::Poor);
        assert!(report.tips.iter().any(|t| t.action == Action::TurnOffVideo));
    }

    /// 2026-12-13: a 4.5 min call's record had five dropouts (641 ms in all)
    /// and read poor, with the tip to turn the video off. Dropouts count per
    /// minute of the window.
    #[test]
    fn dropouts_count_per_minute_of_the_window() {
        let video = Context {
            video_on: true,
            stereo: false,
        };
        let leg = |starvations, window_ms| Leg {
            audio_starvations: starvations,
            window_ms,
            ..Leg::fold(&[sample(90, 0.2)], 0)
        };
        let call = Report::one_sided(leg(5, 267_000), video);
        assert_eq!(call.verdict, Verdict::Fair);
        assert!(call.tips.is_empty(), "{:?}", call.tips);
        // Three in a 30 s check is poor, as before.
        assert_eq!(Report::one_sided(leg(3, 30_000), video).verdict, Verdict::Poor);
        // Twenty in ten minutes is two a minute.
        assert_eq!(Report::one_sided(leg(20, 600_000), video).verdict, Verdict::Poor);
        // A leg that says no window (an older peer's) reads the count alone.
        assert_eq!(Report::one_sided(leg(3, 0), video).verdict, Verdict::Poor);
    }

    #[test]
    fn a_merged_check_takes_the_worse_leg_and_tips_from_the_far_one() {
        let local = Leg::fold(&[sample(25, 0.0)], 0);
        let remote = watching(Leg::fold(&[sample(60, 4.0)], 0));
        let report = Report::merged(
            local,
            remote,
            Context {
                video_on: true,
                stereo: false,
            },
        );
        assert_eq!(report.verdict, Verdict::Fair);
        assert!(report.tips.iter().any(|t| t.action == Action::TurnOffVideo));
        assert!(report.remote.is_some());
    }

    #[test]
    fn audio_arrival_window_counts_are_deltas() {
        let mut arrival = AudioArrival::new();
        arrival.record(0, 0, 20_000);
        let before = arrival;
        arrival.record(150_000, 140_000, 20_000);
        arrival.record(160_000, 160_000, 20_000);
        arrival.record_starvation(90_000);
        assert_eq!(arrival.window_counts_since(&before), (1, 6, 1));
    }

    #[test]
    fn older_remote_leg_json_defaults_new_health_fields() {
        let leg: Leg = serde_json::from_str(
            r#"{"rtt_ms_min":20,"rtt_ms_max":30,"loss_pct_mean":0.0,"goodput_kbps_mean":null,"audio_underrun_samples":0}"#,
        )
        .unwrap();
        assert_eq!(leg.delivery_bps_mean, None);
        assert_eq!(leg.audio_stalls_over_100ms, 0);
        assert_eq!(leg.audio_missing_frames, 0);
        assert_eq!(leg.audio_starvations, 0);
        assert_eq!(leg.video_frames_received, 0);
        assert_eq!(leg.video_rendition, None);
        assert_eq!(leg.video_frame_age_ms, None);
        assert_eq!(leg.window_ms, 0);
    }

    #[test]
    fn progress_serializes_as_tagged_json() {
        let json = serde_json::to_string(&Progress::Sampling {
            elapsed_ms: 250,
            total_ms: 1_000,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"sampling","elapsed_ms":250,"total_ms":1000}"#);
    }

    fn point(t_ms: u64) -> NetPoint {
        NetPoint {
            t_ms,
            rtt_ms: 25,
            min_rtt_ms: 20,
            loss_pct: 0.0,
            goodput_kbps: Some(2_000),
            delivery_bps: Some(3_000_000),
            relay: false,
        }
    }

    #[test]
    fn codec_clock_counts_slow_frames() {
        let mut clock = CodecClock::new();
        assert_eq!(clock.timing(), CodecTiming::default());
        for us in [5_000, 15_000, 25_000, 95_000] {
            clock.record(us);
        }
        let timing = clock.timing();
        assert_eq!(timing.frames, 4);
        assert_eq!(timing.mean_ms, 35.0);
        assert_eq!(timing.max_ms, 95.0);
        assert_eq!(timing.over_20ms, 2);
        assert_eq!(timing.over_80ms, 1);
    }

    /// The shell decodes the record by field name (`ios/Idfon/HealthCard.swift`,
    /// fixture in `ios/Checks/HealthCardCheck`). A renamed field makes the card
    /// silently say "no call to report", so the names are pinned here.
    #[test]
    fn record_json_shape_is_the_shell_contract() {
        fn keys(value: &serde_json::Value) -> Vec<&str> {
            let mut keys: Vec<&str> = value.as_object().expect("object").keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys
        }
        let record = CallRecord {
            started_ms: 1,
            duration_ms: 2,
            context: Context {
                video_on: true,
                stereo: false,
            },
            audio: AudioStats::default(),
            report: Report::one_sided(Leg::default(), Context::default()),
            timeline: vec![point(0)],
            path_switches: vec![PathSwitch {
                t_ms: 0,
                path: "PathId(0)".into(),
                relay: false,
                local_addr: "192.168.1.42".into(),
                remote_addr: "192.168.1.7:50000".into(),
            }],
            packets: Some(PacketCounts::default()),
            tags: vec!["PQC".into()],
            liquid: Some(LiquidTiming::default()),
            video_rate: Some(VideoRateRecord::default()),
            frame_waits: BTreeMap::from([("250-400k".into(), vec![0; 23])]),
            tiles: vec![TileStep {
                at_ms: 3,
                from: 2,
                to: 1,
                reason: "audio dry".into(),
                showing: 2,
            }],
        };
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(
            keys(&json),
            [
                "audio",
                "context",
                "duration_ms",
                "frame_waits",
                "liquid",
                "packets",
                "path_switches",
                "report",
                "started_ms",
                "tags",
                "tiles",
                "timeline",
                "video_rate"
            ]
        );
        assert_eq!(keys(&json["tiles"][0]), ["at_ms", "from", "reason", "showing", "to"]);
        assert_eq!(
            keys(&json["liquid"]["decode"]),
            ["frames", "max_ms", "mean_ms", "over_20ms", "over_80ms"]
        );
        assert_eq!(
            keys(&json["packets"]),
            [
                "lost",
                "open_paths",
                "path_lost",
                "path_mtu_probes",
                "path_sent",
                "path_spurious",
                "sent"
            ]
        );
        assert_eq!(
            keys(&json["audio"]),
            [
                "arrival_jitter_ms",
                "caught_up_ms",
                "concealed_packets",
                "duration_ms",
                "frames",
                "late_emits",
                "longest_starved_ms",
                "max_gap_ms",
                "missing_frames",
                "missing_ms",
                "pauses",
                "playout_max_ms",
                "playout_p50_ms",
                "playout_p90_ms",
                "recovered_packets",
                "stalls_over_100ms",
                "startup_ms",
                "starvations",
                "starved_ms",
                "unbridged_gaps",
                "underrun_samples",
            ]
        );
        assert_eq!(keys(&json["report"]), ["local", "remote", "tips", "verdict"]);
        assert_eq!(
            keys(&json["report"]["local"]),
            [
                "audio_mic_gap_ms",
                "audio_mic_gaps",
                "audio_mic_trim_ms",
                "audio_mic_trims",
                "audio_missing_frames",
                "audio_pump_late_ms",
                "audio_pump_late_wakes",
                "audio_stalls_over_100ms",
                "audio_starvations",
                "audio_underrun_samples",
                "delivery_bps_mean",
                "goodput_kbps_mean",
                "loss_pct_mean",
                "rtt_ms_max",
                "rtt_ms_min",
                "video_frame_age_ms",
                "video_frames_received",
                "video_rendition",
                "window_ms"
            ]
        );
        assert_eq!(json["report"]["verdict"], "good", "verdict is a snake_case string");
        assert_eq!(
            keys(&json["timeline"][0]),
            [
                "delivery_bps",
                "goodput_kbps",
                "loss_pct",
                "min_rtt_ms",
                "relay",
                "rtt_ms",
                "t_ms"
            ]
        );
        assert_eq!(
            keys(&json["path_switches"][0]),
            ["local_addr", "path", "relay", "remote_addr", "t_ms"]
        );
        assert_eq!(keys(&json["context"]), ["stereo", "video_on"]);
    }

    #[test]
    fn decimate_keeps_the_last_point_and_a_bounded_count() {
        let points: Vec<NetPoint> = (0..10).map(point).collect();
        let out = decimate(&points, 4);
        assert!(out.len() <= 4);
        assert_eq!(out.first().unwrap().t_ms, 0);
        assert_eq!(out.last().unwrap().t_ms, 9);
    }

    #[test]
    fn decimate_passes_short_timelines_through() {
        let points: Vec<NetPoint> = (0..3).map(point).collect();
        assert_eq!(decimate(&points, 4), points);
    }

    /// A silent talker sends nothing (voice DTX): the quiet after a declared
    /// pause is neither a stall nor lost media. On the 2026-12-02 phone calls
    /// every pause between words counted as a stall and as ~1.5x its length
    /// in missing frames.
    #[test]
    fn audio_arrival_leaves_declared_pauses_out() {
        let mut arrival = AudioArrival::new();
        arrival.record(0, 0, 20_000);
        arrival.record(20_000, 20_000, 20_000);
        arrival.record_pause();
        arrival.record_pause(); // one pause, however often it is said
                                // 2 s later the talker resumes with a short first frame.
        arrival.record(2_040_000, 2_040_000, 13_500);
        arrival.record(2_053_500, 2_053_500, 20_000);
        let stats = arrival.stats(0);
        assert_eq!(stats.pauses, 1);
        assert_eq!(stats.stalls_over_100ms, 0);
        assert_eq!(stats.max_gap_ms, 20);
        assert_eq!(stats.missing_frames, 0);
        assert!(stats.arrival_jitter_ms < 5.0, "{}", stats.arrival_jitter_ms);
        // A real stall after the pause still counts.
        arrival.record(2_253_500, 2_073_500, 20_000);
        assert_eq!(arrival.stats(0).stalls_over_100ms, 1);
    }

    /// 2026-12-06: after a pause the decode path handed over a 2.75 ms tail
    /// on the old timeline, then the resumed frame with the pts jump. The
    /// tail used up the pause, so every pause counted as 10-19 missing frames.
    #[test]
    fn audio_arrival_leaves_a_pause_out_when_a_tail_frame_comes_first() {
        let mut arrival = AudioArrival::new();
        arrival.record(0, 0, 80_000);
        arrival.record(80_000, 80_000, 80_000);
        arrival.record_pause();
        // 1.2 s later: the tail, contiguous with the speech before the pause...
        arrival.record(1_280_000, 160_000, 2_750);
        // ...then the resumed speech, 1.14 s on.
        arrival.record(1_280_240, 1_302_750, 57_250);
        arrival.record(1_360_000, 1_360_000, 80_000);
        let stats = arrival.stats(0);
        assert_eq!((stats.missing_frames, stats.missing_ms), (0, 0));
        assert_eq!(stats.stalls_over_100ms, 0);
        // Media lost after that is counted, and its length kept.
        arrival.record(1_600_000, 1_600_000, 80_000);
        let stats = arrival.stats(0);
        assert_eq!((stats.missing_frames, stats.missing_ms), (2, 160));
    }

    #[test]
    fn audio_arrival_divides_missing_media_by_the_longer_frame() {
        let mut arrival = AudioArrival::new();
        arrival.record(0, 0, 13_500);
        // 40 ms missing after a short frame: two 20 ms frames, not three.
        arrival.record(73_500, 53_500, 20_000);
        assert_eq!(arrival.stats(0).missing_frames, 2);
    }

    #[test]
    fn audio_arrival_folds_playout_trouble() {
        let mut arrival = AudioArrival::new();
        arrival.record_starvation(80_000);
        arrival.record_starvation(250_000);
        arrival.record_late_emits(3);
        arrival.record_losses(1, 2, 1);
        let stats = arrival.stats(0);
        assert_eq!(
            (stats.starvations, stats.starved_ms, stats.longest_starved_ms),
            (2, 330, 250)
        );
        assert_eq!(stats.late_emits, 3);
        assert_eq!(
            (stats.recovered_packets, stats.concealed_packets, stats.unbridged_gaps),
            (1, 2, 1)
        );
    }

    #[test]
    fn audio_arrival_folds_gaps_jitter_and_missing_frames() {
        let mut arrival = AudioArrival::new();
        arrival.record(100_000, 0, 20_000); // first frame: startup, no gap
        arrival.record(120_000, 20_000, 20_000); // on time
        arrival.record(180_000, 80_000, 20_000); // 60 ms stall + 2 lost frames
        let stats = arrival.stats(5_000);
        assert_eq!(stats.frames, 3);
        assert_eq!(stats.duration_ms, 60);
        assert_eq!(stats.startup_ms, 100);
        assert_eq!(stats.max_gap_ms, 60);
        assert_eq!(stats.stalls_over_100ms, 0); // 60 ms gap is not a stall
        assert_eq!(stats.missing_frames, 2);
        assert_eq!(stats.underrun_samples, 5_000);
        // gaps 20 ms and 60 ms → mean 40, stddev 20
        assert!((stats.arrival_jitter_ms - 20.0).abs() < 1e-6);
    }

    #[test]
    fn audio_arrival_counts_100ms_gaps_as_stalls() {
        let mut arrival = AudioArrival::new();
        arrival.record(0, 0, 20_000);
        arrival.record(250_000, 20_000, 20_000);
        let stats = arrival.stats(0);
        assert_eq!(stats.stalls_over_100ms, 1);
    }

    #[test]
    fn an_empty_audio_fold_is_all_zeroes() {
        let stats = AudioArrival::new().stats(7);
        assert_eq!(stats.frames, 0);
        assert_eq!(stats.arrival_jitter_ms, 0.0);
        assert_eq!(stats.underrun_samples, 7);
        assert_eq!(
            (stats.playout_p50_ms, stats.playout_p90_ms, stats.playout_max_ms),
            (None, None, None)
        );
    }

    #[test]
    fn audio_arrival_folds_playout_depth() {
        let mut arrival = AudioArrival::new();
        // 8 writes at ~95 ms, then 2 deep ones after a stall.
        for _ in 0..8 {
            arrival.record_playout(95_000);
        }
        arrival.record_playout(380_000);
        arrival.record_playout(1_200_000); // beyond the buckets: the max says how deep
        let stats = arrival.stats(0);
        assert_eq!(stats.playout_p50_ms, Some(100));
        assert_eq!(stats.playout_p90_ms, Some(390));
        assert_eq!(stats.playout_max_ms, Some(1_200));
        // A percentile never reads above the deepest write.
        let mut shallow = AudioArrival::new();
        shallow.record_playout(93_000);
        assert_eq!(shallow.stats(0).playout_p50_ms, Some(93));
        // An old record without the fields still reads.
        let mut json = serde_json::to_value(stats).unwrap();
        json.as_object_mut()
            .unwrap()
            .retain(|key, _| !key.starts_with("playout"));
        let old: AudioStats = serde_json::from_value(json).unwrap();
        assert_eq!(old.playout_p50_ms, None);
    }

    /// The far side writes its own leg and its frames' timestamps: any number
    /// folds and gives a verdict (crates/idfon-stress).
    #[test]
    fn any_numbers_fold() {
        idfon_stress::rounds("audio arrivals", |rng| {
            let mut arrival = AudioArrival::new();
            for _ in 0..8 {
                if rng.one_in(4) {
                    arrival.record_pause();
                }
                arrival.record(rng.below(1 << 40) as u64, rng.number(), rng.below(1 << 20) as u64);
            }
            let _ = arrival.stats(0);
        });
        let leg = serde_json::to_string(&Leg {
            audio_mic_gap_ms: 1_200,
            loss_pct_mean: 1.5,
            goodput_kbps_mean: Some(500),
            window_ms: 5_000,
            ..Leg::default()
        });
        idfon_stress::text("health legs", &[&leg.unwrap()], |text| {
            if let Ok(leg) = serde_json::from_str::<Leg>(text) {
                Report::merged(Leg::default(), leg, Context::default());
            }
        });
    }
}
