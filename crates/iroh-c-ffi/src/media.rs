//! Current native media bridge built on the current iroh-live/moq-media APIs.
//!
//! The old iroh-live media backend was intentionally removed. The apps push
//! frames/samples into the current source model; capture and decode ownership
//! stays in moq-audio/moq-video.
//!
//! ## Calls
//!
//! A process holds any number of calls at once. Each is a [`MediaCall`] named
//! by a `u64` handle from `media_call_open` (0 is never a call); every entry
//! that acts on one call takes the handle first, and a stale handle is a
//! harmless error. State splits three ways:
//!
//! - **Device** (process-wide): the capture input (the shell's PCM and camera
//!   pushes, which fan out to the calls), the shell playback callback and the
//!   one [`crate::mixer::Mixer`] it feeds, volume, bitrate, the redundancy
//!   ladder, the path-change clock, the liquid codec registration.
//! - **Media plane** (process-wide, shared by every call): the endpoint, node
//!   and accept side ([`MediaPlane`]). Each publication, listen leg and video
//!   watch holds it, and it shuts down when the last of them ends. It has to
//!   be shared: on iOS a call rides the in-process daemon's identity endpoint
//!   through side channels, one mount per ALPN.
//! - **Per call**: its publication (random broadcast name, members-only
//!   audience), its listen legs, subscribe state, last error, live config,
//!   send switches and focus, capture queues and media clock, group members,
//!   audio preference, A/V clock and incoming video (crate::video).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ffi::c_void,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering},
    sync::{Arc, Mutex, MutexGuard, Weak},
};

use iroh::{protocol::Router, Endpoint, EndpointAddr, EndpointId};
use iroh_live::layout::LiveLayout;
use iroh_live::media::{
    AudioSource, LocalBroadcast, SubscriptionExt as _, VideoEncoding, VideoFormat, VideoRendition, VideoSource,
};
use iroh_live::{BroadcastTicket, Node, Reach};
use moq_audio::encode::{Codec as AudioCodec, Config as AudioOptions};
use moq_audio::{Format, Frame as AudioFrame};
use moq_video::{encode::Codec as VideoCodec, Frame as VideoFrame, Size, Surface};
use n0_future::{boxed::BoxStream, stream::unfold};
use safer_ffi::prelude::*;

use idfon_media::seam::{
    audio_frames, video_frames_with_demand, AudioCapture, AudioInput, AudioPlayback, DeviceAudioCapture,
    FileAudioCapture, PacedPlayback,
};

use crate::util::tokio_executor;

const AUDIO_CAPACITY: usize = 48_000 * 2;
// carried-state: scope=process, ends=process exit, by design: since-launch counters for logs and tests, steer nothing
static AUDIO_SAMPLES_PUSHED: AtomicU64 = AtomicU64::new(0);
static AUDIO_FRAMES_ENCODED: AtomicU64 = AtomicU64::new(0);
static AUDIO_FRAMES_DECODED: AtomicU64 = AtomicU64::new(0);
/// Samples a send pump had to pad because capture fell behind, every call
/// since launch. Health reads deltas of it.
// carried-state: scope=process, ends=process exit,
// by design: health reads deltas from each call's start (underruns_at_start)
static AUDIO_UNDERRUN_SAMPLES: AtomicU64 = AtomicU64::new(0);
/// Mic gaps the send pumps sent ([`MicWatch`]), and their length in
/// microseconds, every call since launch. Health reads deltas of them.
// carried-state: scope=process, ends=process exit,
// by design: health reads deltas from each call's start (mic_gaps_at_start)
static AUDIO_MIC_GAPS: AtomicU64 = AtomicU64::new(0);
static AUDIO_MIC_GAP_US: AtomicU64 = AtomicU64::new(0);
/// Trims of mic audio the send queues made because their pump fell behind
/// capture, each a cut the far side hears in this side's audio, and how much
/// they dropped in microseconds, every call since launch. Health reads deltas
/// of them.
// carried-state: scope=process, ends=process exit,
// by design: health reads deltas from each call's start (mic_gaps_at_start)
static AUDIO_MIC_TRIMS: AtomicU64 = AtomicU64::new(0);
static AUDIO_MIC_TRIM_US: AtomicU64 = AtomicU64::new(0);
/// Send-pump wake-ups more than [`PUMP_LATE`] late, and how late they were in
/// microseconds, every call since launch: how late this device runs the
/// pump's thread (before 2026-12-20 the queue trimmed that much speech).
// carried-state: scope=process, ends=process exit,
// by design: health reads deltas from each call's start (mic_gaps_at_start)
static AUDIO_PUMP_LATE: AtomicU64 = AtomicU64::new(0);
static AUDIO_PUMP_LATE_US: AtomicU64 = AtomicU64::new(0);
/// How late a send-pump wake-up may be before it counts as late: tokio's own
/// line for a missed tick.
const PUMP_LATE: std::time::Duration = std::time::Duration::from_millis(5);
/// The send pump's frame: 20 ms of mic audio a tick.
const PUMP_FRAME: std::time::Duration = std::time::Duration::from_millis(20);
/// A send pump this far behind its schedule starts the schedule again from
/// now instead of catching up: capture's audio from that long ago is trimmed
/// already ([`Capture::push_audio`]), so catching up would only send padding.
const PUMP_RESYNC: std::time::Duration = std::time::Duration::from_millis(200);
// carried-state: scope=process, ends=process exit, by design: since-launch counts for logs;
// video_rate's CameraFlow counts from each call's first reading
static VIDEO_FRAMES_PUSHED: AtomicU64 = AtomicU64::new(0);
static VIDEO_FRAMES_CONSUMED: AtomicU64 = AtomicU64::new(0);
/// The camera's clockwise turn in degrees, a quarter turn
/// (`media_video_set_rotation`). One camera, so one value for every call.
/// Kept between calls on purpose: the iPhone app's rotation coordinator
/// outlives the call (it is replaced only when the capture session is set
/// up again, which sends the turn at once) and sends every change, between
/// calls too, so the value is the phone's current turn. Reset at a call's
/// close, a call on a phone held sideways would go out upright until the
/// phone turned. The Mac never sets it (0, upright).
// carried-state: scope=process, ends=replaced by the shell's next media_video_set_rotation, which the iPhone
// app sends on every turn and at each capture setup, between calls too; 0 (upright) until the first
static VIDEO_ROTATION: AtomicU32 = AtomicU32::new(0);

/// Whether the shell's camera frames are wider than tall: a Mac pushes its
/// landscape camera; a phone pushes portrait, its capture turning the
/// sensor's frames upright for a phone held upright. The source and every
/// rung take this shape, since a frame of the other shape is stretched to
/// fit. The OS decides unless the shell says otherwise
/// (`media_video_set_camera_shape`).
///
/// WARNING: Regression Zone. From the iroh-live port (215e4ba) to 2026-12-10
/// every rung was portrait, and the Mac's 1280x720 camera went out squashed
/// into 720x1280 with no test noticing. Check: the test
/// `the_ladder_is_shaped_like_the_camera`, and a Mac caller's face on a phone.
// carried-state: scope=process, ends=replaced by the shell's next media_video_set_camera_shape;
// the OS default until then
static CAMERA_LANDSCAPE: AtomicBool = AtomicBool::new(cfg!(target_os = "macos"));

/// `size` stood the way the camera's frames stand (sizes are written portrait).
fn camera_shaped(width: u32, height: u32) -> Size {
    shaped(width, height, CAMERA_LANDSCAPE.load(Ordering::Relaxed))
}

fn shaped(width: u32, height: u32, landscape: bool) -> Size {
    if landscape {
        Size::new(height, width)
    } else {
        Size::new(width, height)
    }
}

/// The shape of the frames the shell pushes (`media_video_push_frame`), for
/// a shell whose camera does not stand the OS's way: portrait on a phone,
/// landscape on a Mac. Calls that publish after this shape their rungs like
/// it, so its frames are scaled, not stretched.
#[ffi_export]
pub fn media_video_set_camera_shape(width: u32, height: u32) {
    CAMERA_LANDSCAPE.store(width > height, Ordering::Relaxed);
}

/// The running publisher's settings, kept for the summary and track rebuilds.
#[derive(Clone)]
struct LiveConfig {
    audio: bool,
    video: bool,
    push_audio: bool,
    file_audio: Option<PathBuf>,
    codec: AudioCodec,
    sample_rate: u32,
    channels: u32,
}

/// Audio samples the send pumps could not fill in time, for health checks.
pub(crate) fn underruns() -> u64 {
    AUDIO_UNDERRUN_SAMPLES.load(Ordering::Relaxed)
}

/// The send pumps' mic counters since launch, for health checks.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MicCounts {
    /// Mic gaps the pumps sent, and how long they ran in microseconds.
    pub(crate) gaps: u64,
    pub(crate) gap_us: u64,
    /// Trims of mic audio a pump fell behind on, and how much they dropped
    /// in microseconds.
    pub(crate) trims: u64,
    pub(crate) trim_us: u64,
    /// Pump wake-ups more than 5 ms late, and how late in microseconds.
    pub(crate) late_wakes: u64,
    pub(crate) late_us: u64,
}

/// The send pumps' mic counters now ([`MicCounts`]).
pub(crate) fn mic_counts() -> MicCounts {
    MicCounts {
        gaps: AUDIO_MIC_GAPS.load(Ordering::Relaxed),
        gap_us: AUDIO_MIC_GAP_US.load(Ordering::Relaxed),
        trims: AUDIO_MIC_TRIMS.load(Ordering::Relaxed),
        trim_us: AUDIO_MIC_TRIM_US.load(Ordering::Relaxed),
        late_wakes: AUDIO_PUMP_LATE.load(Ordering::Relaxed),
        late_us: AUDIO_PUMP_LATE_US.load(Ordering::Relaxed),
    }
}

/// Whether call `call` sends video, for its health record and tips.
pub(crate) fn sends_video(call: u64) -> bool {
    lookup(call).is_some_and(|call| call.capture.video_enabled.load(Ordering::Relaxed))
}
/// The newest pushed camera frame: (width, height, pixels, pts in µs).
type PushedFrame = (u32, u32, Pixels, u64);

/// A pushed camera frame's pixels, tightly packed.
#[derive(Clone)]
enum Pixels {
    /// From `media_video_push_frame` (CoreVideo's BGRA, reordered).
    Rgba(Vec<u8>),
    /// Y, then U, then V, from `media_video_push_yuv`: what the encoder
    /// takes, so it is not converted again. Full range, BT.601 (JFIF).
    I420(Vec<u8>),
}

impl Pixels {
    fn surface(self, size: Size) -> Result<Surface, moq_video::Error> {
        match self {
            Pixels::Rgba(pixels) => Surface::rgba(&pixels, size),
            Pixels::I420(planes) => {
                let jfif = moq_video::Color {
                    range: moq_video::color::Range::Full,
                    ..moq_video::Color::BT601
                };
                Ok(Surface::I420(moq_video::I420::new(size, planes)?.with_color(jfif)))
            }
        }
    }
}
// carried-state: scope=leg, ends=taken when a listen leg ends, and by release_playback_if_idle once no call listens
static PLAYBACK_CONTROL: Mutex<Option<moq_audio::playback::Control>> = Mutex::new(None);
// carried-state: scope=call, ends=release_playback_if_idle (from unsubscribe) takes it once no call listens
static PLAYBACK_ENGINE: Mutex<Option<moq_audio::playback::Engine>> = Mutex::new(None);
// carried-state: scope=setting, ends=replaced by the next media_audio_set_volume; the next call plays at it
static VOLUME: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(100);
/// The Opus voice bitrate per channel a call's encoder opens at. A setting,
/// not call state: the mac app's audio settings set it from what the user
/// typed and applied, no call writes it, and audio ABR retunes each call's
/// own encoder (crate::abr), never this.
// carried-state: scope=setting, ends=replaced by the next media_audio_set_bitrate (a user's choice);
// every later call's encoder starts from it
static BITRATE: AtomicU64 = AtomicU64::new(36_000);

/// The deep redundancy (DRED) cover, matching the decode `conceal` bound: a
/// burst this long recovers instead of concealing.
const DRED_COVER: std::time::Duration = std::time::Duration::from_millis(120);

/// Redundancy modes for [`redundancy_for`]: docs/media-adaptation.md §D7.1's
/// `off | inband | dred`, plus `auto`, the default unless the ladder forces
/// `inband` (`media_audio_set_fec`).
mod redundancy {
    /// Derive from the call shape (see [`super::redundancy_for`]).
    pub const AUTO: u8 = 0;
    /// Show holes as sent.
    pub const OFF: u8 = 1;
    /// Opus in-band FEC (LBRR).
    pub const INBAND: u8 = 2;
    /// Opus deep redundancy (DRED).
    pub const DRED: u8 = 3;
}
/// The ladder's override (`media_audio_set_fec`), for the calls open now
/// and any that open while one is: back to automatic when the last call
/// closes. The iOS app sets it before each publish, but a shell that sets it
/// only on a re-publish (the Mac) built every later call's first encoder on
/// the previous call's mode.
// carried-state: scope=call, ends=media_call_close resets it to auto once no call is open (forget_call)
static REDUNDANCY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(redundancy::AUTO);
/// `MediaCall::audio_redundancy` of a track with no Opus rendition.
const REDUNDANCY_NONE: u8 = u8::MAX;
/// `MediaCall::audio_redundancy` before the call built a track.
const REDUNDANCY_UNKNOWN: u8 = u8::MAX - 1;

/// The redundancy mode in effect for a call: an explicit override (the
/// ladder's `media_audio_set_fec`), else the automatic §D7.1 split — DRED for
/// quality calls (stereo, and the audio of any video call: video is the shed
/// rung, its audio must survive it), LBRR for mono voice, nothing for
/// non-Opus.
fn redundancy_for(override_mode: u8, codec: AudioCodec, channels: u32, video: bool) -> u8 {
    match override_mode {
        redundancy::AUTO => {
            if codec != AudioCodec::Opus {
                redundancy::OFF
            } else if channels > 1 || video {
                redundancy::DRED
            } else {
                redundancy::INBAND
            }
        }
        mode => mode,
    }
}

/// The call's audio encoding with redundancy override `redundancy` (what
/// [`REDUNDANCY`] held when the build began) applied — the one place both
/// construction sites (`start_live` and the track rebuild) mirror.
fn call_options(
    redundancy: u8,
    codec: AudioCodec,
    sample_rate: u32,
    channels: u32,
    video: bool,
) -> anyhow::Result<AudioOptions> {
    let layout = moq_audio::Layout::from_channels(channels)
        .map_err(|err| anyhow::anyhow!("audio channels {channels}: {err}"))?;
    let mut options = AudioOptions::new(sample_rate, layout);
    options.codec = codec;
    let mode = redundancy_for(redundancy, codec, channels, video);
    // BITRATE is per channel: stereo speech wants ~64 kbps at the 32 kbps
    // default (music wants `media_audio_set_bitrate`). DRED and the stereo
    // image both need the 48 kbps per channel floor (docs/media-adaptation.md
    // §D7/D7.1); the floor stays so the rates match the fork's once it returns.
    let per_channel = BITRATE.load(Ordering::Relaxed).max(
        if codec == AudioCodec::Opus && (channels > 1 || mode == redundancy::DRED) {
            48_000
        } else {
            0
        },
    );
    options.bitrate =
        (codec == AudioCodec::Opus).then(|| moq_net::bandwidth::Rate::from_bps(per_channel * u64::from(channels)));
    // Voice: VoIP coding with discontinuous transmission, so silence costs
    // ~nothing on the wire (the old `dtx` knob). Stereo is music mode.
    if codec == AudioCodec::Opus {
        options.kind = Some(if channels > 1 {
            moq_audio::encode::Kind::Music
        } else {
            moq_audio::encode::Kind::Voice
        });
    }
    // §D7.1's split: `inband` is Opus LBRR (mono voice), `dred` the stereo-safe deep
    // redundancy (needs the 48 kbps per channel floor above). The receiver rebuilds lost
    // packets from either through moq-audio's recovering decode (`recover: Some(true)`):
    // single holes from LBRR, bursts from DRED.
    if codec == AudioCodec::Opus {
        options.fec = mode == redundancy::INBAND;
        options.dred = (mode == redundancy::DRED).then_some(DRED_COVER);
    }
    if codec == AudioCodec::Liquid {
        // Fixed 80 ms frames; the codec carries its own redundancy, not the encoder knobs.
        options.frame_duration = std::time::Duration::from_millis(80);
        // Voice: withhold silence after a 320 ms hangover, as Opus DTX does
        // (group-live-chat G3): a silent member costs no fanout, and no
        // encoder or decoder work on either side.
        options.kind = Some(moq_audio::encode::Kind::Voice);
    }
    Ok(options)
}

/// Prefer `codec` (`liquid`, `opus`, ...; empty clears) among a publisher's
/// audio renditions for the call's next and current subscription: the codec
/// the call's invite names (`audio_codec=`). Set before subscribing; cleared
/// by `media_live_unsubscribe`. Returns 0, or 1 for an unknown call.
#[ffi_export]
pub fn media_live_set_audio_preference(call: u64, codec: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let codec = codec.to_str().trim();
    *lock(&call.audio_preference) = (!codec.is_empty()).then(|| codec.to_string());
    0
}

/// The catalog's audio renditions, for crate::audio_rendition, less those
/// this side does not open (`opens_audio`).
fn audio_renditions(catalog: &iroh_live::media::Catalog) -> Vec<crate::audio_rendition::Rendition> {
    crate::audio_rendition::in_publisher_order(
        catalog
            .audio
            .renditions
            .iter()
            .filter(|(_, config)| idfon_media::seam::opens_audio(config.sample_rate, config.channel_count))
            .map(|(name, config)| {
                let codec = config.codec.to_string();
                let model = (codec == "liquid")
                    .then(|| crate::audio_rendition::liquid_model(name))
                    .flatten()
                    .map(str::to_owned);
                crate::audio_rendition::Rendition {
                    name: name.clone(),
                    codec,
                    bitrate: config.bitrate,
                    model,
                }
            })
            .collect(),
    )
}

/// A human status for one call, for checking the adaptive heuristics rather than reading IDs: one line
/// for the incoming video (rendition, resolution, codec, frame rate, hardware or software decode, the
/// rendition's bitrate) and one for the call (audio codecs each way, direct or relay, round trip, loss,
/// the delivery-rate estimate adaptation acts on). Empty when nothing is live or the call is unknown. E.g.
/// `high 720p · HEVC · 30 fps · HW decode · 1.5 Mbps` / `LiquidCodec · direct · 10 ms · 0% loss · 4.8 Mbps avail`.
///
/// The video line and the codecs are the call's own; the path and its
/// signals are the health attachment's, shown only on the call health
/// follows (the newest call whose leg attached), so no call shows another's
/// path, or a dead call's.
#[ffi_export]
pub fn media_live_summary(call: u64) -> char_p::Box {
    let Some(call) = lookup(call) else {
        return char_p::new("");
    };
    fn rate(bps: u64) -> String {
        if bps >= 1_000_000 {
            format!("{:.1} Mbps", bps as f64 / 1e6)
        } else {
            format!("{} kbps", (bps + 500) / 1_000)
        }
    }
    // Line 1: the incoming video — what the adaptive ladder picked and how it is arriving.
    let mut video: Vec<String> = Vec::new();
    if let Some(v) = crate::video::incoming_video(&call.video) {
        let p = format!("{}p", v.width.min(v.height));
        video.push(match v.rendition {
            Some(name) => format!("{name} {p}"),
            None => p,
        });
        if let Some(codec) = v.codec {
            video.push(codec.into());
        }
        if let Some(fps) = v.fps {
            video.push(format!("{} fps", fps.round() as u32));
        }
        match v.hardware {
            Some(true) => video.push("HW decode".into()),
            Some(false) => video.push("SW decode".into()),
            None => {}
        }
        if let Some(bps) = v.bitrate {
            video.push(rate(bps));
        }
    }
    // Line 2: audio codecs each way, then the path and the signals adaptation acts on.
    let mut line: Vec<String> = Vec::new();
    let codec_name = |codec: &str| match codec {
        "liquid" => "LiquidCodec".to_string(),
        "opus" => "Opus".to_string(),
        "pcm" => "PCM".to_string(),
        other => other.to_string(),
    };
    let incoming = lock(&call.incoming_codec).clone();
    let outgoing = lock(&call.live_config).as_ref().map(|c| c.codec.to_string());
    match (incoming, outgoing) {
        (Some(i), Some(o)) if i == o => line.push(codec_name(&i)),
        (Some(i), Some(o)) => line.push(format!("{} ↓ {} ↑", codec_name(&i), codec_name(&o))),
        (Some(i), None) => line.push(codec_name(&i)),
        (None, Some(o)) => line.push(codec_name(&o)),
        (None, None) => {}
    }
    if let Some(net) = crate::health::network_summary(call.id) {
        line.push(if net.relay { "relay".into() } else { "direct".into() });
        if let Some(rtt) = net.rtt_ms {
            line.push(format!("{rtt} ms"));
        }
        line.push(format!("{:.0}% loss", net.loss_pct));
        if let Some(bps) = net.delivery_bps {
            line.push(format!("{} avail", rate(bps)));
        }
    }
    // The rendition and codec names are the remote catalog's.
    crate::util::c_text(
        [video.join(" · "), line.join(" · ")]
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Playout floor for LiquidCodec tracks: one 80 ms packet plus 40 ms of arrival slack.
const LIQUID_PLAYOUT_FLOOR_MS: u64 = 120;

/// The decoder's longest wait for a missing audio packet: the start, the
/// wait while a retransmit can still land in time, and the fixed wait when
/// playback has no adaptive target (device playback).
const DECODE_WAIT_MAX: std::time::Duration = std::time::Duration::from_millis(250);
/// When a retransmit cannot land within [`DECODE_WAIT_MAX`], the decoder stops
/// waiting this long before playout would run dry, and rebuilds the packet
/// from the next one's redundancy (Opus FEC or DRED, LiquidCodec's copy).
const DECODE_WAIT_MARGIN: std::time::Duration = std::time::Duration::from_millis(40);
/// The decoder waits at least this long: a packet reordered by a few
/// milliseconds still plays as itself.
const DECODE_WAIT_MIN: std::time::Duration = std::time::Duration::from_millis(40);
/// The wait for a missing LiquidCodec packet: none. Each LiquidCodec packet
/// carries copies of the frames before it (three; one from builds before
/// 2026-12-20), so the packet after a lost or reordered one rebuilds it
/// exactly; a retransmit could only bring the same frame later.
///
/// The wait counts from where the next packet begins to the newest packet's
/// start, so with 80 ms packets anything above zero holds a lost packet until
/// at least the second packet after it lands. The Opus wait of 250 ms held it
/// for the fifth, about 400 ms, past a ~210 ms playout: on 2026-12-20 every
/// lost packet whose retransmit took longer ran playout dry (83–134 ms), and the
/// copy that had already arrived was never used.
const LIQUID_DECODE_WAIT: std::time::Duration = std::time::Duration::ZERO;
/// A retransmit must land this far inside [`DECODE_WAIT_MAX`] to be waited for.
const RETRANSMIT_SLACK: std::time::Duration = std::time::Duration::from_millis(20);
/// Once giving up early, a retransmit must land this much further inside the
/// long wait before the decoder waits for it again, so a round trip near the
/// edge does not flip the subscription back and forth.
const RETRANSMIT_HYSTERESIS: std::time::Duration = std::time::Duration::from_millis(30);

/// How much later than a lost packet its retransmit lands: QUIC declares the
/// loss 9/8 of a round trip after sending (on a later packet's
/// acknowledgement, which may wait 25 ms), and the copy takes the same trip.
fn retransmit_lateness(rtt: std::time::Duration) -> std::time::Duration {
    rtt * 9 / 8 + std::time::Duration::from_millis(25)
}

/// [`DECODE_WAIT_MARGIN`] inside playout's prebuffer `target`, in 20 ms steps
/// so jitter does not resend the subscription every packet.
fn wait_inside_target(target: std::time::Duration) -> std::time::Duration {
    let wait = target.saturating_sub(DECODE_WAIT_MARGIN);
    let wait = std::time::Duration::from_millis(wait.as_millis() as u64 / 20 * 20);
    wait.clamp(DECODE_WAIT_MIN, DECODE_WAIT_MAX)
}

/// How long the audio decoder waits for a missing packet before rebuilding it.
/// While a retransmit can land within [`DECODE_WAIT_MAX`] (round trips up to
/// about 180 ms), it waits for it: the listener hears the real audio. On
/// longer round trips the wait could only run playout dry, so it ends
/// [`DECODE_WAIT_MARGIN`] inside playout's target.
///
/// WARNING: Regression Zone. Both directions broke on patchbay (2026-12-03):
/// - Waiting 250 ms on a 300 ms round trip ran playout dry on every loss
///   (congested-cellular: about 4.6 s dry per minute; giving up early, 3.1 s).
/// - Giving up early on a 90 ms round trip doubled the dropouts (weak-4g:
///   119 to 295 ms per side). The held-back packets had been keeping
///   playout's target near its 200 ms ceiling, deep enough for the link's
///   200 ms outages; without them it decayed to 60–100 ms between outages.
///
/// - LiquidCodec waits for nothing ([`LIQUID_DECODE_WAIT`]): its next packet
///   rebuilds a lost one exactly, so the trade above is Opus's alone.
///
/// Check: patchbay `weak-4g`, `slow-3g` and `congested-cellular` with
/// `--jitter-ms 0`, several runs before and after (docs/media-adaptation.md
/// items 13 and 15), with `--audio liquid` too. The simulator misses the
/// second effect.
#[derive(Default)]
struct DecodeWait {
    /// Giving up inside the target (the retransmit would land too late).
    early: bool,
}

impl DecodeWait {
    /// The wait for a track of `codec`: [`LIQUID_DECODE_WAIT`] for LiquidCodec;
    /// else [`wait`](Self::wait) for paced playback's `target`, and
    /// [`DECODE_WAIT_MAX`] for device playback (no target).
    fn wait_for(
        &mut self,
        codec: &str,
        target: Option<std::time::Duration>,
        rtt: Option<std::time::Duration>,
    ) -> std::time::Duration {
        match target {
            _ if codec == "liquid" => LIQUID_DECODE_WAIT,
            Some(target) => self.wait(target, rtt),
            None => DECODE_WAIT_MAX,
        }
    }

    /// The wait for playout's `target` on a path whose round trip is `rtt`
    /// (unknown keeps the last choice).
    fn wait(&mut self, target: std::time::Duration, rtt: Option<std::time::Duration>) -> std::time::Duration {
        if let Some(rtt) = rtt {
            let lands = retransmit_lateness(rtt) + RETRANSMIT_SLACK;
            if lands > DECODE_WAIT_MAX {
                self.early = true;
            } else if lands + RETRANSMIT_HYSTERESIS <= DECODE_WAIT_MAX {
                self.early = false;
            }
        }
        if self.early {
            wait_inside_target(target)
        } else {
            DECODE_WAIT_MAX
        }
    }
}

/// The call's audio renditions: the chosen codec first, plus an alternate so
/// each subscriber can pick (and switch mid-call) by what it can decode and
/// what its network affords.
/// Voice-agent PCM stays single, and so does a call that asked for one codec
/// (`alternate` off: music, or one voice quality throughout). Each rendition is a track named by its
/// position and codec (`rendition_name`); one source feeds every encoder,
/// resampled per rendition by moq-audio.
fn call_renditions(
    redundancy: u8,
    codec: AudioCodec,
    sample_rate: u32,
    channels: u32,
    video: bool,
    alternate: bool,
) -> anyhow::Result<Vec<AudioOptions>> {
    let mut renditions = vec![call_options(redundancy, codec, sample_rate, channels, video)?];
    if !alternate {
        return Ok(renditions);
    }
    match codec {
        AudioCodec::Liquid => renditions.push(call_options(
            redundancy,
            AudioCodec::Opus,
            sample_rate,
            channels,
            video,
        )?),
        AudioCodec::Opus if moq_audio::external::liquid_available() => renditions.push(call_options(
            redundancy,
            AudioCodec::Liquid,
            moq_audio::external::liquid::SAMPLE_RATE,
            1,
            video,
        )?),
        _ => {}
    }
    Ok(renditions)
}

/// The track name of the `index`th call rendition: `{index}.{codec}` (`0.opus`, `1.liquid`), and
/// for LiquidCodec the model the shell loaded when it named one (`1.liquid.pack-3`,
/// `crate::audio_rendition::liquid_model`), read now: the encoder opens with the implementation
/// registered now.
///
/// The catalog lists renditions in a map keyed by name, so the publisher's order (its chosen codec
/// first) survives only in the names; a subscriber sorts by name to recover it.
fn rendition_name(index: usize, options: &AudioOptions) -> String {
    if options.codec == AudioCodec::Liquid {
        return crate::audio_rendition::liquid_name(index, crate::liquid::model().as_deref());
    }
    let codec = iroh_live::media::AudioRendition::from_encoding(options.clone()).name;
    format!("{index}.{codec}")
}

fn audio_renditions_of(renditions: Vec<AudioOptions>) -> Vec<iroh_live::media::AudioRendition> {
    renditions
        .into_iter()
        .enumerate()
        .map(|(index, options)| {
            let name = rendition_name(index, &options);
            let encoding =
                iroh_live::media::AudioEncoding::from(options).with_group_span(idfon_media::live::AUDIO_GROUP_SPAN);
            iroh_live::media::AudioRendition::new(name, encoding)
        })
        .collect()
}

/// The Opus rendition's track name, its configured bitrate and its channel count, for audio ABR.
fn opus_abr_target(renditions: &[AudioOptions]) -> Option<(String, u64, u32)> {
    renditions
        .iter()
        .enumerate()
        .find(|(_, o)| o.codec == AudioCodec::Opus)
        .map(|(index, opus)| {
            (
                rendition_name(index, opus),
                opus.bitrate.as_ref().map_or(0, |rate| rate.as_bps()),
                opus.layout.channels(),
            )
        })
}

/// Stored as `usize` so the function pointer survives a static `Mutex`.
type AudioPlaybackFn = unsafe extern "C" fn(*const c_void, *const u8, usize, u32, u32, u64);

/// Optional shell-owned audio playback. When absent, decoded audio goes to the
/// bundled moq playback device; when set, the shell gets interleaved f32 PCM.
// carried-state: scope=process, ends=replaced by the next media_audio_set_playback_cb, by design: a registered callback
static AUDIO_PLAYBACK_CB: Mutex<Option<(usize, AudioPlaybackFn)>> = Mutex::new(None);

/// Register a shell audio renderer before `media_live_subscribe_with_addrs`.
/// One per process: every call's legs play through it, mixed.
///
/// The callback runs on the seam's pacing thread and is handed a borrowed
/// interleaved f32 PCM buffer valid only for the duration of the call; copy
/// before returning. Frames are paced through `seam::PacedPlayback`'s jitter
/// buffer, so `pts_us` is always 0 (in-order playout carries no per-frame
/// clock).
#[ffi_export]
pub fn media_audio_set_playback_cb(
    ctx: *const c_void,
    cb: unsafe extern "C" fn(*const c_void, *const u8, usize, u32, u32, u64),
) -> u8 {
    *AUDIO_PLAYBACK_CB.lock().unwrap() = Some((ctx as usize, cb));
    MIXER.lock().unwrap_or_else(|poison| poison.into_inner()).take();
    0
}

/// Sums the listen legs of every call for the shell callback (crate::mixer).
/// Started by the first leg, dropped once no leg feeds it.
// carried-state: scope=call, ends=release_mixer_if_idle drops it once no leg feeds it;
// media_audio_set_playback_cb drops it
static MIXER: Mutex<Option<crate::mixer::Mixer>> = Mutex::new(None);

/// Remote members a call holds at most: 12 people including this one.
pub(crate) const MAX_REMOTE_MEMBERS: usize = 11;

/// A mixer input for one leg of call `group`, starting the mixer on the shell
/// callback if none runs. The leg is heard only while `audible` (its call's focus).
fn mixer_member(
    ctx: usize,
    cb: AudioPlaybackFn,
    group: u64,
    label: String,
    channels: u32,
    audible: Arc<AtomicBool>,
) -> crate::mixer::MemberInput {
    let mut slot = MIXER.lock().unwrap_or_else(|poison| poison.into_inner());
    let mixer = slot.get_or_insert_with(|| {
        crate::mixer::Mixer::start(Box::new(move |pcm: &[f32], channels: u32| {
            // SAFETY: the shell copies before returning (documented contract); the
            // mixer is dropped before the callback is cleared or replaced.
            unsafe {
                (cb)(
                    ctx as *const c_void,
                    pcm.as_ptr() as *const u8,
                    std::mem::size_of_val(pcm),
                    crate::mixer::RATE,
                    channels,
                    0,
                )
            }
        }))
    });
    mixer.add(group, label, channels, audible)
}

/// Drop the mixer once no leg feeds it.
fn release_mixer_if_idle() {
    let mut slot = MIXER.lock().unwrap_or_else(|poison| poison.into_inner());
    if slot.as_ref().is_some_and(|mixer| mixer.member_count() == 0) {
        slot.take();
    }
}

/// Lock `mutex`, taking the value over from a thread that panicked holding it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

// --- Calls ------------------------------------------------------------------

/// What every per-call entry reports for a handle that names no call.
pub(crate) const STALE_HANDLE: &str = "unknown media call handle (never opened, or closed)";

/// One call's media (see the module docs): what `media_call_open` registers.
pub(crate) struct MediaCall {
    /// The handle the C ABI names it by.
    pub(crate) id: u64,
    /// The app's call id, for tracing only.
    call_id: String,
    /// Set by `media_call_close` before it stops anything: an entry racing it
    /// that installs a publication, leg or video watch afterwards undoes it.
    closed: AtomicBool,
    /// The call's health record was folded at its stop (crate::health): a
    /// leg or video watch that attaches after it starts no second record,
    /// which the next call's hang-up would otherwise ship as its own. A
    /// republish on the handle (stereo, a route change) clears it, and the
    /// record continues.
    record_folded: AtomicBool,
    /// The redundancy mode its live audio track's Opus rendition was built
    /// with ([`opus_redundancy`]): [`REDUNDANCY_NONE`] for a track with no
    /// Opus rendition, [`REDUNDANCY_UNKNOWN`] before the first.
    audio_redundancy: AtomicU8,
    /// Its live audio has a LiquidCodec rendition: set at the publish,
    /// cleared at the stop. LiquidCodec encodes run in the publisher's own
    /// tasks, which name no call, so one counts towards this call's record
    /// only while no other call sends LiquidCodec (`sole_liquid_sender`).
    sends_liquid: AtomicBool,
    /// Offer a second codec beside the chosen one ([`call_renditions`]), so
    /// each listener can move to the one its network and models allow. Off,
    /// the call sends the chosen codec only (`media_live_set_audio_alternate`).
    // carried-state: scope=call, ends=the call's own field: a new call starts with it on
    audio_alternate: AtomicBool,
    state: Mutex<CallState>,
    capture: Arc<Capture>,
    /// The broadcast name, random per call so a path cannot be guessed;
    /// stable for the call so a restart (device switch) republishes at the
    /// same path.
    broadcast_name: String,
    /// What the call's listen legs are doing (`SUB_*`, `media_live_state`).
    sub_state: AtomicU8,
    /// How often the shell came back to the foreground (`media_live_reconnect`):
    /// each shortens a leg's stall window, and skips one retry wait, until
    /// that leg has a frame again ([`LegRetry::kicked`]).
    sub_kick: AtomicU64,
    last_error: Mutex<Option<String>>,
    live_config: Mutex<Option<LiveConfig>>,
    /// The codec the call's invite names (`audio_codec=`): the rendition a
    /// subscriber prefers when the publisher offers several.
    audio_preference: Mutex<Option<String>>,
    /// The codec of the audio track being decoded, for the call's status line.
    incoming_codec: Mutex<Option<String>>,
    /// Members added with `media_live_add_member` (group call, G0). Each
    /// leg anchors its own A/V clock (`LegLink::clock`), not the call's: one
    /// anchor serves one picture.
    // carried-state: scope=call, ends=media_live_remove_member removes one; drain_legs (unsubscribe,
    // media_call_close) clears all
    group_peers: Mutex<HashSet<EndpointId>>,
    /// A room's group call (`media_call_set_room`): it publishes the group
    /// ladder ([`group_video_rungs`]) and watches members as tiles.
    room: AtomicBool,
    /// The tile budget: how many tiles this viewer shows (crate::tiles).
    pub(crate) tiles: crate::tiles::Tiles,
    /// The audio playout clock the call's video presents against (crate::av).
    pub(crate) av: crate::av::Clock,
    /// Times the call's audio playout ran dry outside a declared pause, bumped
    /// by the pacing thread as it happens: the video rung choice drops a climb
    /// on trial when this moves (voice first).
    pub(crate) audio_dry: Arc<AtomicU64>,
    /// How late each peer's video reaches us, and what each viewer reports
    /// of ours (crate::forward).
    pub(crate) forward: crate::forward::Forward,
    /// What the call shows about its quality (crate::call_quality).
    // carried-state: scope=call, ends=the call's own field: a new call starts with nothing to say
    pub(crate) quality: crate::call_quality::State,
    /// What we and each peer draw in the call (crate::ink).
    pub(crate) ink: crate::ink::Ink,
    /// The call's incoming video (crate::video).
    pub(crate) video: crate::video::CallVideo,
    /// The media plane a ringing callee's warm-up dial holds
    /// (`media_live_preconnect`): the plane, and with it the dialed session,
    /// would otherwise shut down as soon as the dial returned. Released when
    /// the call closes.
    warm_plane: Mutex<Option<Arc<MediaPlane>>>,
    /// The peer that warm-up dials: while the call is open, its session with
    /// that peer is in use ([`MediaCall::peers`]), so another call's end
    /// leaves it open.
    // carried-state: scope=call, ends=media_live_preconnect replaces it; dropped with the call
    warm_peer: Mutex<Option<EndpointId>>,
    /// The identity the call runs as: the one the call's contact (or room)
    /// is bound to (`media_call_set_identity`; `default` until set). With
    /// the daemon in this process, its media rides that identity's endpoint.
    /// The bool is set by the first read: a plane was taken for it.
    identity: Mutex<(String, bool)>,
}

/// What a call runs on the media plane, under one lock.
struct CallState {
    publication: Option<Publication>,
    /// A listen leg per remote member, keyed by endpoint id: one in a 1:1
    /// call, one per member in a group call (docs/group-live-chat.md, G0).
    subscribers: HashMap<EndpointId, Subscriber>,
    /// Who may see the publication: the members this call listens to.
    /// Each member publishes and subscribes from one endpoint, so the peers
    /// we subscribe to are the peers that subscribe to us. The node admits
    /// every peer (and, on iOS, rides the identity endpoint whose id is on
    /// every contact card), so without this anyone could read the call
    /// (security review 2026-11-26, C2). A member's subscribe waits until
    /// the set includes it; a removed member loses the path at once. Each
    /// call has its own set, so a member of one call cannot read another.
    audience: n0_watcher::Watchable<BTreeSet<EndpointId>>,
    /// Peers in the audience without a listen leg: the callee that answered
    /// this call's invite, admitted before our leg to its return ticket
    /// exists (`media_live_admit`). Tests admit their in-process listeners
    /// here too.
    admitted: BTreeSet<EndpointId>,
}

/// What a call's send pumps share with the capture pushes: the send switches,
/// the queues and the media clock. Apart from [`MediaCall`] so the encoders'
/// sources, which the call's publication holds, do not hold the call.
struct Capture {
    /// The call has focus (mic and speaker). Unfocused is hold: the call sends
    /// silence and no video, and its legs are silent in the mix. Shared with
    /// the mixer, which reads it per push.
    focused: Arc<AtomicBool>,
    /// The mic send switch (`media_live_set_audio_enabled`).
    audio_enabled: AtomicBool,
    /// How loud the mic is, and as of when, for speaking indicators
    /// ([`Capture::mic_level`]).
    mic_level: Mutex<Option<(f32, std::time::Instant)>>,
    /// The camera send switch (`media_live_set_video_enabled`).
    video_enabled: AtomicBool,
    /// Interleaved channel count the publisher was started with. Shell pushes
    /// must match it: the encoder's PCM layout is fixed when the track is created.
    push_channels: AtomicU32,
    queue_rate: AtomicUsize,
    /// Largest single capture push seen since the publish, so the trim
    /// target fits the device. Starts over with each publish and at the
    /// stop: a device that pushed in large bursts (a route's buffer size)
    /// must not keep a later device's queue, and its latency, that deep.
    max_burst: AtomicUsize,
    audio_queue: Mutex<Option<Arc<Mutex<VecDeque<f32>>>>>,
    /// The newest pushed camera frame, waiting for the encoder.
    video_queue: Mutex<Option<PushedFrame>>,
    /// Told when a frame is parked in `video_queue`.
    video_parked: tokio::sync::watch::Sender<()>,
    /// Shared monotonic origin for the call's audio and video track timestamps.
    epoch: Mutex<Option<std::time::Instant>>,
    video_pts: Mutex<VideoPtsClock>,
    /// Samples the send pump padded (capture behind) or the push trimmed
    /// (capture ahead) since the publish.
    underruns: AtomicU64,
    overflows: AtomicU64,
    /// Whether an encoder wants camera frames now: someone watches one of
    /// the call's video rungs (a rung nobody watches is not encoded). `None`
    /// without a video publication.
    demand: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    /// When the camera was last wanted: watched, or switched on. The camera
    /// may stop [`CAMERA_IDLE`] after it (`media_video_camera_wanted`).
    wanted_at: Mutex<Option<std::time::Instant>>,
    /// A room's upload guard holds our video back (crate::video_rate): the
    /// camera stays on, no frame reaches the encoder, and the camera track
    /// says `paused`.
    held: AtomicBool,
    /// Every encoder of our video failed, and it is not set again yet
    /// (crate::video_rate): the camera track says `paused` too.
    video_failed: AtomicBool,
}

/// How long a camera that is on but that nobody watches keeps running
/// before `media_video_camera_wanted` lets the app stop it: a room open all
/// day must not capture for nobody (idfon-home docs/group-video-tiles.md
/// §5.5). A new watcher then waits for the camera to start (~0.5 s).
const CAMERA_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// A mic level older than this says nothing: the mic stopped pushing (a route
/// change), or the call was muted meanwhile.
const MIC_LEVEL_FRESH: std::time::Duration = std::time::Duration::from_millis(300);

impl Capture {
    fn new() -> Self {
        Self {
            focused: Arc::new(AtomicBool::new(true)),
            audio_enabled: AtomicBool::new(true),
            mic_level: Mutex::new(None),
            video_enabled: AtomicBool::new(false),
            push_channels: AtomicU32::new(1),
            queue_rate: AtomicUsize::new(48_000),
            max_burst: AtomicUsize::new(0),
            audio_queue: Mutex::new(None),
            video_queue: Mutex::new(None),
            video_parked: tokio::sync::watch::Sender::new(()),
            epoch: Mutex::new(None),
            video_pts: Mutex::new(VideoPtsClock::default()),
            underruns: AtomicU64::new(0),
            overflows: AtomicU64::new(0),
            demand: Mutex::new(None),
            wanted_at: Mutex::new(None),
            held: AtomicBool::new(false),
            video_failed: AtomicBool::new(false),
        }
    }

    /// Someone watches one of the call's video rungs now.
    fn watched(&self) -> bool {
        lock(&self.demand).as_ref().is_some_and(|demand| *demand.borrow())
    }

    /// The camera should run for this call: it sends video, and someone
    /// watches it now or did within [`CAMERA_IDLE`] (or it was switched on
    /// that recently).
    fn camera_wanted(&self, now: std::time::Instant) -> bool {
        if !self.sending_video() {
            return false;
        }
        let mut wanted_at = lock(&self.wanted_at);
        if self.watched() {
            *wanted_at = Some(now);
            return true;
        }
        wanted_at.is_some_and(|at| now.saturating_duration_since(at) < CAMERA_IDLE)
    }

    /// The camera was switched on: it counts as wanted from now.
    fn camera_switched_on(&self) {
        *lock(&self.wanted_at) = Some(std::time::Instant::now());
    }

    /// The mic reaches the wire: focused, and not muted.
    fn sending_audio(&self) -> bool {
        self.focused.load(Ordering::Relaxed) && self.audio_enabled.load(Ordering::Relaxed)
    }

    /// Take the mic's level from one push.
    fn hear_mic(&self, input: &[f32], channels: u32, now: std::time::Instant) {
        let before = self.mic_level(now);
        let level = crate::mixer::smoothed_level(before, input, channels as usize);
        *lock(&self.mic_level) = Some((if level.is_finite() { level } else { 0.0 }, now));
    }

    /// How loud what the mic sends is (smoothed RMS, 0..1): 0 while muted or
    /// on hold, so an indicator never shows a voice nobody hears.
    fn mic_level(&self, now: std::time::Instant) -> f32 {
        if !self.sending_audio() {
            return 0.0;
        }
        match *lock(&self.mic_level) {
            Some((level, at)) if now.saturating_duration_since(at) < MIC_LEVEL_FRESH => level,
            _ => 0.0,
        }
    }

    /// The camera reaches the wire: focused, and on.
    fn sending_video(&self) -> bool {
        self.focused.load(Ordering::Relaxed) && self.video_enabled.load(Ordering::Relaxed)
    }

    /// The upload guard holds our video back (or lets it go again).
    fn hold_video(&self, held: bool) {
        if self.held.swap(held, Ordering::Relaxed) != held && held {
            self.discard_parked_frame();
        }
    }

    /// Our video is on but not going out: held back, or its encoders failed.
    fn video_paused(&self) -> bool {
        self.held.load(Ordering::Relaxed) || self.video_failed.load(Ordering::Relaxed)
    }

    fn audio_queue(&self) -> Arc<Mutex<VecDeque<f32>>> {
        lock(&self.audio_queue)
            .get_or_insert_with(|| Arc::new(Mutex::new(VecDeque::with_capacity(AUDIO_CAPACITY))))
            .clone()
    }

    /// The mic pushes `channels` at `sample_rate` from now on, into an empty queue.
    fn set_push_layout(&self, sample_rate: u32, channels: u32) {
        self.push_channels.store(channels, Ordering::Relaxed);
        self.queue_rate.store(sample_rate as usize, Ordering::Relaxed);
        self.max_burst.store(0, Ordering::Relaxed);
        *lock(&self.audio_queue) = None;
    }

    fn epoch(&self) -> Option<std::time::Instant> {
        *lock(&self.epoch)
    }

    /// Drop the frame parked while the camera was sending: sending again would
    /// otherwise encode it with a timestamp behind everything already sent.
    fn discard_parked_frame(&self) {
        *lock(&self.video_queue) = None;
    }

    /// Queue one capture push (interleaved, already checked against the
    /// publisher's channel count).
    fn push_audio(&self, input: &[f32]) {
        let samples = input.len();
        let rate = self.queue_rate.load(Ordering::Relaxed);
        let queue = self.audio_queue();
        let Ok(mut q) = queue.lock() else {
            return;
        };
        q.extend(input.iter().copied());
        // Trim here, on the capture callback: this runs in real time even when
        // the encoder pump is starved by network backpressure, so backlog
        // cannot ratchet up to the queue capacity while the pump is blocked.
        // (Queue depth IS latency: capture pushes at the selected sample rate.)
        let burst = self.max_burst.fetch_max(samples, Ordering::Relaxed).max(samples);
        let target = (burst * 2).max(rate * 40 / 1_000);
        let excess = q.len().saturating_sub(target);
        // Trim whole frames only: one stray sample dropped from an interleaved
        // stream swaps the channels of every later sample on stereo.
        let channels = self.push_channels.load(Ordering::Relaxed).max(1) as usize;
        let excess = excess - excess % channels;
        if excess > 0 {
            self.overflows.fetch_add(excess as u64, Ordering::Relaxed);
            AUDIO_MIC_TRIMS.fetch_add(1, Ordering::Relaxed);
            let per_s = (rate * channels).max(1);
            AUDIO_MIC_TRIM_US.fetch_add((excess * 1_000_000 / per_s) as u64, Ordering::Relaxed);
            q.drain(..excess);
        }
    }

    /// Park one camera frame for the encoder, its capture pts mapped onto the
    /// call's media timeline ([`VideoPtsClock`]).
    fn park_frame(&self, width: u32, height: u32, pixels: Pixels, pts_ms: u64, source: u32, now: std::time::Instant) {
        let pts_us = self.epoch().map_or_else(
            || pts_ms.saturating_mul(1_000),
            |epoch| lock(&self.video_pts).map(source, pts_ms, epoch, now),
        );
        *lock(&self.video_queue) = Some((width, height, pixels, pts_us));
        self.video_parked.send_replace(());
    }
}

impl MediaCall {
    fn new(id: u64, call_id: &str) -> Self {
        Self {
            id,
            call_id: call_id.to_string(),
            closed: AtomicBool::new(false),
            record_folded: AtomicBool::new(false),
            audio_redundancy: AtomicU8::new(REDUNDANCY_UNKNOWN),
            sends_liquid: AtomicBool::new(false),
            audio_alternate: AtomicBool::new(true),
            state: Mutex::new(CallState {
                publication: None,
                subscribers: HashMap::new(),
                audience: n0_watcher::Watchable::new(BTreeSet::new()),
                admitted: BTreeSet::new(),
            }),
            capture: Arc::new(Capture::new()),
            broadcast_name: format!("idfon-live-{:016x}", rand::random::<u64>()),
            sub_state: AtomicU8::new(SUB_IDLE),
            sub_kick: AtomicU64::new(0),
            last_error: Mutex::new(None),
            live_config: Mutex::new(None),
            audio_preference: Mutex::new(None),
            incoming_codec: Mutex::new(None),
            group_peers: Mutex::new(HashSet::new()),
            room: AtomicBool::new(false),
            tiles: crate::tiles::Tiles::new(),
            av: crate::av::Clock::new(),
            audio_dry: Arc::new(AtomicU64::new(0)),
            forward: crate::forward::Forward::default(),
            quality: crate::call_quality::State::default(),
            ink: crate::ink::Ink::default(),
            video: crate::video::CallVideo::new(),
            warm_plane: Mutex::new(None),
            warm_peer: Mutex::new(None),
            identity: Mutex::new((DEFAULT_IDENTITY.to_owned(), false)),
        }
    }

    /// The identity the call runs as (see [`MediaCall::identity`]). Every
    /// read takes a media plane for it, so the first one fixes it: a later
    /// `media_call_set_identity` fails rather than leave a dial or a ticket
    /// on the other identity's endpoint.
    pub(crate) fn identity(&self) -> String {
        let mut identity = lock(&self.identity);
        identity.1 = true;
        identity.0.clone()
    }

    fn state(&self) -> MutexGuard<'_, CallState> {
        lock(&self.state)
    }

    /// The identity the call runs as, read without fixing it (for a close).
    fn identity_name(&self) -> String {
        lock(&self.identity).0.clone()
    }

    /// The peers whose media sessions the call uses on its plane: its legs,
    /// its audience (the members admitted before a leg exists too), its group
    /// members, the members it watches, and its warm-up dial's peer.
    pub(crate) fn peers(&self) -> BTreeSet<EndpointId> {
        let mut peers = {
            let state = self.state();
            let mut peers = state.audience.get();
            peers.extend(state.subscribers.keys().copied());
            peers.extend(state.admitted.iter().copied());
            peers
        };
        peers.extend(lock(&self.group_peers).iter().copied());
        peers.extend(self.video.member_watches().iter().map(|watch| watch.peer));
        peers.extend(*lock(&self.warm_peer));
        peers
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Marks the call's health record folded (its stop); whether it was
    /// already.
    pub(crate) fn fold_record(&self) -> bool {
        self.record_folded.swap(true, Ordering::Relaxed)
    }

    /// Whether the call's health record was folded at its stop.
    pub(crate) fn record_folded(&self) -> bool {
        self.record_folded.load(Ordering::Relaxed)
    }

    /// What its live audio track's Opus rendition was built with: `None`
    /// before any track, `Some(None)` for a track without Opus.
    fn applied_redundancy(&self) -> Option<Option<u8>> {
        match self.audio_redundancy.load(Ordering::Relaxed) {
            REDUNDANCY_UNKNOWN => None,
            REDUNDANCY_NONE => Some(None),
            mode => Some(Some(mode)),
        }
    }

    fn set_applied_redundancy(&self, mode: Option<u8>) {
        self.audio_redundancy
            .store(mode.unwrap_or(REDUNDANCY_NONE), Ordering::Relaxed);
    }

    /// The call published again: its record may resume. Whether it was
    /// folded.
    pub(crate) fn unfold_record(&self) -> bool {
        self.record_folded.swap(false, Ordering::Relaxed)
    }

    fn focused(&self) -> bool {
        self.capture.focused.load(Ordering::Relaxed)
    }

    /// Sets the audience to the members this call listens to, plus the peers
    /// it admitted (`CallState::admitted`).
    fn sync_audience(&self, state: &CallState) {
        let mut members: BTreeSet<EndpointId> = state.subscribers.keys().copied().collect();
        members.extend(state.admitted.iter());
        let _ = state.audience.set(members);
    }

    fn set_error(&self, error: Option<String>) {
        *lock(&self.last_error) = error;
    }

    fn set_sub_state(&self, state: u8) {
        let previous = self.sub_state.swap(state, Ordering::Relaxed);
        if previous != state {
            tracing::info!(target: "quality", call = self.id, from = previous, to = state, "subscribe state");
            eprintln!("[media] call {} subscribe state {previous} -> {state}", self.id);
        }
    }

    pub(crate) fn is_group_peer(&self, peer: &EndpointId) -> bool {
        lock(&self.group_peers).contains(peer)
    }

    /// Whether this is a room's group call (`media_call_set_room`).
    pub(crate) fn is_room(&self) -> bool {
        self.room.load(Ordering::Relaxed)
    }

    /// `peer`'s listen leg, if the call plays them.
    pub(crate) fn leg(&self, peer: &EndpointId) -> Option<Arc<LegLink>> {
        self.state().subscribers.get(peer).map(|leg| leg.link.clone())
    }

    /// Every listen leg's link, by peer.
    pub(crate) fn legs(&self) -> Vec<(EndpointId, Arc<LegLink>)> {
        self.state()
            .subscribers
            .iter()
            .map(|(peer, leg)| (*peer, leg.link.clone()))
            .collect()
    }

    /// The room's upload guard holds our video back, or lets it go
    /// (crate::video_rate).
    pub(crate) fn hold_video(&self, held: bool) {
        self.capture.hold_video(held);
    }

    /// What our camera is, for the camera track (crate::camera).
    pub(crate) fn camera_state(&self) -> crate::camera::Camera {
        match (self.capture.sending_video(), self.capture.video_paused()) {
            (true, false) => crate::camera::Camera::On,
            (true, true) => crate::camera::Camera::Paused,
            (false, _) => crate::camera::Camera::Off,
        }
    }
}

/// Tests read a call from an in-process listener node that the call never
/// subscribes back to, so they admit it (`tests::remote_listener`), and take
/// it out again to check that a removed member loses the publication.
#[cfg(test)]
fn admit_test_listener(call: &MediaCall, id: EndpointId, admit: bool) {
    let mut state = call.state();
    if admit {
        state.admitted.insert(id);
    } else {
        state.admitted.remove(&id);
    }
    call.sync_audience(&state);
}

/// Every open call by handle; handles grow, so the last is the newest.
// carried-state: scope=call, ends=media_call_close removes it, then stops its publication, legs and video
static CALLS: Mutex<BTreeMap<u64, Arc<MediaCall>>> = Mutex::new(BTreeMap::new());
// carried-state: scope=process, ends=process exit; handles only grow so a stale one names no call
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

fn calls() -> MutexGuard<'static, BTreeMap<u64, Arc<MediaCall>>> {
    lock(&CALLS)
}

/// A call's received codecs, audio then video; `None` for a track not yet
/// decoded.
pub(crate) type Codecs = (Option<String>, Option<String>);

/// The codecs `call` is receiving, for the call record's tags.
pub(crate) fn incoming_codecs(call: &MediaCall) -> Codecs {
    let audio = lock(&call.incoming_codec).clone();
    (audio, crate::video::incoming_codec(&call.video))
}

/// The open call `handle` names.
pub(crate) fn lookup(handle: u64) -> Option<Arc<MediaCall>> {
    calls().get(&handle).cloned()
}

fn every_call() -> Vec<Arc<MediaCall>> {
    calls().values().cloned().collect()
}

/// The one open call that sends LiquidCodec, if exactly one does
/// ([`MediaCall::sends_liquid`]).
pub(crate) fn sole_liquid_sender() -> Option<u64> {
    let calls = calls();
    let mut senders = calls.values().filter(|call| call.sends_liquid.load(Ordering::Relaxed));
    let first = senders.next()?.id;
    senders.next().is_none().then_some(first)
}

/// Open a call's media handle: an empty call (no network yet), focused.
/// `call_id` (the app's call id) is for tracing only. Returns the handle every
/// per-call entry takes; never 0. Close it with `media_call_close`.
#[ffi_export]
pub fn media_call_open(call_id: char_p::Ref<'_>) -> u64 {
    let id = NEXT_CALL.fetch_add(1, Ordering::Relaxed);
    let call = Arc::new(MediaCall::new(id, call_id.to_str()));
    tracing::info!(target: "idfon.media", call = id, call_id = %call.call_id, "media call opened");
    calls().insert(id, call);
    id
}

/// The daemon's named identity, the one a call runs as until the shell
/// says otherwise.
const DEFAULT_IDENTITY: &str = "default";

/// Set the identity `call` runs as: the one its contact (`peer.list`'s
/// `identity`) or room is bound to. With the daemon in this process (iOS),
/// the call's media then rides that identity's endpoint, so a contact of the
/// anonymous identity never sees the named identity's endpoint in a ticket
/// or on a connection. Set it right after `media_call_open`, before the call
/// publishes, preconnects or subscribes. Returns 0, 1 for an unknown call or
/// an empty identity, or 2 once anything took a media plane for the call.
#[ffi_export]
pub fn media_call_set_identity(call: u64, identity: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let identity = identity.to_str().trim();
    if identity.is_empty() {
        return 1;
    }
    {
        // Under the lock `MediaCall::identity` reads and fixes it under, so
        // a preconnect task starting now either sees this or refuses it.
        let mut current = lock(&call.identity);
        if current.1 {
            return 2;
        }
        current.0 = identity.to_owned();
    }
    tracing::info!(target: "idfon.media", call = call.id, identity, "media call identity");
    0
}

/// Close a call: stop its publication, listen legs and incoming video, and
/// drop the handle. The media plane shuts down once no call uses it; while
/// another call keeps it up, each peer this call used gets its media session
/// closed unless an open call still uses that peer
/// ([`close_unused_sessions`]). Idempotent; a stale handle is a no-op.
#[ffi_export]
pub fn media_call_close(call: u64) {
    let Some(call) = forget_call(&mut calls(), call) else {
        return;
    };
    call.closed.store(true, Ordering::Relaxed);
    // Read before the teardown below forgets the legs and members.
    let peers = call.peers();
    let identity = call.identity_name();
    crate::video::stop_all(&call);
    stop_live(&call);
    unsubscribe(&call);
    lock(&call.warm_plane).take();
    if let Some(plane) = live_plane(&identity) {
        close_unused_sessions(&plane, &identity, &peers, call.id, "its call ended");
    }
    tracing::info!(target: "idfon.media", call = call.id, call_id = %call.call_id, "media call closed");
}

/// Take call `handle` out of `calls`. Once none is left, the redundancy
/// override goes back to automatic, under the calls' lock: a call that
/// opens next (and the override its shell sets for it) comes after.
fn forget_call(calls: &mut BTreeMap<u64, Arc<MediaCall>>, handle: u64) -> Option<Arc<MediaCall>> {
    let call = calls.remove(&handle)?;
    if calls.is_empty() && REDUNDANCY.swap(redundancy::AUTO, Ordering::Relaxed) != redundancy::AUTO {
        tracing::info!(target: "idfon.media", call = call.id, "last call closed: audio redundancy back to auto");
    }
    Some(call)
}

/// Give a call focus (1) or take it away (0). An unfocused call is on hold:
/// it keeps its publication and its listen legs, sends silence and no video
/// (as a mute and camera-off do, so the far side sees what it sees for a
/// mute), and its legs are silent in the mix. The mic and camera pushes reach
/// only focused calls. Several calls may be focused; at most one is the
/// app's policy. Returns 0, or 1 for an unknown call.
#[ffi_export]
pub fn media_call_set_focus(call: u64, focused: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let focused = focused != 0;
    if call.capture.focused.swap(focused, Ordering::Relaxed) != focused {
        if !focused {
            call.capture.discard_parked_frame();
        }
        tracing::info!(target: "idfon.media", call = call.id, focused, "media call focus");
    }
    0
}

/// Mark `call` as a room's group call (1) or not (0). Set it right after
/// `media_call_open`, before the call publishes: a room publishes the group
/// ladder (the tile level and a focus level, `group_video_rungs`), joins
/// with its camera off (`media_live_set_video_enabled` turns it on), and
/// watches members as tiles (`media_video_watch`). Returns 0, or 1 for an
/// unknown call.
#[ffi_export]
pub fn media_call_set_room(call: u64, room: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    call.room.store(room != 0, Ordering::Relaxed);
    0
}

/// Whether the camera should run: 1 while a 1:1 call sends video, or a
/// room's call sends video that someone watches, or watched (or switched it
/// on) within the last minute; 0 otherwise. A room's camera can stay on all
/// day while nobody shows it:
/// the app polls this with the levels and stops the camera at 0 (the call's
/// camera state stays on), starting it again at 1, which a new watcher
/// waits about half a second for. Cheap.
#[ffi_export]
pub fn media_video_camera_wanted() -> u8 {
    let now = std::time::Instant::now();
    u8::from(every_call().iter().any(|call| {
        if call.is_room() {
            call.capture.camera_wanted(now)
        } else {
            call.capture.sending_video()
        }
    }))
}

/// Ask for the remote switches now (`idfon_core::switches`), unless the last
/// answer is under an hour old. The app calls it when a room screen opens, so
/// a publish with video soon after does not wait for the HEVC switch, and
/// when it comes to the front, for relays added meanwhile. Cheap; returns at
/// once.
#[ffi_export]
pub fn media_switches_refresh() {
    idfon_core::switches::refresh(&crate::util::TOKIO_EXECUTOR);
}

// --- The media plane --------------------------------------------------------

/// The media plane the calls of one identity share: one endpoint and node,
/// so a peer's publish and subscribe ride one session, and on iOS one set of
/// side-channel mounts on that identity's endpoint. Held by each
/// publication, listen leg and video watch (`Arc`); the last one to end
/// shuts it down.
pub(crate) struct MediaPlane {
    pub(crate) endpoint: Endpoint,
    pub(crate) node: Node,
    /// `None` for a test listener, which accepts nothing.
    accept: Option<SessionAccept>,
}

impl Drop for MediaPlane {
    fn drop(&mut self) {
        match self.accept.take() {
            Some(SessionAccept::Owned(router)) => {
                tracing::info!(target: "idfon.media", "media plane shut down");
                // Shutting the router down closes the endpoint; it is async,
                // and the last holder may be on a runtime thread.
                crate::util::TOKIO_EXECUTOR.spawn(async move {
                    let _ = router.shutdown().await;
                });
            }
            Some(SessionAccept::Shared(guards)) => {
                tracing::info!(target: "idfon.media", "media plane unmounted");
                drop(guards);
            }
            None => {}
        }
    }
}

/// How the media plane receives connections.
enum SessionAccept {
    /// Its own endpoint and router (no daemon in this process). Shutting the
    /// router down closes that endpoint.
    Owned(Router),
    /// Side channels on the in-process daemon's identity endpoint. Dropping
    /// the guards unmounts the plane; the endpoint stays the daemon's.
    Shared(Vec<idfon_core::transport::SideChannelGuard>),
}

/// Mounts `node`, and with `health` the health protocol, on `transport`'s
/// endpoint as side channels, forwarding each connection to its handler.
fn mount_on_identity(
    transport: &idfon_core::transport::IrohTransport,
    node: &Node,
    health: bool,
) -> Vec<idfon_core::transport::SideChannelGuard> {
    use idfon_core::strangers::Reach;
    use iroh::protocol::ProtocolHandler;
    // moq-lite-07, and moq-lite-06, which builds before 0.20 dial with (docs/forks.md).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<iroh::endpoint::Connection>(8);
    let mut guards: Vec<_> = iroh_live::node::ACCEPTED_ALPNS
        .iter()
        .map(|alpn| transport.add_side_channel(alpn, tx.clone()))
        .collect();
    let node = node.clone();
    tokio::spawn(async move {
        while let Some(connection) = rx.recv().await {
            let node = node.clone();
            tokio::spawn(async move {
                let _ = node.accept(connection).await;
            });
        }
    });
    if !health {
        return guards;
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel::<iroh::endpoint::Connection>(8);
    guards.push(transport.add_limited_side_channel(crate::health::HEALTH_ALPN, tx, Reach::Small));
    tokio::spawn(async move {
        while let Some(connection) = rx.recv().await {
            tokio::spawn(async move {
                let _ = crate::health::HealthProtocol.accept(connection).await;
            });
        }
    });
    guards
}

/// The call's published broadcast and the ticket that names it.
struct Publication {
    /// Taken only by `drop`, which closes it inside the runtime.
    broadcast: Option<LocalBroadcast>,
    /// Publishes the call's forward-delay reports (crate::forward).
    reporter: tokio::task::JoinHandle<()>,
    /// Publishes our marks (crate::ink).
    ink: tokio::task::JoinHandle<()>,
    /// Publishes what our camera is (crate::camera).
    camera: tokio::task::JoinHandle<()>,
    ticket: String,
    /// The plane it is published on, kept up while the call publishes.
    plane: Arc<MediaPlane>,
}

impl Publication {
    fn broadcast(&self) -> &LocalBroadcast {
        self.broadcast.as_ref().expect("taken only on drop")
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.reporter.abort();
        self.ink.abort();
        self.camera.abort();
        if let Some(broadcast) = self.broadcast.take() {
            // Closing (and dropping) a broadcast spawns its teardown, which
            // needs a Tokio context; the shells call in from bare threads.
            let _runtime = crate::util::TOKIO_EXECUTOR.enter();
            broadcast.close();
            drop(broadcast);
        }
    }
}

/// Call `call`'s node, published broadcast and members, cloned out of the
/// lock, for crate::abr. `None` without that call or before it publishes.
pub(crate) fn call_publication(call: u64) -> Option<(Node, LocalBroadcast, BTreeSet<EndpointId>)> {
    let call = lookup(call)?;
    let state = call.state();
    let publication = state.publication.as_ref()?;
    Some((
        publication.plane.node.clone(),
        publication.broadcast().clone(),
        state.audience.get(),
    ))
}

/// Whether every encoder of call `call`'s video failed, for its camera track.
pub(crate) fn note_video_failed(call: u64, failed: bool) {
    if let Some(call) = lookup(call) {
        call.capture.video_failed.store(failed, Ordering::Relaxed);
    }
}

/// Sets the video of call `call`'s publication again, from the same camera
/// queue and in the same tracks, after its encoders failed (crate::video_rate).
pub(crate) fn set_video_again(call: u64, encoding: VideoEncoding) -> anyhow::Result<()> {
    let call = lookup(call).ok_or_else(|| anyhow::anyhow!("the call is closed"))?;
    // Under the lock, so a call that stops publishing meanwhile either closes
    // what this set, or has it refused.
    let state = call.state();
    let publication = state.publication.as_ref();
    let publication = publication.ok_or_else(|| anyhow::anyhow!("nothing is published"))?;
    let source = shell_video_source(call.capture.clone());
    Ok(publication.broadcast().set_video(source, encoding)?)
}

/// Each identity's plane, alive while anything holds it. Calls of one
/// identity share a plane; two identities never do, so a contact of one
/// never reaches the other's endpoint through a call.
// carried-state: scope=call, ends=MediaPlane::drop when its last holder ends;
// plane() replaces the dead Weak (entry never removed)
static PLANES: Mutex<BTreeMap<String, Weak<MediaPlane>>> = Mutex::new(BTreeMap::new());
/// Serializes building a plane: two would mount the same ALPNs twice on the
/// identity endpoint.
// carried-state: scope=process, ends=holds no data: a lock only, released when plane() returns
static PLANE_INIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether any media plane is up.
#[cfg(test)]
fn plane_live() -> bool {
    lock(&PLANES).values().any(|plane| plane.upgrade().is_some())
}

fn live_plane(identity: &str) -> Option<Arc<MediaPlane>> {
    lock(&PLANES).get(identity).and_then(Weak::upgrade)
}

/// The peers the open calls of `identity` use on its plane
/// ([`MediaCall::peers`]).
fn peers_in_use(identity: &str) -> BTreeSet<EndpointId> {
    every_call()
        .iter()
        .filter(|call| call.identity_name() == identity)
        .flat_map(|call| call.peers())
        .collect()
}

/// Close `plane`'s sessions with each of `peers` that no open call of
/// `identity` uses. A plane outlives a call while another call holds it (a
/// room open all day, a held call, a warm-up dial still out), and its node
/// hands an existing session to the next dial as it is
/// (`iroh_live::Node::connect`): without this, the next call with the same
/// peer inherited the session an earlier call ended with, its path state and
/// packet counts included, or a dead one it had to stall on twice to leave.
/// Closing both ways is safe: a session is a peer's for all of this
/// identity's calls, so one no open call uses carries nothing anyone hears.
/// `call` and `why` are for the log.
fn close_unused_sessions(plane: &MediaPlane, identity: &str, peers: &BTreeSet<EndpointId>, call: u64, why: &str) {
    use iroh::Watcher;
    if peers.is_empty() {
        return;
    }
    let in_use = peers_in_use(identity);
    let unused: Vec<iroh_live::Session> = plane
        .node
        .sessions()
        .get()
        .into_iter()
        .filter(|session| peers.contains(&session.peer()) && !in_use.contains(&session.peer()))
        .filter(|session| session.connection().close_reason().is_none())
        .collect();
    if unused.is_empty() {
        return;
    }
    // Closing a connection may need a Tokio context; the shells call in from bare threads.
    let _runtime = crate::util::TOKIO_EXECUTOR.enter();
    for session in unused {
        tracing::info!(
            target: "idfon.media",
            call,
            peer = %session.peer().fmt_short(),
            "closing the peer's media session: {why}, and no open call uses the peer"
        );
        session.close(moq_net::SessionError::Cancel.into());
        session.connection().close(0u32.into(), b"no call uses this session");
    }
}

/// Before a call dials `peer` on `plane`: close a session with it that has
/// no open path left, so the dial makes a new one. `Node::connect` skips a
/// closed or closing session but hands back one with no path as it is, and a
/// leg's first attempt then waits out two stalls before it redials. Dead
/// means what [`link_dead`] means (a closed connection, or no open path),
/// never the path selection. Whoever else used it has no audio over it
/// either. `call` is for the log.
fn drop_dead_session(plane: &MediaPlane, peer: EndpointId, call: u64) {
    close_sessions(plane, peer, call, "no open path", link_dead);
}

/// Closes the open sessions with `peer` whose connection is `unfit`, so the
/// next dial makes a new one. `call` and `why` are for the log.
fn close_sessions(
    plane: &MediaPlane,
    peer: EndpointId,
    call: u64,
    why: &'static str,
    unfit: impl Fn(&iroh::endpoint::Connection) -> bool,
) {
    use iroh::Watcher;
    let sessions = plane.node.sessions().get().into_iter();
    for session in sessions.filter(|session| session.peer() == peer) {
        if session.connection().close_reason().is_some() || !unfit(session.connection()) {
            continue;
        }
        tracing::info!(
            target: "idfon.media",
            call,
            peer = %peer.fmt_short(),
            "closing a session to the peer so the dial makes a new one: {why}"
        );
        session.close(moq_net::SessionError::Cancel.into());
        session.connection().close(0u32.into(), why.as_bytes());
    }
}

/// `identity`'s media plane, building it if nothing holds one. Runs on the
/// shared executor's runtime (the node's tasks live there).
pub(crate) async fn plane(identity: &str) -> anyhow::Result<Arc<MediaPlane>> {
    if let Some(plane) = live_plane(identity) {
        return Ok(plane);
    }
    let _building = PLANE_INIT.lock().await;
    if let Some(plane) = live_plane(identity) {
        return Ok(plane);
    }
    apply_media_paths();
    // One endpoint per identity: with the daemon in this process (iOS),
    // calls ride the endpoint of the identity the call runs as, which the
    // relay admits; otherwise (the mac app, whose daemon is a child process)
    // the plane binds its own.
    let plane = match idfon_daemon::in_process_transport(identity) {
        Some(transport) => {
            let endpoint = transport.endpoint().clone();
            let node = Node::new(endpoint.clone(), LiveLayout::default().config());
            // The health probe answers anyone with this process's readings:
            // on two endpoints at once, matching readings would tie them
            // together. Only the named identity's calls get it.
            let guards = mount_on_identity(&transport, &node, identity == DEFAULT_IDENTITY);
            MediaPlane {
                endpoint,
                node,
                accept: Some(SessionAccept::Shared(guards)),
            }
        }
        None => {
            let endpoint = bind_call_endpoint().await?;
            let node = Node::new(endpoint.clone(), LiveLayout::default().config());
            // Accept side: MoQ for the peers' subscriptions plus the health
            // ALPN (docs/media-adaptation.md §B2.2), on the plane's own endpoint.
            let router = crate::health::serve(node.mount(Router::builder(endpoint.clone()))).spawn();
            MediaPlane {
                endpoint,
                node,
                accept: Some(SessionAccept::Owned(router)),
            }
        }
    };
    tracing::info!(target: "idfon.media", id = %plane.endpoint.id().fmt_short(), identity, "media plane started");
    let plane = Arc::new(plane);
    let mut planes = lock(&PLANES);
    planes.retain(|_, plane| plane.strong_count() > 0);
    planes.insert(identity.to_owned(), Arc::downgrade(&plane));
    Ok(plane)
}

/// Applies the call-media path policy (`relay.media`, idfon-home
/// `docs/stream-affinity.md` §4) to the MoQ transports created from now on:
/// under `direct-only`, media groups ride direct paths only.
fn apply_media_paths() {
    let paths = match idfon_core::relay::resolve().media() {
        idfon_core::relay::MediaPolicy::Any => moq_transport_iroh::StreamPaths::Any,
        idfon_core::relay::MediaPolicy::DirectOnly => moq_transport_iroh::StreamPaths::DirectOnly,
    };
    moq_transport_iroh::set_default_stream_paths(paths);
}

/// The call endpoint: idfon's relay selection (docs/relay-config.md) with
/// CUBIC, as the identity endpoint uses (`idfon_core::transport`, which says
/// why not iroh-live's BBR3).
async fn bind_call_endpoint() -> anyhow::Result<Endpoint> {
    Ok(idfon_core::relay::endpoint_builder()?
        .transport_config(iroh_live::Congestion::Cubic.transport_config())
        .bind()
        .await?)
}

/// One listen leg: the thread that subscribes, decodes and plays one remote member.
struct Subscriber {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Whether the member answers (`media_live_take_lost_members`).
    link: Arc<LegLink>,
}

/// A group member counts as lost once its leg has been down this long.
///
/// Room refreshes come every 2 min, so in a room whose members play each
/// other, this is how a dead phone leaves (idfon-home #128): the app reports
/// it with `room.call.peer_lost`, and a member that was only unreachable for
/// a moment answers the daemon's probe and comes back. A handover recovers
/// in well under this; a leg that never came up (a member already gone when
/// added) counts from its start.
const LEG_LOST_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether one leg's member answers: down since a monotonic time (ms since
/// [`mono_ms`]'s epoch, 0 while up), and whether that down spell was reported.
pub(crate) struct LegLink {
    /// The member's broadcast ticket, as the room roster carries it.
    pub(crate) ticket: String,
    down_since_ms: AtomicU64,
    reported: AtomicBool,
    /// A group member's own audio playout clock, which a watch of their
    /// video presents against (crate::av). A 1:1 leg anchors the call's.
    pub(crate) clock: Arc<crate::av::Clock>,
    /// Times a group member's playout ran dry outside a declared pause: one
    /// member's bad uplink pauses only that member's tile, while every
    /// member running dry at once is this viewer's downlink (crate::tiles).
    /// A 1:1 leg counts into the call's `audio_dry`.
    pub(crate) audio_dry: Arc<AtomicU64>,
    /// The member is in a declared pause: they stopped talking (or muted),
    /// and send no audio until they speak.
    pub(crate) silent: AtomicBool,
    /// Pauses the member declared. Playout often runs dry a moment before
    /// the pause is read, so crate::tiles takes a dry spell with a pause
    /// right after it for silence, not trouble.
    pub(crate) pauses: AtomicU64,
    /// The connection the leg's last subscription rode: whether its selected
    /// path is our free relay decides whether a watch of this member's video
    /// may run (crate::video, decision 1 of idfon-home docs/group-video-tiles.md).
    pub(crate) conn: Mutex<Option<iroh::endpoint::Connection>>,
    /// What the member's publisher last said of its camera (crate::camera).
    pub(crate) camera: crate::camera::Heard,
}

impl std::fmt::Debug for LegLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegLink")
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

impl LegLink {
    /// A new leg is down until its first subscription answers.
    fn new(ticket: String) -> Self {
        Self {
            ticket,
            down_since_ms: AtomicU64::new(mono_ms().max(1)),
            reported: AtomicBool::new(false),
            clock: Arc::new(crate::av::Clock::new()),
            audio_dry: Arc::new(AtomicU64::new(0)),
            silent: AtomicBool::new(false),
            pauses: AtomicU64::new(0),
            conn: Mutex::new(None),
            camera: crate::camera::Heard::default(),
        }
    }

    /// The member's publisher answered a subscribe.
    fn up(&self) {
        self.down_since_ms.store(0, Ordering::Relaxed);
        self.reported.store(false, Ordering::Relaxed);
    }

    /// An attempt ended: down from now, unless already down.
    fn down(&self) {
        let _ = self
            .down_since_ms
            .compare_exchange(0, mono_ms().max(1), Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Down for at least `after` at `now` (ms) and not reported yet: reports it.
    fn take_lost(&self, now: u64, after: std::time::Duration) -> bool {
        let since = self.down_since_ms.load(Ordering::Relaxed);
        since != 0
            && now.saturating_sub(since) >= after.as_millis() as u64
            && !self.reported.swap(true, Ordering::Relaxed)
    }
}

/// Monotonic ms since the first call (never a wall clock: a clock change
/// must not make a leg look down for hours).
fn mono_ms() -> u64 {
    // carried-state: scope=process, ends=never, by design: a fixed origin; only differences of mono_ms are compared
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn media_pts_us(epoch: std::time::Instant, now: std::time::Instant) -> u64 {
    now.saturating_duration_since(epoch)
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

/// Maps capture timestamps onto the call's media timeline. Viewers time a
/// queue as `arrival − pts` over the smallest one they saw in the last 30 s
/// (idfon-adapt `forward_delay`), so a frame's pts must sit the same way
/// against the moment it is pushed whatever captured it. The camera stamps
/// a frame when the sensor exposes it, the screen when the frame is
/// composed: the same host clock, but about 58 ms apart against the push
/// (2026-12-15). One mapping kept across a screen share and back to the
/// camera put every camera frame 58 ms "late", the viewer read it as a
/// queue for 30 s, and the sender cut video to its floor.
///
/// So each capture source gets its own mapping: `pts = capture + offset`,
/// the offset the smallest push lag (`push − capture`) its frames have
/// shown. Capture spacing stays (the encoder and the player pace by it), no
/// frame is stamped after it was pushed, and a new source starts its own
/// offset instead of inheriting the last one's.
#[derive(Default)]
struct VideoPtsClock {
    /// The source whose offset this is (`media_video_push_frame`'s `source`).
    source: Option<u32>,
    /// Media µs minus capture µs for the source.
    offset_us: i64,
    last_capture_ms: u64,
    /// The last pts handed out: pts only go forward.
    last_us: Option<u64>,
}

/// A push lag this far from the source's offset is a new capture clock, not
/// a late frame: start the source over.
const PTS_DISCONTINUITY_US: i64 = 5_000_000;

impl VideoPtsClock {
    fn map(&mut self, source: u32, capture_pts_ms: u64, epoch: std::time::Instant, now: std::time::Instant) -> u64 {
        let capture_us = i64::try_from(capture_pts_ms.saturating_mul(1_000)).unwrap_or(i64::MAX);
        let push_us = i64::try_from(media_pts_us(epoch, now)).unwrap_or(i64::MAX);
        let lag = push_us.saturating_sub(capture_us);
        let restart = self.source != Some(source)
            || capture_pts_ms < self.last_capture_ms
            || (lag - self.offset_us).abs() > PTS_DISCONTINUITY_US;
        if restart {
            self.source = Some(source);
            self.offset_us = lag;
        } else {
            // A frame pushed sooner after capture than any before it: the
            // offset was too large by the difference.
            self.offset_us = self.offset_us.min(lag);
        }
        self.last_capture_ms = capture_pts_ms;
        let pts = u64::try_from(capture_us.saturating_add(self.offset_us)).unwrap_or(0);
        let pts = self.last_us.map_or(pts, |last| pts.max(last + 1));
        self.last_us = Some(pts);
        pts
    }
}

/// Send frames the mic may take to deliver its first samples after a pump
/// starts (1 s): padding before them is startup, not a gap. A mic that has
/// not delivered by then is counted from then on, so a mute mic still shows.
const MIC_STARTUP_FRAMES: u32 = 50;

/// Send frames a gap may run (1 s) before it counts while still running: a
/// mute mic shows before the call ends. A shorter gap counts when it ends:
/// at hang-up the shell stops the mic just before the call's record folds,
/// and that last run is no gap (a 21 ms one made a call fair, 2026-12-14).
const MIC_OPEN_GAP_FRAMES: usize = 50;

/// What a send pump padded, sorted into what the far side heard: a gap is a
/// run of padded frames that adds up to a frame or more and then ends, or
/// runs [`MIC_OPEN_GAP_FRAMES`]. Padding inside one frame (the mic's bursts
/// landing just after a tick) is no gap.
#[derive(Debug, Default)]
struct MicWatch {
    /// The mic has delivered since the pump started.
    delivered: bool,
    /// Frames sent while sending audio, for [`MIC_STARTUP_FRAMES`].
    frames: u32,
    /// Samples padded in the run now going.
    run: usize,
    /// The run now going has been counted as a gap.
    counted: bool,
}

/// What one sent frame adds to the counters.
#[derive(Debug, Default, PartialEq)]
struct MicFrame {
    /// Samples to count as underruns.
    padded: usize,
    /// This frame made the run a gap.
    gap: bool,
    /// Samples to add to the gap time: the whole run when it counts, the
    /// frame's padding after that.
    gap_samples: usize,
    /// A gap ended with this frame, this many samples long.
    ended: Option<usize>,
}

impl MicWatch {
    /// A frame sent while sending audio: `missing` of its `frame` samples
    /// were padded.
    fn frame(&mut self, frame: usize, missing: usize) -> MicFrame {
        self.frames = self.frames.saturating_add(1);
        if !self.delivered && self.frames <= MIC_STARTUP_FRAMES {
            // Startup, the frame with the mic's first samples included.
            self.delivered = missing < frame;
            return MicFrame::default();
        }
        self.delivered = true;
        if missing == 0 {
            return self.end(frame);
        }
        self.run += missing;
        let mut out = MicFrame {
            padded: missing,
            ..MicFrame::default()
        };
        if self.counted {
            out.gap_samples = missing;
        } else if self.run >= frame * MIC_OPEN_GAP_FRAMES {
            self.counted = true;
            out.gap = true;
            out.gap_samples = self.run;
        }
        out
    }

    /// The run is over (a full frame, or the call stopped sending audio): a
    /// gap when it reached a frame, counted now unless it already was.
    fn end(&mut self, frame: usize) -> MicFrame {
        let mut out = MicFrame::default();
        if self.counted {
            out.ended = Some(self.run);
        } else if self.run >= frame {
            out = MicFrame {
                gap: true,
                gap_samples: self.run,
                ended: Some(self.run),
                ..MicFrame::default()
            };
        }
        self.run = 0;
        self.counted = false;
        out
    }
}

/// The call's send pump: one 20 ms frame per tick from the capture queue.
/// While the call is muted or on hold it sends silence, and that silence is
/// not an underrun.
fn audio_stream(
    call: u64,
    capture: Arc<Capture>,
    // carried-state: scope=leg, ends=not a field: the pump's handle, dropped with the pump;
    // stop_live and start_live (pushed audio) empty the call's slot
    queue: Arc<Mutex<VecDeque<f32>>>,
    sample_rate: u32,
    channels: u32,
) -> BoxStream<AudioFrame> {
    let frame_samples = sample_rate as usize / 50 * channels as usize;
    // Samples a second, to time the gaps.
    let samples_per_s = (sample_rate as usize * channels as usize).max(1);
    let epoch = capture.epoch().unwrap_or_else(std::time::Instant::now);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + PUMP_FRAME, PUMP_FRAME);
    // A late wake-up reads the frames it missed at once, so the pump keeps
    // pace with capture. `Delay` moved every later tick by the lateness: the
    // pump fell behind for good, and the queue trimmed that much speech, a
    // cut the far side heard and no counter showed (2026-12-20: choppy audio
    // from a busy phone, with nothing lost on the way).
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    Box::pin(unfold(
        (
            capture,
            queue,
            ticker,
            MicWatch::default(),
            None::<tokio::time::Instant>,
        ),
        move |(capture, queue, mut ticker, mut mic, last_wake)| async move {
            let mut due = ticker.tick().await;
            let now = tokio::time::Instant::now();
            // A wake-up, not a frame read in a catch-up: those come at once.
            let woke =
                last_wake.is_none_or(|last| now.saturating_duration_since(last) >= std::time::Duration::from_millis(1));
            let late = now.saturating_duration_since(due);
            if woke && late > PUMP_LATE {
                AUDIO_PUMP_LATE.fetch_add(1, Ordering::Relaxed);
                AUDIO_PUMP_LATE_US.fetch_add(late.as_micros() as u64, Ordering::Relaxed);
            }
            if late > PUMP_RESYNC {
                ticker.reset();
                due = now;
            }
            // The frame's one allocation: the bytes move into the frame.
            let mut bytes = Vec::with_capacity(frame_samples * 4);
            let counted = if capture.sending_audio() {
                let mut q = queue.lock().ok()?;
                let available = q.len().min(frame_samples);
                for _ in 0..frame_samples {
                    bytes.extend_from_slice(&q.pop_front().unwrap_or(0.0).to_le_bytes());
                }
                mic.frame(frame_samples, frame_samples - available)
            } else {
                if let Ok(mut q) = queue.lock() {
                    q.clear();
                }
                bytes.resize(frame_samples * 4, 0);
                mic.end(frame_samples)
            };
            if counted.padded > 0 {
                capture.underruns.fetch_add(counted.padded as u64, Ordering::Relaxed);
                AUDIO_UNDERRUN_SAMPLES.fetch_add(counted.padded as u64, Ordering::Relaxed);
            }
            if counted.gap {
                AUDIO_MIC_GAPS.fetch_add(1, Ordering::Relaxed);
            }
            if counted.gap_samples > 0 {
                let us = counted.gap_samples * 1_000_000 / samples_per_s;
                AUDIO_MIC_GAP_US.fetch_add(us as u64, Ordering::Relaxed);
            }
            if let Some(samples) = counted.ended {
                tracing::info!(target: "quality", call, ms = samples * 1_000 / samples_per_s, "mic gap");
            }
            AUDIO_FRAMES_ENCODED.fetch_add(1, Ordering::Relaxed);
            // Timed by the schedule, so frames read in a catch-up keep their spacing.
            let pts = media_pts_us(epoch, due.into_std());
            let timestamp = moq_net::Timestamp::from_micros(pts).ok()?;
            Some((
                AudioFrame::new(timestamp, bytes::Bytes::from(bytes)),
                (capture, queue, ticker, mic, Some(now)),
            ))
        },
    ))
}

/// The call's camera pump: the newest parked frame, while the call sends video
/// and someone watches it. A frame parked while nobody watches is dropped
/// unconverted: the encoders idle then, and so does this. It waits for a
/// frame to be parked: every call publishes a video track, and polling for
/// one woke the phone 100 times a second with the camera off. A frame that
/// does not convert (an odd size while a window resizes, a short buffer) is
/// skipped: ending the stream over it ended the call's video for good.
fn video_stream(capture: Arc<Capture>) -> BoxStream<VideoFrame> {
    let mut parked = capture.video_parked.subscribe();
    // A frame parked before this stream opened is its first.
    parked.mark_changed();
    Box::pin(unfold((capture, parked), |(capture, mut parked)| async move {
        loop {
            parked.changed().await.ok()?;
            if !capture.sending_video() {
                continue;
            }
            let Some((width, height, pixels, pts)) = capture.video_queue.lock().ok()?.take() else {
                continue;
            };
            if !capture.watched() {
                continue;
            }
            VIDEO_FRAMES_CONSUMED.fetch_add(1, Ordering::Relaxed);
            let size = Size { width, height };
            let (Ok(surface), Ok(timestamp)) = (pixels.surface(size), moq_net::Timestamp::from_micros(pts)) else {
                continue;
            };
            return Some((VideoFrame::new(timestamp, surface), (capture, parked)));
        }
    }))
}

/// Platform capture adapter: PCM pushed by the shell via `media_audio_push_samples`.
struct ShellAudioCapture {
    /// The call's id, for the log.
    call: u64,
    capture: Arc<Capture>,
    sample_rate: u32,
    channels: u32,
}

impl AudioCapture for ShellAudioCapture {
    fn into_source(self: Box<Self>) -> AudioSource {
        let queue = self.capture.audio_queue();
        audio_frames(
            AudioInput {
                format: Format::F32,
                sample_rate: self.sample_rate,
                channels: self.channels,
            },
            audio_stream(self.call, self.capture, queue, self.sample_rate, self.channels),
        )
    }
}

/// Platform capture adapter: BGRA frames pushed by the shell via `media_video_push_frame`
/// (`Idfon-Bridging.h`; CoreVideo's native capture order). The declared format
/// is the top rung's size at 30 fps, shaped like the camera
/// ([`CAMERA_LANDSCAPE`]); frames of another size are scaled.
fn shell_video_source(capture: Arc<Capture>) -> VideoSource {
    let format = VideoFormat {
        size: camera_shaped(720, 1_280),
        rate: moq_video::FrameRate::new(30, 1).expect("30 fps is a valid rate"),
    };
    let (source, demand) = video_frames_with_demand(format, video_stream(capture.clone()));
    *lock(&capture.demand) = Some(demand);
    source
}

/// Bundled fallback: decoded audio to the platform output device via moq.
struct DevicePlayback {
    engine: moq_audio::playback::Engine,
    sink: moq_audio::playback::Sink,
    control: moq_audio::playback::Control,
    input: AudioInput,
}

impl DevicePlayback {
    /// A sink on a new engine on the default output device.
    async fn open(input: AudioInput) -> anyhow::Result<Self> {
        let engine = moq_audio::playback::Engine::open(Default::default())
            .await
            .map_err(|err| anyhow::anyhow!("playback engine: {err}"))?;
        Self::on_engine(engine, input)
    }

    /// A sink on an engine that is already open: the engine mixes it with its other sinks.
    fn on_engine(engine: moq_audio::playback::Engine, input: AudioInput) -> anyhow::Result<Self> {
        let mut spec = moq_audio::playback::Input::default();
        spec.format = input.format;
        spec.sample_rate = input.sample_rate;
        spec.layout = moq_audio::Layout::from_channels(input.channels)
            .map_err(|err| anyhow::anyhow!("playback channels {}: {err}", input.channels))?;
        let sink = engine
            .sink(spec)
            .map_err(|err| anyhow::anyhow!("playback sink: {err}"))?;
        let control = sink.control();
        Ok(Self {
            engine,
            sink,
            control,
            input,
        })
    }

    fn engine(&self) -> moq_audio::playback::Engine {
        self.engine.clone()
    }

    fn control(&self) -> moq_audio::playback::Control {
        self.control.clone()
    }
}

impl AudioPlayback for DevicePlayback {
    fn input(&self) -> AudioInput {
        self.input
    }

    fn write(&mut self, pcm: &[u8], _pts_us: u64) -> anyhow::Result<()> {
        self.sink
            .write(pcm)
            .map(drop)
            .map_err(|err| anyhow::anyhow!("playback write: {err}"))
    }

    fn buffered(&self) -> std::time::Duration {
        self.sink.buffered()
    }

    fn set_volume(&mut self, volume: f32) {
        self.control.set_volume(volume);
    }
}

/// Every rung keeps motion: a still rung reads as a frozen call, so capacity
/// pressure removes pixels or bits (down a rung, or a lower bitrate from
/// crate::video_rate) or the picture, never the cadence.
fn live_video_rungs() -> Vec<VideoRendition> {
    live_video_rungs_for(live_video_codec())
}

fn live_video_rungs_for(codec: VideoCodec) -> Vec<VideoRendition> {
    live_video_rungs_shaped(codec, CAMERA_LANDSCAPE.load(Ordering::Relaxed))
}

/// The ladder for `codec`, every rung landscape or portrait.
fn live_video_rungs_shaped(codec: VideoCodec, landscape: bool) -> Vec<VideoRendition> {
    let rung = |name: &str, width: u32, height: u32, bps: u64| {
        let mut rendition = VideoRendition::new(name).with_size(shaped(width, height, landscape));
        rendition.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(bps));
        rendition.config.codec = codec;
        rendition
    };
    // Sizes from a VMAF sweep of talking-head clips through the same hardware
    // encoders (docs/media-adaptation.md, 2026-12-02 and 2026-12-03). H.264:
    // at the same cap, 360x640 beats 240x426, and 720x1280 beats 480x854 from
    // about 600 kbps up. HEVC holds detail at larger sizes, so its low rung is
    // 480x854: 63 VMAF at 200 kbps against H.264's 58 at 360x640. Halving the
    // frame rate cost a handheld clip 10-20 points, so every rung stays at the
    // camera's rate. The low rung is 200 kbps, not 250: at 250 a 500 kbps link
    // lost frames and audio. Nothing above 720p: a larger rung would go out
    // on Wi-Fi only, or on the user's explicit choice (2026-12-13).
    let low = match codec {
        VideoCodec::H265 => rung("low", 480, 854, 200_000),
        _ => rung("low", 360, 640, 200_000),
    };
    vec![
        low,
        rung("medium", 720, 1_280, 700_000),
        rung("high", 720, 1_280, 2_000_000),
    ]
}

/// The tile level: what a group call's member sends each viewer who shows
/// them as a tile. From a VMAF sweep scored at a tile's display size (about
/// 592x1052 px, half a portrait phone; `scripts/video-ladder/sweep.py
/// --display 592x1052`, 2026-12-19): at 150 kbps 360x640 scored 58 (H.264)
/// and 61 (HEVC), at 200 kbps 65 and 68. 150 keeps each viewer's copy a
/// quarter smaller, and the mesh multiplies it by every viewer (idfon-home
/// docs/group-video-tiles.md §8). 360x640 for both codecs: HEVC's 480x854
/// scored about the same with a worse worst frame, and costs more to code.
pub(crate) const TILE_BPS: u64 = 150_000;
/// The tile level's name in a group call's catalog.
pub(crate) const TILE_RUNG: &str = "tile";
/// The level a viewer pulls for a member opened full screen.
pub(crate) const FOCUS_RUNG: &str = "medium";

/// A room publication's ladder: the tile level and one focus level for a
/// member opened full screen. No `high`: a group call never sends 2 Mbps to
/// each viewer. The 1:1 ladder is apart ([`live_video_rungs`]), so the tile
/// level never reaches a 1:1 call's rung policy.
fn group_video_rungs() -> Vec<VideoRendition> {
    group_video_rungs_for(live_video_codec(), CAMERA_LANDSCAPE.load(Ordering::Relaxed))
}

fn group_video_rungs_for(codec: VideoCodec, landscape: bool) -> Vec<VideoRendition> {
    let rung = |name: &str, width: u32, height: u32, bps: u64| {
        let mut rendition = VideoRendition::new(name).with_size(shaped(width, height, landscape));
        rendition.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(bps));
        rendition.config.codec = codec;
        rendition
    };
    vec![
        rung(TILE_RUNG, 360, 640, TILE_BPS),
        rung(FOCUS_RUNG, 720, 1_280, 700_000),
    ]
}

/// The codec the ladder encodes with: HEVC while the remote switch allows it
/// (`idfon_core::switches`: HEVC is patent-pooled, so it must be possible to turn
/// it off in builds people do not update) and this device can open an HEVC
/// encoder (VideoToolbox, Apple platforms only); H.264 otherwise. Every receiver decodes both: the apps decode with VideoToolbox,
/// and nothing else decodes call video.
fn live_video_codec() -> VideoCodec {
    let (codec, reason) = if !idfon_core::switches::hevc() {
        (VideoCodec::H264, "switch off")
    } else if !hevc_encoder() {
        (VideoCodec::H264, "no HEVC encoder")
    } else {
        (VideoCodec::H265, "switch on")
    };
    tracing::info!(target: "quality", codec = codec.as_str(), reason, "video codec");
    codec
}

/// No HEVC off Apple platforms (see the Apple `hevc_encoder` below).
#[cfg(not(target_vendor = "apple"))]
fn hevc_encoder() -> bool {
    false
}

/// Whether this device opens an HEVC encoder (~5 ms to ask).
///
/// Apple platforms only: there the encoder is the OS's own VideoToolbox, which
/// Apple licenses for the device. Elsewhere moq-video would reach for a GPU
/// encoder (VA-API, NVENC) on a machine that may be a server we run, which
/// the OS-codec reasoning does not cover. Never bundle a software HEVC codec.
#[cfg(target_vendor = "apple")]
fn hevc_encoder() -> bool {
    // carried-state: scope=launch, ends=never reset: a yes is kept for the launch (the device has the encoder);
    // a no is never kept
    static OPENS: AtomicBool = AtomicBool::new(false);
    // carried-state: scope=launch, ends=the next yes clears it (probe_once_it_opens); it only words a log line
    static REFUSED: AtomicBool = AtomicBool::new(false);
    probe_once_it_opens(&OPENS, &REFUSED, || {
        let rate = moq_video::FrameRate::new(30, 1).expect("30 fps is a valid rate");
        let mut probe = moq_video::encode::Config::new(480, 854, rate);
        probe.codec = VideoCodec::H265;
        moq_video::encode::Encoder::new(&probe)
            .inspect_err(
                |err| tracing::info!(target: "quality", %err, "no HEVC encoder; asking again at the next publish"),
            )
            .is_ok()
    })
}

/// Runs `probe` until it says yes once, then answers yes without asking.
/// A no is not kept: VideoToolbox refuses an encoder to an app in the
/// background, and a refusal kept for the launch left every later call on
/// H.264 until the app was killed. `refused` remembers that the last probe
/// said no, so the yes that follows is logged as healed.
#[cfg(any(target_vendor = "apple", test))]
fn probe_once_it_opens(opens: &AtomicBool, refused: &AtomicBool, probe: impl FnOnce() -> bool) -> bool {
    if opens.load(Ordering::Relaxed) {
        return true;
    }
    let yes = probe();
    if yes {
        opens.store(true, Ordering::Relaxed);
        if refused.swap(false, Ordering::Relaxed) {
            tracing::info!(target: "quality", "HEVC encoder opens now (an earlier probe was refused)");
        }
    } else {
        refused.store(true, Ordering::Relaxed);
    }
    yes
}

/// Publish `call`'s media with `config` (or republish it at the same path:
/// a device switch). Stores the config and clears the call's last error on
/// success; records the error otherwise.
fn start_live(call: &Arc<MediaCall>, config: LiveConfig) -> anyhow::Result<String> {
    let LiveConfig {
        audio,
        video,
        push_audio,
        codec,
        sample_rate,
        channels,
        ..
    } = config;
    anyhow::ensure!(
        (8_000..=48_000).contains(&sample_rate) && sample_rate.is_multiple_of(50),
        "unsupported live audio sample rate: {sample_rate}"
    );
    anyhow::ensure!(
        (1..=2).contains(&channels),
        "unsupported live audio channel count: {channels}"
    );
    let capture = &call.capture;
    capture.push_channels.store(channels, Ordering::Relaxed);
    // `audio_enabled` stays as it is: a call starts unmuted (`Capture::new`),
    // and republishing it (Music & Stereo, a device switch) while muted sent
    // the microphone with the app still showing it muted.
    capture.queue_rate.store(sample_rate as usize, Ordering::Relaxed);
    capture.underruns.store(0, Ordering::Relaxed);
    capture.overflows.store(0, Ordering::Relaxed);
    capture.max_burst.store(0, Ordering::Relaxed);
    if push_audio {
        // Capture starts before the publisher so permission/device setup can
        // overlap network startup. Discard that startup backlog rather than
        // making the peer hear up to two seconds of stale audio.
        *lock(&capture.audio_queue) = None;
    }
    if !audio && !video {
        anyhow::bail!("at least one media track is required");
    }
    tracing::info!(target: "idfon.media", call = call.id, audio, video, "live publisher start entered");
    let file_audio = config.file_audio.clone();
    let result = tokio_executor(async {
        // Overlaps the switch lookup with endpoint setup.
        idfon_core::switches::refresh_for_call(&crate::util::TOKIO_EXECUTOR);
        let setup_started = std::time::Instant::now();
        tracing::info!(target: "idfon.media", "live endpoint setup begin");
        let plane = plane(&call.identity()).await?;
        tracing::info!(target: "idfon.media", elapsed_ms = setup_started.elapsed().as_millis() as u64, "live endpoint setup returned");
        // Start a shared near-zero media timeline only after endpoint setup;
        // MoQ consumers expect track PTS to begin near the start of publish.
        *lock(&capture.epoch) = Some(std::time::Instant::now());
        *lock(&capture.video_pts) = VideoPtsClock::default();
        let layout = LiveLayout::default();
        // A restart (device switch) replaces the publication at the same path:
        // drop the old broadcast first so the path is free.
        let (replaced, audience) = {
            let mut state = call.state();
            anyhow::ensure!(!call.closed(), "call closed during publish setup");
            (state.publication.take(), state.audience.clone())
        };
        drop(replaced);
        tracing::info!(target: "idfon.media", "live broadcast creation begin");
        // Members only (see `CallState::audience`), not `layout.publish`'s
        // `Audience::Granted`, which the layout's policy grants to every peer.
        let (_publication, (broadcast, reports, ink, camera)) = plane.node.publish_with(
            layout.path(plane.node.id(), &call.broadcast_name)?,
            iroh_live::Audience::Peers(audience),
            |producer| -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
                let reports = crate::forward::create_track(producer)?;
                let ink = crate::ink::create_track(producer)?;
                let camera = crate::camera::create_track(producer)?;
                Ok((LocalBroadcast::try_from(producer.clone())?, reports, ink, camera))
            },
        )?;
        tracing::info!(target: "idfon.media", "live broadcast created");
        if audio {
            let redundancy = REDUNDANCY.load(Ordering::Relaxed);
            let alternate = call.audio_alternate.load(Ordering::Relaxed);
            let renditions = call_renditions(redundancy, codec, sample_rate, channels, video, alternate)?;
            // Audio ABR (docs/media-adaptation.md §C5): the Opus rendition follows the
            // sessions' send estimates (crate::abr). Started after the audio is set.
            let abr = opus_abr_target(&renditions);
            // Capture device is the default live source; shell-pushed PCM
            // remains available through `media_audio_push_samples`.
            let source: Box<dyn AudioCapture> = if push_audio {
                Box::new(ShellAudioCapture {
                    call: call.id,
                    capture: capture.clone(),
                    sample_rate,
                    channels,
                })
            } else if let Some(path) = file_audio {
                Box::new(FileAudioCapture::open(&path, false).await?)
            } else {
                Box::new(DeviceAudioCapture::new(None))
            };
            let liquid = renditions.iter().any(|options| options.codec == AudioCodec::Liquid);
            broadcast.set_audio_renditions(source.into_source(), audio_renditions_of(renditions))?;
            call.sends_liquid.store(liquid, Ordering::Relaxed);
            call.set_applied_redundancy(opus_redundancy(redundancy, codec, channels, video));
            if let Some((rendition, total, channels)) = abr {
                crate::abr::start(call.id, rendition, total, channels);
            }
        }
        if video {
            // A room joins with its camera off (the camera button turns it
            // on); a 1:1 call publishes with it on.
            let room = call.is_room();
            capture.video_enabled.store(!room, Ordering::Relaxed);
            if !room {
                capture.camera_switched_on();
            }
            // The codec is fixed for the publication, so a call waits briefly
            // for the switch's first answer rather than settle for H.264. The
            // app asks for it early (`media_switches_refresh`) when a room
            // screen opens, so a room's join does not wait here.
            idfon_core::switches::answer_for_call(std::time::Duration::from_millis(500)).await;
            let rungs = if room { group_video_rungs() } else { live_video_rungs() };
            let encoding = VideoEncoding::ladder(rungs);
            broadcast.set_video(shell_video_source(capture.clone()), encoding.clone())?;
            // Each rung's bitrate follows the viewer's link, or in a room
            // the upload guard (crate::video_rate).
            capture.hold_video(false);
            capture.video_failed.store(false, Ordering::Relaxed);
            crate::video_rate::start(call.id, encoding, room);
        }
        set_video_rotation(&broadcast, VIDEO_ROTATION.load(Ordering::Relaxed));
        tracing::info!(target: "idfon.media", "live track setup complete; creating ticket");
        let ticket = layout.ticket(plane.node.id(), &call.broadcast_name)?.to_string();
        call.ink.set_me(plane.node.id().to_string());
        let mut state = call.state();
        anyhow::ensure!(!call.closed(), "call closed during publish setup");
        state.publication = Some(Publication {
            broadcast: Some(broadcast),
            reporter: crate::forward::spawn_reporter(call.id, reports),
            ink: crate::ink::spawn_publisher(call.id, ink),
            camera: crate::camera::spawn_publisher(call.id, camera),
            ticket: ticket.clone(),
            plane,
        });
        anyhow::Ok(ticket)
    });
    tracing::info!(target: "idfon.media", call = call.id, success = result.is_ok(), "live publisher start returned");
    match result {
        Ok(ticket) => {
            call.set_error(None);
            *lock(&call.live_config) = Some(config);
            // A republish after a stop (stereo, a route change) continues
            // the call's health record.
            crate::health::resume_call_sampling(call);
            Ok(ticket)
        }
        Err(err) => {
            *lock(&capture.epoch) = None;
            *lock(&capture.video_pts) = VideoPtsClock::default();
            call.set_error(Some(format!("{err:#}")));
            Err(err)
        }
    }
}

fn supported_audio_profile(codec: AudioCodec, sample_rate: u32) -> bool {
    matches!(
        (codec, sample_rate),
        (AudioCodec::Opus, 48_000)
            | (AudioCodec::Opus, 24_000)
            | (AudioCodec::Pcm, 24_000)
            | (AudioCodec::Liquid, 24_000)
    )
}

/// The codec `name` means, if a call can send it at this rate and channel
/// count now; else why not.
fn checked_audio_profile(name: &str, sample_rate: u32, channels: u32) -> Result<AudioCodec, String> {
    let codec = match name {
        "opus" => AudioCodec::Opus,
        "pcm" => AudioCodec::Pcm,
        "liquid" => AudioCodec::Liquid,
        other => return Err(format!("unknown live audio codec: {other}")),
    };
    if !supported_audio_profile(codec, sample_rate) {
        return Err(format!("unsupported live audio profile: {codec} at {sample_rate} Hz"));
    }
    if channels != 1 && channels != 2 {
        return Err(format!("unsupported live audio channel count: {channels}"));
    }
    if codec == AudioCodec::Pcm && channels != 1 {
        return Err("pcm24k voice-agent calls are mono".into());
    }
    if codec == AudioCodec::Liquid && channels != 1 {
        return Err("liquid calls are mono".into());
    }
    if codec == AudioCodec::Liquid && !moq_audio::external::liquid_available() {
        return Err("liquid codec unavailable: no implementation registered (media_liquid_register)".into());
    }
    Ok(codec)
}

/// Whether the call offers a second codec beside the chosen one (on for a new
/// call). Off for music and for one voice quality throughout: a listener
/// can't be moved to another codec. Set before publishing, or before
/// `media_live_switch_audio`. Returns 0, or 1 for an unknown call.
#[ffi_export]
pub fn media_live_set_audio_alternate(call: u64, on: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    call.audio_alternate.store(on != 0, Ordering::Relaxed);
    0
}

/// Change what a live call's mic sends (codec, sample rate, channels) in
/// place: the picture, the ticket, the audience and the mute stay as they
/// are, and nobody is invited again. Listeners see the offer change and
/// subscribe to the new audio on the connection they have
/// ([`offer_replaced`]), a short gap for them.
///
/// `fec` is `media_audio_set_fec`'s, applied with the change: set on its own
/// it would replace the track, and cost listeners a gap, a second time.
///
/// The shell must push at the new rate and channel count from here on, and
/// push nothing while this runs. Returns 0; 1 when the call has no live audio,
/// or can't send this now (`media_live_last_error` says why): the old audio
/// then goes on.
#[ffi_export]
pub fn media_live_switch_audio(call: u64, codec: char_p::Ref<'_>, sample_rate: u32, channels: u32, fec: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let codec = match checked_audio_profile(codec.to_str(), sample_rate, channels) {
        Ok(codec) => codec,
        Err(message) => {
            call.set_error(Some(message));
            return 1;
        }
    };
    let Some(before) = lock(&call.live_config).clone().filter(|config| config.audio) else {
        call.set_error(Some("no live audio to switch".into()));
        return 1;
    };
    let config = LiveConfig {
        codec,
        sample_rate,
        channels,
        ..before.clone()
    };
    // What the mic pushes next is in the new layout: a queue of its own, so
    // the old encoder's last reads and the new samples never mix.
    call.capture.set_push_layout(sample_rate, channels);
    let mode = if fec != 0 { redundancy::INBAND } else { redundancy::AUTO };
    let mode_before = REDUNDANCY.swap(mode, Ordering::Relaxed);
    if !replace_audio(&call, &config, mode) {
        REDUNDANCY.store(mode_before, Ordering::Relaxed);
        call.capture.set_push_layout(before.sample_rate, before.channels);
        call.set_error(Some(format!("switching the call's audio to {codec} failed")));
        return 1;
    }
    *lock(&call.live_config) = Some(config);
    call.set_error(None);
    tracing::info!(target: "idfon.media", call = call.id, from = %before.codec, to = %codec, sample_rate, channels,
        alternate = call.audio_alternate.load(Ordering::Relaxed), "live audio switched");
    0
}

/// Publish the call's media and return its ticket (empty on failure;
/// `media_live_last_error(call)` says why). `source` is `push` (the shell's
/// PCM, `media_audio_push_frames`), `mic` (the default input device) or
/// `file:<path>`. A second start republishes at the same path.
#[ffi_export]
pub fn media_live_start_with_profile(
    call: u64,
    audio: u8,
    video: u8,
    source: char_p::Ref<'_>,
    codec: char_p::Ref<'_>,
    sample_rate: u32,
    channels: u32,
) -> char_p::Box {
    let refused = || -> char_p::Box { String::new().try_into().unwrap() };
    let Some(call) = lookup(call) else {
        return refused();
    };
    let fail = |message: String| -> char_p::Box {
        call.set_error(Some(message));
        refused()
    };
    let codec = match checked_audio_profile(codec.to_str(), sample_rate, channels) {
        Ok(codec) => codec,
        Err(message) => return fail(message),
    };
    let source = source.to_str();
    let file = source
        .strip_prefix("file:")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    if source != "mic" && source != "push" && file.is_none() {
        return fail(format!("unknown live source: {source}"));
    }
    let config = LiveConfig {
        audio: audio != 0,
        video: video != 0,
        push_audio: source == "push",
        file_audio: file,
        codec,
        sample_rate,
        channels,
    };
    match start_live(&call, config) {
        Ok(ticket) => ticket.try_into().unwrap(),
        Err(err) => fail(format!("{err:#}")),
    }
}

/// Mono push: `samples` f32 samples.
///
/// # Safety
///
/// `pcm` is NULL or valid for `samples` reads.
#[ffi_export]
pub unsafe fn media_audio_push_samples(pcm: *const f32, samples: usize) {
    unsafe { media_audio_push_frames(pcm, samples, 1) }
}

/// Stereo-aware push: `frames` frames of `channels` interleaved f32 samples.
/// The mic is one device: the push reaches every focused call whose mic is on
/// (`media_live_set_audio_enabled`). Each call takes it only when the channel
/// count matches its publisher's (`media_live_start_with_profile`), so a mono
/// meter cannot corrupt a stereo call's channel alignment.
///
/// # Safety
///
/// `pcm` is NULL or valid for `frames * channels` reads.
#[ffi_export]
pub unsafe fn media_audio_push_frames(pcm: *const f32, frames: usize, channels: u32) {
    if pcm.is_null() || frames == 0 {
        return;
    }
    let samples = frames * channels as usize;
    AUDIO_SAMPLES_PUSHED.fetch_add(samples as u64, Ordering::Relaxed);
    let input = unsafe { std::slice::from_raw_parts(pcm, samples) };
    for call in calls().values() {
        let capture = &call.capture;
        if !capture.sending_audio() {
            continue;
        }
        let expected = capture.push_channels.load(Ordering::Relaxed);
        if channels != expected {
            tracing::debug!(
                target: "idfon.media",
                call = call.id,
                channels,
                expected,
                "audio push dropped: channel count differs from the publisher's"
            );
            continue;
        }
        capture.push_audio(input);
        capture.hear_mic(input, channels, std::time::Instant::now());
    }
}

/// The call's mic send switch: off sends silence (a mute). Returns 0, or 1
/// for an unknown call.
#[ffi_export]
pub fn media_live_set_audio_enabled(call: u64, enabled: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    call.capture.audio_enabled.store(enabled != 0, Ordering::Relaxed);
    0
}

/// The camera's clockwise turn in degrees: how far its pushed frames must
/// turn to stand upright (0, 90, 180 or 270; other values round to the
/// nearest quarter turn). A phone held sideways keeps pushing frames of the
/// same shape and says so here; every call's viewers turn the picture (the
/// catalog's `video.rotation`), so turning the phone costs no encoder reopen
/// or keyframe. One camera: applies to every call, publishing now or later.
#[ffi_export]
pub fn media_video_set_rotation(degrees: u32) {
    let degrees = quarter_turn(degrees);
    if VIDEO_ROTATION.swap(degrees, Ordering::Relaxed) == degrees {
        return;
    }
    tracing::info!(target: "idfon.media", degrees, "video rotation");
    let publishing: Vec<Arc<MediaCall>> = calls().values().cloned().collect();
    for call in publishing {
        if let Some(publication) = call.state().publication.as_ref() {
            set_video_rotation(publication.broadcast(), degrees);
        }
    }
}

/// `degrees` rounded to the nearest clockwise quarter turn, in 0..360.
fn quarter_turn(degrees: u32) -> u32 {
    (degrees % 360 + 45) / 90 % 4 * 90
}

fn set_video_rotation(broadcast: &LocalBroadcast, degrees: u32) {
    let rotation = (degrees != 0).then_some(f64::from(degrees));
    if let Err(err) = broadcast.set_video_rotation(rotation) {
        tracing::warn!(target: "idfon.media", degrees, error = %err, "video rotation not published");
    }
}

/// The call's camera send switch: off sends no video (the encoder idles).
/// Returns 0, or 1 for an unknown call.
#[ffi_export]
pub fn media_live_set_video_enabled(call: u64, enabled: u8) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    call.capture.video_enabled.store(enabled != 0, Ordering::Relaxed);
    if enabled == 0 {
        call.capture.discard_parked_frame();
    } else {
        call.capture.camera_switched_on();
    }
    eprintln!(
        "[media] call {} video enabled={} pushed={} consumed={}",
        call.id,
        enabled,
        VIDEO_FRAMES_PUSHED.load(Ordering::Relaxed),
        VIDEO_FRAMES_CONSUMED.load(Ordering::Relaxed)
    );
    0
}

/// Why the call's last publish or subscribe failed; empty when it did not.
/// For a stale handle, says so.
#[ffi_export]
pub fn media_live_last_error(call: u64) -> char_p::Box {
    let error = match lookup(call) {
        Some(call) => lock(&call.last_error).clone().unwrap_or_default(),
        None => STALE_HANDLE.to_string(),
    };
    crate::util::c_text(error)
}

/// The call's own dial address as `EndpointAddr` JSON — what the far
/// side merges into the ticket (`media_live_subscribe_with_addrs`) via the
/// envelope's `addr` line (C20). A live ticket is endpoint-id-only and a fresh
/// endpoint's pkarr record is not resolvable yet at call-setup time, so
/// id-only dials race discovery and time out; `Endpoint::addr()` carries the
/// relay and current direct addresses, which dial without any lookup. Empty
/// when the call does not publish (or is unknown). Every call shares the
/// plane's endpoint, so every publishing call returns the same address.
#[ffi_export]
pub fn media_live_endpoint_addr(call: u64) -> char_p::Box {
    let endpoint = lookup(call).and_then(|call| {
        call.state()
            .publication
            .as_ref()
            .map(|publication| publication.plane.endpoint.clone())
    });
    let json = endpoint
        .map(|endpoint| serde_json::to_string(&addr_with_relay(&endpoint)).unwrap_or_default())
        .unwrap_or_default();
    if !json.is_empty() {
        // Logged so device traces show whether the addr carried a Relay
        // entry (the reachability floor when direct addresses are stale).
        tracing::info!(target: "idfon.media", addr = %json, "live endpoint addr");
    }
    crate::util::c_text(json)
}
/// How long [`addr_with_relay`] waits for a fresh endpoint to pick its home relay.
const HOME_RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The endpoint's address, waiting up to [`HOME_RELAY_WAIT`] for it to carry a relay URL.
///
/// A call endpoint is fresh, and its home relay arrives a few hundred ms after it binds. An invite
/// sent before then carries only direct addresses, so when the network changes (Wi-Fi to cellular)
/// the far side has no way back: the 2026-11-18 two-iPhone test lost a call for good that way. The
/// wait is a poll, because the shells call this from plain threads. A relay-less setup (relay off)
/// returns after the wait with direct addresses only.
fn addr_with_relay(endpoint: &Endpoint) -> EndpointAddr {
    let started = std::time::Instant::now();
    loop {
        let addr = endpoint.addr();
        if addr.relay_urls().next().is_some() || started.elapsed() >= HOME_RELAY_WAIT {
            if addr.relay_urls().next().is_none() {
                tracing::warn!(target: "idfon.media", waited_ms = started.elapsed().as_millis() as u64,
                    "live endpoint addr has no relay yet; the far side can only dial direct addresses");
            }
            return addr;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Stop the call's publication (its listen legs keep running). Folds the
/// health record when the call is the one health follows. No-op for an
/// unknown call.
#[ffi_export]
pub fn media_live_stop(call: u64) {
    if let Some(call) = lookup(call) {
        stop_live(&call);
    }
}

fn stop_live(call: &MediaCall) {
    // Fold the per-call report before the counters reset (health §B2.2).
    crate::health::finish_call_sampling(call);
    crate::abr::stop(call.id);
    crate::video_rate::stop(call.id);
    let capture = &call.capture;
    capture.video_enabled.store(false, Ordering::Relaxed);
    let underruns = capture.underruns.swap(0, Ordering::Relaxed);
    let overflows = capture.overflows.swap(0, Ordering::Relaxed);
    capture.max_burst.store(0, Ordering::Relaxed);
    if underruns > 0 || overflows > 0 {
        // The daemon log, which a phone keeps (stderr it does not).
        tracing::info!(
            target: "quality",
            call = call.id,
            underrun_samples = underruns,
            overflow_samples = overflows,
            "audio queue gaps"
        );
    }
    call.sends_liquid.store(false, Ordering::Relaxed);
    let publication = call.state().publication.take();
    if let Some(publication) = publication {
        tracing::info!(target: "idfon.media", call = call.id, ticket = %publication.ticket, "live publication stopped");
        // Its drop closes the broadcast; the plane goes once nothing holds it.
        drop(publication);
    }
    *lock(&call.live_config) = None;
    capture.discard_parked_frame();
    *lock(&capture.audio_queue) = None;
    *lock(&capture.epoch) = None;
    *lock(&capture.video_pts) = VideoPtsClock::default();
}
// --- Listen-leg state (docs/media-adaptation.md §C2) ----------------------

/// What a call's listening legs are doing, for the shell's call UI. The media
/// plane heals itself; this is how the UI stops claiming "playing" while it is
/// silent (the 2026-11-04 Wi-Fi→cellular run: a 6 s hole with the bar still
/// animating). States are the wire values of [`media_live_state`].
const SUB_IDLE: u8 = 0;
const SUB_CONNECTING: u8 = 1;
const SUB_PLAYING: u8 = 2;
const SUB_RECONNECTING: u8 = 3;
/// The retry loop gave up (a hard transport error, not an early track end).
/// The call can still be up with dead air until the shell rebuilds the leg.
const SUB_FAILED: u8 = 4;

/// When the OS last reported an interface change (NWPathMonitor). For a short
/// grace window the stall watchdog of an attempt that started before it waits
/// 1.5 s instead of 2-4 s, so a path switch is caught as it happens rather
/// than after the old path has been silent that long ([`stall_window`]).
// carried-state: scope=network, ends=never cleared;
// stall_window ignores it past PATH_CHANGE_GRACE and for attempts started after it
static PATH_CHANGED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// How long after a path change an attempt that started before it gets the
/// short stall window.
const PATH_CHANGE_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// What the call's listening legs are doing: 0 idle, 1 connecting, 2 playing
/// (audio, or the far side's declared silence), 3 reconnecting, 4 failed. 0
/// for an unknown call. Cheap; safe to poll from the call UI.
#[ffi_export]
pub fn media_live_state(call: u64) -> u8 {
    lookup(call).map_or(SUB_IDLE, |call| call.sub_state.load(Ordering::Relaxed))
}

/// The shell returned to the foreground: answer every call's stalled
/// subscriptions now instead of at the end of their backoff. No-op when
/// nothing is subscribed.
#[ffi_export]
pub fn media_live_reconnect() {
    for call in calls().values() {
        call.sub_kick.fetch_add(1, Ordering::Relaxed);
    }
}

/// The OS reports a network interface change. Shorten the stall watchdog for
/// a grace window; if frames keep flowing this costs nothing.
#[ffi_export]
pub fn media_live_path_changed() {
    *PATH_CHANGED_AT.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(std::time::Instant::now());
}

/// How long a silent subscription is tolerated before it is rebuilt.
///
/// 1.5 s right after a path change or a foreground kick (someone already
/// knows the network moved; 500 ms ended attempts during ordinary LiquidCodec
/// jitter in the round-2 device test, 2026-11-18); otherwise the wait depends on the path: a
/// **direct** path going quiet is usually a cell handover that comes back in
/// ~2 s, and rebuilding costs another second on top (2026-11-04 drive: two
/// ~3 s holes, ~2 s of each the blackhole itself), so wait 4 s for it. A
/// relay path has no such resume behavior — 2 s.
///
/// A selected path that closes does not end the attempt, and decides nothing:
/// iroh migrates the connection to another path by itself. At a stall, only a
/// dead connection redials at once ([`link_dead`]).
/// The stall window without the post-path-change shortening: 4 s direct, 2 s relay.
fn normal_stall_window(relay: bool) -> std::time::Duration {
    if relay {
        std::time::Duration::from_secs(2)
    } else {
        std::time::Duration::from_secs(4)
    }
}

/// Subscribing, the catalog and the audio track's answer must all land within
/// this after the dial, or the attempt ends as a stall does.
///
/// WARNING: Regression Zone. Unbounded, an attempt whose dial handed back a
/// session the peer had already closed (to redial; 5% loss ate the close)
/// subscribed over it and waited for an announce that never came: the call
/// stayed silent until hangup (patchbay `congested-cellular --relay-only`,
/// 2026-12-03). Check: `subscribe_to_a_missing_broadcast_ends_the_attempt`.
const SETUP_WINDOW: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(2)
} else {
    std::time::Duration::from_secs(8)
};

/// What a listening leg carries from one subscribe attempt to the next.
#[derive(Debug, Default)]
pub(crate) struct LegRetry {
    /// Stalls since audio or a declared pause last arrived. The first
    /// resubscribes on the same connection; a second in a row redials.
    pub(crate) stalls_in_row: u32,
    /// Attempts in a row that ended without audio or a declared pause: the
    /// retry's backoff ([`LegRetry::retry_backoff`]).
    pub(crate) failures_in_row: u32,
    /// The talker was in a declared pause when the last attempt ended. The
    /// next attempt waits for it as a pause (the backstop), not a stall: once
    /// the publisher's cache drops the group, a fresh subscription may never
    /// see the pause marker again.
    pub(crate) paused: bool,
    /// The last attempt ended at [`PAUSE_BACKSTOP`] on a live link: a routine
    /// refresh of a silent talker's subscription, which the call UI must not
    /// show. The next attempt keeps reading as playing; only a failure of its
    /// own says reconnecting.
    pub(crate) refresh: bool,
    /// The last attempt ended without a network ([`offline`]): the next one
    /// leaves the session it had, also when the network is back by then.
    pub(crate) cut_off: bool,
    /// The publisher replaced its audio during this leg ([`offer_replaced`]):
    /// the codec the call's invite named is out of date, and the publisher's
    /// own order (its chosen codec first) says what to play.
    pub(crate) offer_replaced: bool,
    /// The leg's link state, marked up when a subscription answers.
    pub(crate) link: Option<Arc<LegLink>>,
    /// LiquidCodec faults on this leg (its decoder would not open, or a
    /// packet would not decode) since it last decoded for
    /// [`LIQUID_PROVEN`]. At [`LIQUID_GIVE_UP`] the leg stops choosing
    /// LiquidCodec (`can_decode`).
    pub(crate) liquid_faults: u32,
    /// Since when LiquidCodec frames have decoded without a fault.
    pub(crate) liquid_ok_since: Option<std::time::Instant>,
    /// The call's kicks (`MediaCall::sub_kick`) this leg has answered with a
    /// frame, and the last one that skipped a retry's wait.
    pub(crate) kick_answered: u64,
    pub(crate) kick_skipped: u64,
    /// The leg's place in the mix, kept until the next subscription takes it.
    /// A leg that left for a refresh cost about 40 ms of silence, as the mix
    /// starts and ends with its second member (crate::mixer): with two others
    /// in a call, one silent, the one who talked was cut at every
    /// [`PAUSE_BACKSTOP`]. Check:
    /// `a_silent_members_refresh_leaves_the_mix_alone`.
    place: Option<Arc<crate::mixer::MemberInput>>,
}

/// Whether the publisher put other audio in the place of what this leg plays
/// (`media_live_switch_audio`: music mode, or the codec loaded mid-call),
/// rather than ending it: `current`'s track is gone or has another layout, and
/// the catalog now offers something the leg was not offered before. A track
/// that only went away (its encoder failed) is no replacement: the leg moves
/// to another it already knows.
fn offer_replaced(
    offered: &iroh_live::media::Catalog,
    now: &iroh_live::media::Catalog,
    current: &crate::audio_rendition::Rendition,
) -> bool {
    let same = |name: &String| {
        let (Some(was), Some(is)) = (offered.audio.renditions.get(name), now.audio.renditions.get(name)) else {
            return false;
        };
        // Not the bitrate: that follows the sender's uplink all call long.
        was.channel_count == is.channel_count && was.sample_rate == is.sample_rate
    };
    !same(&current.name) && now.audio.renditions.keys().any(|name| !same(name))
}

/// How long a leg whose track ended waits to see what the publisher offers
/// now, before it reads the end as an outage.
const REPLACED_OFFER_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether the publisher replaces what this leg plays within
/// [`REPLACED_OFFER_WAIT`]: the old track's end can arrive before the catalog
/// that names the new one.
async fn replaced_soon(
    catalog: &mut tokio::sync::watch::Receiver<Option<Arc<iroh_live::media::Catalog>>>,
    offered: &iroh_live::media::Catalog,
    current: &crate::audio_rendition::Rendition,
    stop: &AtomicBool,
) -> bool {
    let deadline = tokio::time::Instant::now() + REPLACED_OFFER_WAIT;
    while !stop.load(Ordering::Relaxed) && tokio::time::Instant::now() < deadline {
        if catalog
            .borrow_and_update()
            .as_ref()
            .is_some_and(|now| offer_replaced(offered, now, current))
        {
            return true;
        }
        // The broadcast is gone: nothing replaces it.
        if let Ok(Err(_)) = tokio::time::timeout(std::time::Duration::from_millis(50), catalog.changed()).await {
            return false;
        }
    }
    false
}

/// LiquidCodec faults before a leg plays another rendition for the rest of
/// the call. The codec is the shell's (Core ML models): registered does not
/// mean working, and every retry chose it again, so a decoder that failed
/// left the call silent until hang-up.
const LIQUID_GIVE_UP: u32 = 3;

/// How long LiquidCodec must decode without a fault before earlier faults
/// are forgotten. Longer than one good frame: a decoder that fails every few
/// seconds must still add up.
const LIQUID_PROVEN: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether `error` is the codec's own (its decoder would not open, or a
/// packet would not decode), not the network's.
fn codec_fault(error: &moq_audio::Error) -> bool {
    use moq_audio::Error::{Codec, Decode, Unsupported, UnsupportedConfig};
    matches!(error, UnsupportedConfig(_) | Unsupported(_) | Codec(_) | Decode(_))
}

/// How often a leg looks at its choice of rendition again.
const CHOICE_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a rendition may take to open alongside the playing one and reach
/// what it plays. Nothing waits for it, so this only bounds what an opening
/// that goes nowhere costs the publisher.
const OPENING_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// The longest rest between openings that failed in a row (the first is
/// [`CHOICE_EVERY`]).
const OPENING_REST_MAX: std::time::Duration = std::time::Duration::from_secs(4);

/// A track opening alongside is ready once its audio is at most this far
/// behind the playing one's. A live track always is a little: LiquidCodec
/// sends 80 ms at a time where Opus sends 20.
const OPENING_BEHIND: std::time::Duration = std::time::Duration::from_millis(300);

/// A rendition to move to, and the catalog that offered it.
struct Want {
    rendition: crate::audio_rendition::Rendition,
    offer: Arc<iroh_live::media::Catalog>,
}

/// A rendition opening alongside the playing one ([`open_beside`]).
type Opening = std::pin::Pin<Box<dyn std::future::Future<Output = (Want, Opened)> + Send>>;

/// How an [`Opening`] ended.
enum Opened {
    /// Its audio reached what plays: the consumer, and the first frame to
    /// play from it.
    Ready(Box<moq_audio::decode::Consumer>, AudioFrame),
    Failed(moq_audio::Error),
    /// No audio, or none near what plays, within [`OPENING_WAIT`].
    NoAudio,
}

/// Opens `want` and reads it up to what plays now (`playhead`,
/// the end of the playing audio in µs of the call's timeline).
///
/// WARNING: Regression Zone. The playing track is read on all the while: a
/// switch is a better codec, a gap is a lost word. Until 2026-12-23 the
/// read loop itself waited for the new track's first frame, up to 1 s: every
/// switch to a slow one cut the talker off (playout holds 60-200 ms), and one
/// that never came did so again every 1.5 s. It also dropped the switch when
/// the old track ended while the new one opened, and only the first frame was
/// cut at what had been heard, so up to 250 ms played again. Check:
/// `the_old_track_plays_on_while_the_next_one_opens`,
/// `a_track_that_ends_mid_switch_hands_over_to_the_next_one`,
/// `a_cut_over_plays_nothing_twice`.
async fn open_beside(
    broadcast: moq_net::broadcast::Consumer,
    want: Want,
    decode: moq_audio::decode::Options,
    channels: u32,
    playhead: Arc<AtomicU64>,
) -> (Want, Opened) {
    let open = async {
        let name = &want.rendition.name;
        let Some(config) = want.offer.audio.renditions.get(name) else {
            return Ok(Opened::NoAudio);
        };
        let mut consumer = moq_audio::decode::Consumer::new(&broadcast, config, name.clone(), decode).await?;
        while let Some(frame) = next_frame(&mut consumer).await? {
            let end = frame.timestamp.as_micros().unwrap_or(0) + frame_pts_gap_us(&frame.data, channels);
            if end + OPENING_BEHIND.as_micros() >= u128::from(playhead.load(Ordering::Relaxed)) {
                return Ok(Opened::Ready(Box::new(consumer), frame));
            }
        }
        Ok(Opened::NoAudio)
    };
    let opened = match tokio::time::timeout(OPENING_WAIT, open).await {
        Ok(Ok(opened)) => opened,
        Ok(Err(error)) => Opened::Failed(error),
        Err(_) => Opened::NoAudio,
    };
    (want, opened)
}

/// The part of `frame` past `heard_until` (µs of the call's timeline), after
/// a cut-over to a track that starts a little before it; `None` when all of
/// it was heard. The first frame that reaches past it ends the cut.
fn unheard(heard_until: &mut Option<u128>, mut frame: AudioFrame, channels: u32) -> Option<AudioFrame> {
    let Some(until) = *heard_until else {
        return Some(frame);
    };
    let pts = frame.timestamp.as_micros().unwrap_or(0);
    let behind = until.saturating_sub(pts);
    if pts + frame_pts_gap_us(&frame.data, channels) <= until {
        // Far behind is not "heard already": the track counts from elsewhere,
        // and dropping it would silence the talker.
        if behind <= 2 * OPENING_BEHIND.as_micros() {
            return None;
        }
    } else if behind > 0 {
        let skip = (behind * 48_000 / 1_000_000) as usize * channels as usize * 4;
        frame.data = frame.data.slice(skip.min(frame.data.len())..);
        frame.timestamp = moq_net::Timestamp::from_micros(until as u64).unwrap_or(frame.timestamp);
    }
    *heard_until = None;
    Some(frame)
}

/// What the read loop of a leg does next.
enum Step {
    Frame(AudioFrame),
    /// Move to this rendition, whose next frame is this.
    Switch(Want, Box<moq_audio::decode::Consumer>, AudioFrame),
    /// The playing track ended, or failed.
    Ended(Option<moq_audio::Error>),
}

/// What follows a playing track that ended.
enum AfterEnd {
    /// The publisher put other audio in its place ([`offer_replaced`]).
    Replaced,
    /// The track that was opening alongside takes over.
    Switch(Want, Box<moq_audio::decode::Consumer>, AudioFrame),
    Over,
}

/// Waits up to [`REPLACED_OFFER_WAIT`] for what follows a track that ended;
/// `fault` when it failed to decode here, which the publisher has no part in.
async fn after_track_end(
    leg: &mut LegRetry,
    mut opening: Option<Opening>,
    fault: bool,
    catalog: &mut tokio::sync::watch::Receiver<Option<Arc<iroh_live::media::Catalog>>>,
    offered: &iroh_live::media::Catalog,
    current: &crate::audio_rendition::Rendition,
    stop: &AtomicBool,
) -> AfterEnd {
    let replaced = async {
        if fault {
            tokio::time::timeout(REPLACED_OFFER_WAIT, wait_for_stop(stop))
                .await
                .ok();
            return false;
        }
        replaced_soon(catalog, offered, current, stop).await
    };
    tokio::pin!(replaced);
    while !fault || opening.is_some() {
        tokio::select! {
            biased;
            replaced = &mut replaced => {
                return if replaced { AfterEnd::Replaced } else { AfterEnd::Over };
            }
            (want, opened) = async { opening.as_mut().expect("guarded").await }, if opening.is_some() => {
                opening = None;
                match opened {
                    Opened::Ready(next, first) => return AfterEnd::Switch(want, next, first),
                    failed => leg.not_opened(&want, &failed),
                }
            }
        }
    }
    AfterEnd::Over
}

impl LegRetry {
    /// A rendition did not open alongside the playing one, which plays on.
    /// A LiquidCodec that failed to decode is counted, so it is not tried for
    /// the whole call.
    fn not_opened(&mut self, want: &Want, opened: &Opened) {
        let codec = &want.rendition.codec;
        let error = match opened {
            Opened::Failed(error) => error.to_string(),
            _ => "no audio in time".into(),
        };
        if let Opened::Failed(error) = opened {
            if codec == "liquid" && codec_fault(error) {
                self.liquid_failed(error);
            }
        }
        tracing::warn!(target: "idfon.media", to = %codec, error, "audio rendition switch failed; staying");
    }

    /// Whether this leg may choose `rendition` now: decodable here (for
    /// LiquidCodec, from the model this side loaded), and not a LiquidCodec
    /// this leg has given up on.
    fn can_decode(&self, rendition: &crate::audio_rendition::Rendition) -> bool {
        crate::audio_rendition::decodable(rendition) && !(rendition.codec == "liquid" && self.liquid_gave_up())
    }

    fn liquid_gave_up(&self) -> bool {
        self.liquid_faults >= LIQUID_GIVE_UP
    }

    /// LiquidCodec failed on this leg (`codec_fault`).
    fn liquid_failed(&mut self, error: &dyn std::fmt::Display) {
        self.liquid_faults += 1;
        self.liquid_ok_since = None;
        tracing::warn!(
            target: "idfon.media",
            faults = self.liquid_faults,
            gave_up = self.liquid_gave_up(),
            "LiquidCodec failed on this leg: {error}"
        );
    }

    /// A LiquidCodec frame decoded at `now`.
    fn liquid_decoded(&mut self, now: std::time::Instant) {
        if self.liquid_faults == 0 || self.liquid_gave_up() {
            return;
        }
        let since = *self.liquid_ok_since.get_or_insert(now);
        if now.duration_since(since) >= LIQUID_PROVEN {
            self.liquid_faults = 0;
            self.liquid_ok_since = None;
        }
    }

    /// An attempt ended without delivering: how long the retry waits. The
    /// wait doubles with each failure in a row, 200 ms to 1 s; a routine
    /// refresh at the pause backstop waits nothing and counts for nothing.
    ///
    /// WARNING: Regression Zone. Until 2026-12-17 the wait followed the
    /// call's attempt count, which never went back down and counted the
    /// refreshes of a silent talker every 30 s: from the fourth attempt of
    /// a call on, every outage waited a full second more before its
    /// resubscribe, however long the call had played since. Check:
    /// `the_retry_backoff_counts_failures_in_a_row`.
    fn retry_backoff(&mut self) -> std::time::Duration {
        if self.refresh {
            return std::time::Duration::ZERO;
        }
        self.failures_in_row += 1;
        std::time::Duration::from_millis((100u64 << self.failures_in_row.min(4)).min(1_000))
    }

    /// The shell came back to the foreground, and this leg has had no frame
    /// since.
    ///
    /// WARNING: Regression Zone. Each leg answers a kick for itself. Until
    /// 2026-12-23 the kick was one flag of the call, cleared by whichever
    /// leg had a frame first: in a group call one member still arriving kept
    /// the others' dead legs on the 4 s window and the full backoff after
    /// every return to the app. Check: `each_leg_answers_a_kick_itself`.
    fn kicked(&self, call: &MediaCall) -> bool {
        call.sub_kick.load(Ordering::Relaxed) != self.kick_answered
    }

    /// Frames arrive on this leg: the kicks so far have done their job.
    fn answer_kick(&mut self, call: &MediaCall) {
        self.kick_answered = call.sub_kick.load(Ordering::Relaxed);
    }

    /// Whether a kick ends the wait before the next attempt now. Once per
    /// kick, and the wait starts from its shortest again: a member who is
    /// gone would otherwise be retried without any wait until hang-up.
    fn kick_skips_backoff(&mut self, call: &MediaCall) -> bool {
        let kick = call.sub_kick.load(Ordering::Relaxed);
        if kick == self.kick_answered || kick == self.kick_skipped {
            return false;
        }
        self.kick_skipped = kick;
        self.failures_in_row = 0;
        true
    }

    /// The publisher replaced its audio: the attempt ends, and the next one
    /// subscribes to the new audio at once. No outage, so the call UI shows
    /// none ([`Self::refresh`]).
    fn replaced(&mut self, was: &crate::audio_rendition::Rendition, attempt: u32) -> anyhow::Error {
        tracing::info!(target: "idfon.media", attempt, was = %was.name, "publisher replaced its audio; subscribing to the new one");
        self.offer_replaced = true;
        self.refresh = true;
        anyhow::anyhow!(SubscribeEndError::Transient)
    }

    /// The attempt delivered audio or a declared pause: the link works.
    fn delivered(&mut self) {
        self.stalls_in_row = 0;
        self.failures_in_row = 0;
    }

    /// A stall ended the attempt: whether the retry redials. A pause past the
    /// backstop with the link up (a path, an open connection) only
    /// resubscribes, in case the subscription died quietly, and never counts
    /// toward a redial. Both call directions share the connection, so closing
    /// it cut the silent member's own leg at every backstop: a muted member
    /// heard the talker drop out every 30 s (long-room soak, 2026-12-07).
    fn stalled(&mut self, paused: bool, no_path: bool, conn_closed: bool) -> bool {
        let link_up = !no_path && !conn_closed;
        if !(paused && link_up) {
            self.stalls_in_row += 1;
        }
        self.paused = paused;
        !link_up || self.stalls_in_row >= 2
    }
}

/// A setup step outlasted [`SETUP_WINDOW`]. It counts as a stall; returns
/// whether the retry redials (the session is closed, or it is the second
/// stall in a row), as the read loop's stall does.
fn setup_stalled(
    attempt: u32,
    stalls_in_row: &mut u32,
    session: Option<&iroh_live::Session>,
    stage: &'static str,
) -> bool {
    *stalls_in_row += 1;
    let conn_closed = session.is_some_and(|session| session.connection().close_reason().is_some());
    let redial = conn_closed || *stalls_in_row >= 2;
    tracing::warn!(
        attempt,
        stage,
        stalls_in_row = *stalls_in_row,
        conn_closed,
        redial,
        "subscribe setup stalled; treating as early track end"
    );
    redial
}

/// The stall window of an attempt that started at `attempt_started`
/// (see [`normal_stall_window`] for the rest).
///
/// A path change shortens it only for an attempt that started before the
/// change: one that started after it already runs on the new network, and
/// has nothing to notice. The change is process-wide and was never cleared,
/// so every attempt for 15 s after it got the short window; iOS reported
/// one at launch, and calls placed then cut their first attempts short.
///
/// `kicked`: the shell came back to the foreground and the leg has had no
/// frame since ([`LegRetry::kicked`]).
fn stall_window(kicked: bool, relay: bool, attempt_started: std::time::Instant) -> std::time::Duration {
    let changed_at = *PATH_CHANGED_AT.lock().unwrap_or_else(|poison| poison.into_inner());
    let recent_path = changed_at.is_some_and(|at| attempt_started < at && at.elapsed() < PATH_CHANGE_GRACE);
    if recent_path || kicked {
        std::time::Duration::from_millis(1_500)
    } else {
        normal_stall_window(relay)
    }
}

/// A contact's stored `EndpointAddr` for the ticket's publisher. Best-effort:
/// a bad or mismatched address blob is ignored (the dial then falls back to
/// discovery, as before).
fn known_addr(ticket: &BroadcastTicket, addrs_json: &str) -> Option<EndpointAddr> {
    let addr = serde_json::from_str::<EndpointAddr>(addrs_json).ok()?;
    (addr.id == ticket.peer() && !addr.addrs.is_empty()).then_some(addr)
}

/// Let `peer` (an endpoint id) read this call's publication before the call
/// listens to it. The caller admits the callee that answered its invite
/// (`action=answered`, C23): the callee's subscribe otherwise waits until our
/// leg to its return ticket exists, 0.25-0.7 s of silence after Accept
/// (call-ux runs, 2026-12-07). The shell admits only the device the answer to
/// the call it is dialing came from (idfon-apple `CallLifecycle`'s `.admit`:
/// the `endpoint_id` the daemon verified for that `message.received`, not the
/// contact's account id), of a peer the invite already gave the ticket. The
/// peer stays admitted until the call closes. Returns 0, or 1 for an unknown
/// call or an id that does not parse.
#[ffi_export]
pub fn media_live_admit(call: u64, peer: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Ok(peer) = peer.to_str().parse::<EndpointId>() else {
        call.set_error(Some("admitted peer id does not parse".into()));
        return 1;
    };
    let mut state = call.state();
    if state.admitted.insert(peer) {
        call.sync_audience(&state);
        tracing::info!(target: "idfon.media", call = call.id, peer = %peer.fmt_short(), "admitted to the call's audience");
    }
    0
}

/// Dial `ticket`'s publisher (at `addrs`, the invite's `addr=`, as for
/// `media_live_subscribe_with_addrs`) without subscribing: the ringing
/// callee's warm-up. The ring then gives the connection time to find a direct
/// path; dialed at Accept after a push wake, the call started on the relay and
/// moved to a direct path 0.4-2 s in (call-ux runs, 2026-12-07). Nothing is
/// read: the caller admits us only once we answer. The call holds the media
/// plane, and so the session, until it closes. Returns 0 at once (the dial
/// runs in the background), or 1 for an unknown call or a bad ticket.
#[ffi_export]
pub fn media_live_preconnect(call: u64, ticket: char_p::Ref<'_>, addrs: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Ok(ticket) = ticket.to_str().parse::<BroadcastTicket>() else {
        call.set_error(Some("live ticket does not parse".into()));
        return 1;
    };
    let addrs = addrs.to_str();
    let addr = (!addrs.is_empty())
        .then(|| known_addr(&ticket, addrs))
        .flatten()
        .unwrap_or_else(|| EndpointAddr::from(ticket.peer()));
    crate::util::TOKIO_EXECUTOR.spawn(async move {
        let started = std::time::Instant::now();
        let plane = match plane(&call.identity()).await {
            Ok(plane) => plane,
            Err(err) => {
                tracing::warn!(target: "idfon.media", call = call.id, "preconnect: no media plane: {err:#}");
                return;
            }
        };
        *lock(&call.warm_plane) = Some(plane.clone());
        *lock(&call.warm_peer) = Some(addr.id);
        // Closed meanwhile: `media_call_close` may have released the plane
        // before this took it.
        if call.closed() {
            lock(&call.warm_plane).take();
            return;
        }
        let peer_id = addr.id;
        let peer = peer_id.fmt_short();
        drop_dead_session(&plane, peer_id, call.id);
        match tokio::time::timeout(std::time::Duration::from_secs(8), plane.node.connect(addr)).await {
            Ok(Ok(_session)) => tracing::info!(
                target: "idfon.media",
                call = call.id,
                %peer,
                ms = started.elapsed().as_millis() as u64,
                "preconnected"
            ),
            Ok(Err(err)) => tracing::info!(target: "idfon.media", call = call.id, %peer, "preconnect failed: {err:#}"),
            Err(_) => tracing::info!(target: "idfon.media", call = call.id, %peer, "preconnect timed out"),
        }
        // The call closed while the dial was out: its close found no session
        // to end, so the one the dial made would outlive the call.
        if call.closed() {
            close_unused_sessions(
                &plane,
                &call.identity_name(),
                &BTreeSet::from([peer_id]),
                call.id,
                "its warm-up outlived its call",
            );
        }
    });
    0
}

/// Listen to `ticket`'s publisher in this call, with the peer's known
/// addresses merged in (#157). The 1:1 entry: the leg replaces the call's
/// legs (other calls keep theirs). Returns 0, or 1 for an unknown call, a bad
/// ticket, or no media plane (`media_live_last_error(call)`).
///
/// A serialized live ticket carries the endpoint id only — `LiveTicket`'s
/// wire form is `iroh-live:<base64 id>/<name>` — so every dial resolves the
/// publisher through pkarr/DNS. That is what failed with "No addressing
/// information available" while interfaces flipped (2026-11-04 drive), and it
/// is why first dials can take 10-20 s. The shell already holds the contact's
/// `endpoint_addr` from pairing, so it passes it here; when the ids match and
/// the ticket has no addresses of its own, they are used directly.
#[ffi_export]
pub fn media_live_subscribe_with_addrs(call: u64, ticket: char_p::Ref<'_>, addrs: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Ok(ticket) = ticket.to_str().parse::<BroadcastTicket>() else {
        call.set_error(Some("live ticket does not parse".into()));
        return 1;
    };
    drain_legs(&call);
    call.set_sub_state(SUB_CONNECTING);
    // A ticket names the publisher's id only. The shell holds the contact's
    // dial address (the invite's `addr=`), which dials without discovery.
    let addrs = addrs.to_str();
    let addr = (!addrs.is_empty()).then(|| known_addr(&ticket, addrs)).flatten();
    let plane = match tokio_executor(plane(&call.identity())) {
        Ok(plane) => plane,
        Err(err) => {
            call.set_sub_state(SUB_FAILED);
            call.set_error(Some(format!("{err:#}")));
            return 1;
        }
    };
    start_listen_leg(&call, plane, ticket, addr)
}

/// Start a listen leg for `ticket`'s publisher on `session`'s node and add it
/// to `call`'s member map (replacing a leg to the same peer). Returns 0, or 1
/// when the call closed meanwhile.
fn start_listen_leg(
    call: &Arc<MediaCall>,
    session: Arc<MediaPlane>,
    ticket: BroadcastTicket,
    addr: Option<EndpointAddr>,
) -> u8 {
    let peer = ticket.peer();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let leg_call = call.clone();
    let link = Arc::new(LegLink::new(ticket.to_string()));
    let leg_link = link.clone();
    // A dedicated thread drives the leg on the shared executor's runtime, so
    // the plane's node and this subscription share one reactor.
    let runtime = crate::util::TOKIO_EXECUTOR.handle().clone();
    let handle = std::thread::spawn(move || {
        let call = leg_call;
        let result = runtime.block_on(async {
            // Attempt loop: the subscriber sometimes sees the remote track end
            // mid-call (observed on iOS ~20s in: mux consumer returned Ok(None)
            // while the holder kept publishing — suspected relay/route boundary).
            // A silent early end means dead air until hangup; treat it as
            // transient and re-subscribe while the call is still active.
            // A call keeps none of the audio it plays: no PCM, no timing log.
            let mut decoded_channels = 1u32;
            let mut decoded_total = 0usize;
            let capture_started = std::time::Instant::now();
            let mut attempt = 0u32;
            // Stalls, a declared pause and the link state, carried across attempts.
            let mut leg = LegRetry { link: Some(leg_link.clone()), ..LegRetry::default() };
            // The kicks before this leg were for others.
            leg.answer_kick(&call);
            let result: anyhow::Result<()>;
            loop {
                if thread_stop.load(Ordering::Relaxed) {
                    result = Ok(());
                    break;
                }
                attempt += 1;
                if attempt > 1 && !std::mem::take(&mut leg.refresh) {
                    call.set_sub_state(SUB_RECONNECTING);
                }
                // The session from before an outage goes too: the far side
                // may have closed it meanwhile, a close that never got here,
                // and a setup over it waits out 8 s. Our dial also answers
                // the one the far side may have waiting.
                if std::mem::take(&mut leg.cut_off) || (attempt > 1 && offline(&session.endpoint)) {
                    wait_for_network(&session.endpoint, &thread_stop).await;
                    if thread_stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    close_sessions(&session, ticket.peer(), call.id, "from before the outage", |_| true);
                }
                let res = subscribe_decode_once(
                    &call,
                    session.clone(),
                    ticket.clone(),
                    addr.clone(),
                    &thread_stop,
                    None,
                    None,
                    &mut decoded_total,
                    capture_started,
                    attempt,
                    &mut decoded_channels,
                    &mut leg,
                )
                .await;
                match res {
                    Ok(_ended_by_stop) => {
                        result = Ok(());
                        break;
                    }
                    Err(e) => {
                        leg_link.down();
                        if !leg.refresh {
                            leg.place = None;
                        }
                        // Every failed attempt while the call is up is
                        // transient. An early track end is the publisher
                        // restarting; a dial/setup failure is the network
                        // still settling — the drive run of 2026-11-04 died
                        // for good on "No addressing information available"
                        // when the phone's network flipped (Wi-Fi returning)
                        // mid-redial, and sat at "Audio lost" for 4.5 min.
                        // Retry both; only a stop ends the loop.
                        let backoff = leg.retry_backoff();
                        // At call start our subscribe can beat the
                        // publisher admitting us to its audience; it is
                        // refused as `unauthorized` and the retry gets in.
                        if e.downcast_ref::<SubscribeEndError>().is_none() {
                            if format!("{e:#}").contains("unauthorized") {
                                tracing::info!(attempt, "subscribe refused before the publisher admitted us; retrying");
                            } else {
                                tracing::warn!(attempt, "subscribe attempt failed: {e:#}; retrying");
                            }
                        }
                        eprintln!(
                            "[media] subscribe attempt={attempt} failed decoded={decoded_total} frames; resubscribing in {}ms: {e:#}",
                            backoff.as_millis()
                        );
                        // The shell can cut the wait short (foreground return),
                        // and a hang-up ends it: poll instead of one long sleep.
                        let deadline = tokio::time::Instant::now() + backoff;
                        while tokio::time::Instant::now() < deadline {
                            if leg.kick_skips_backoff(&call) || thread_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                }
            }
            // The leg holds the plane (`session`) until here; the plane
            // shuts down once nothing else holds it.
            PLAYBACK_CONTROL.lock().unwrap().take();
            leg.place = None;
            release_mixer_if_idle();
            result
        });
        if let Err(err) = result {
            call.set_sub_state(SUB_FAILED);
            tracing::error!("live subscribe failed: {err:#}");
            eprintln!("live subscribe failed: {err:#}");
        }
    });
    let subscriber = Subscriber {
        stop,
        handle: Some(handle),
        link,
    };
    let replaced = {
        let mut state = call.state();
        if call.closed() {
            // Closed under us (a concurrent `media_call_close`): end the leg.
            drop(state);
            stop_subscriber(subscriber);
            call.set_sub_state(SUB_IDLE);
            return 1;
        }
        let replaced = state.subscribers.insert(peer, subscriber);
        call.sync_audience(&state);
        replaced
    };
    if let Some(replaced) = replaced {
        stop_subscriber(replaced);
    }
    0
}

/// Stop one listen leg and wait for its thread.
fn stop_subscriber(mut subscriber: Subscriber) {
    subscriber.stop.store(true, Ordering::Relaxed);
    if let Some(handle) = subscriber.handle.take() {
        let _ = handle.join();
    }
}

/// Resolves once `stop` is set (polled every 50 ms).
async fn wait_for_stop(stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Whether `addr` holds an address another device could answer to. Without a
/// network an endpoint has none, or only loopback.
fn has_network(addr: &EndpointAddr) -> bool {
    addr.ip_addrs().any(|addr| !addr.ip().is_loopback())
}

/// Whether this device has no network, so a dial could only be lost: QUIC then
/// waits up to 2 s before it sends again, and every later dial of the peer
/// joins the one that waits. A relay-only endpoint never lists an address, so
/// it can't tell. Phones only: a computer may call an agent of its own, which
/// it reaches over loopback without a network.
fn offline(endpoint: &Endpoint) -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
        && !has_network(&endpoint.addr())
        && !idfon_core::relay::resolve().only
}

/// How often a redial that waits for a network has the endpoint look for one:
/// a change its monitor missed would keep the call silent until it ends.
const NETWORK_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits until this device has a network, or for `stop`. The endpoint lists a
/// new address once its sockets are on the new network, so a dial from then on
/// gets out.
async fn wait_for_network(endpoint: &Endpoint, stop: &AtomicBool) {
    use iroh::Watcher;
    let mut addrs = endpoint.watch_addr();
    if has_network(&addrs.get()) {
        return;
    }
    tracing::info!(target: "idfon.media", "no network: the redial waits for one");
    let back = async {
        while !has_network(&addrs.get()) {
            match tokio::time::timeout(NETWORK_CHECK, addrs.updated()).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => endpoint.network_change().await,
            }
        }
    };
    tokio::select! {
        _ = back => tracing::info!(target: "idfon.media", "the network is back"),
        _ = wait_for_stop(stop) => {}
    }
}

/// Why one subscribe attempt ended.
#[derive(Debug)]
enum SubscribeEndError {
    #[allow(dead_code)]
    ByStop,
    Transient,
}

impl std::fmt::Display for SubscribeEndError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ByStop => write!(f, "stopped by caller"),
            Self::Transient => write!(f, "track ended early (transient)"),
        }
    }
}

impl std::error::Error for SubscribeEndError {}

/// Phone-side makeup gain for live-call playback.
///
/// Historically this compensated for `.playAndRecord` + `.voiceChat` routing
/// playback through VoiceProcessingIO, which drops output gain with no public
/// API to adjust it (StackOverflow 17528057 / 13502293); the 2026-09-25 device
/// fix measured +12 dB (docs/troubleshooting.md, "iOS live-call audio too
/// quiet"). Playback now renders on the shells' AVAudioEngine bus at normal
/// level (verified 2026-10-07), so the default is unity. Keep the knob for
/// devices/paths that still end up quiet: override with `IDFON_PLAYBACK_GAIN_DB`.
const PLAYBACK_GAIN_DB_DEFAULT: f32 = 0.0;

fn playback_gain() -> f32 {
    // VoiceProcessingIO's output drop is iOS-only; leave other platforms at
    // unity (macOS has the media volume slider to compensate).
    if !cfg!(target_os = "ios") {
        return 1.0;
    }
    // carried-state: scope=launch, ends=never reset: read once from IDFON_PLAYBACK_GAIN_DB,
    // which a launch does not change
    static GAIN: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *GAIN.get_or_init(|| {
        let db = std::env::var("IDFON_PLAYBACK_GAIN_DB")
            .ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|value| value.is_finite())
            .unwrap_or(PLAYBACK_GAIN_DB_DEFAULT);
        10f32.powf(db / 20.0)
    })
}

/// Apply [`playback_gain`] to interleaved f32 PCM bytes, soft-clipping with
/// `tanh`. Returns the input unchanged at unity gain, and silence while the
/// call is not `audible` (on hold), so the sink keeps its pacing.
fn apply_playback_gain(data: &[u8], audible: bool) -> Vec<u8> {
    if !audible {
        return vec![0; data.len()];
    }
    let gain = playback_gain();
    if gain == 1.0 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.as_chunks::<4>().0 {
        let sample = f32::from_le_bytes(*chunk);
        out.extend_from_slice(&(sample * gain).tanh().to_le_bytes());
    }
    out
}

/// One subscribe-and-decode attempt of a leg of `call`: connect, wait for the
/// audio catalog, decode until the track ends or `stop` is set. The attempt
/// reads and reports through the call (audio preference, incoming codec,
/// subscribe state, kick, A/V clock, focus). `samples` and `timing`, when
/// given, collect the decoded PCM and a per-frame timing row for tests; a call
/// passes `None` and keeps no audio.
/// Returns Ok(true) when the stop flag ended it, Ok(false) on an early track
/// end (caller decides whether to retry), Err on transport/setup failure.
#[allow(
    clippy::too_many_arguments,
    reason = "one attempt's inputs plus the counters it carries across retries; a struct would only rename them at every call site"
)]
async fn subscribe_decode_once(
    call: &MediaCall,
    session: Arc<MediaPlane>,
    ticket: BroadcastTicket,
    addr: Option<EndpointAddr>,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut samples: Option<&mut Vec<f32>>,
    mut timing: Option<&mut String>,
    decoded_total: &mut usize,
    capture_started: std::time::Instant,
    attempt: u32,
    channels_out: &mut u32,
    leg: &mut LegRetry,
) -> anyhow::Result<bool> {
    // The endpoint is the session's, not the attempt's: a retry after a path
    // change dials from a warm endpoint instead of bootstrapping one
    // (docs/media-adaptation.md §C2, the 4.2 s hole).
    // The peer session this attempt used. An attempt that ends early closes it, so the retry
    // redials: `Node::connect` hands back an existing session as it is, and a session whose path
    // died (Wi-Fi to cellular) stays open until QUIC's idle timeout, so retries would otherwise
    // keep subscribing over the dead one (iroh-live upgrade, two-iPhone test 2026-11-18).
    let mut used_session: Option<iroh_live::Session> = None;
    // Set when this attempt should close its connection so the retry redials.
    // Both call directions share the connection, so closing it also cuts the
    // peer's leg; the round-2 device test (2026-11-18) showed each phone's
    // close ending the other's attempt, back and forth. Only a stall on a dead
    // connection ([`link_dead`]: closed, or no open path left) or a second
    // stall in a row closes it now.
    let mut redial = false;
    // Interleaved samples this attempt decoded (log context only).
    let mut media_samples = 0usize;
    let attempt_started = std::time::Instant::now();
    // A session to the peer with no open path left would be handed back as it is.
    drop_dead_session(&session, ticket.peer(), call.id);
    let res = async {
        // Dial the known address first: a bare-id dial waits on discovery,
        // which failed outright with the relay off (iroh-live upgrade, step 1).
        if let Some(addr) = addr {
            tracing::info!(
                target: "idfon.media",
                attempt,
                peer = %addr.id.fmt_short(),
                relays = addr.relay_urls().count(),
                ips = addr.ip_addrs().count(),
                "subscribe dial"
            );
            // A stop ends the wait: whoever takes this leg out joins its
            // thread, and in a group everyone added after waited too.
            let dial = tokio::time::timeout(std::time::Duration::from_secs(8), session.node.connect(addr));
            let dialed = tokio::select! {
                dialed = dial => dialed.map_err(|_| anyhow::anyhow!("dial timed out"))??,
                _ = wait_for_stop(stop) => return Ok(true),
            };
            used_session = Some(dialed);
        }
        let setup_deadline = tokio::time::Instant::now() + SETUP_WINDOW;
        // A subscribe to a broadcast that is gone (the far end hung up between
        // attempts, or its session died unseen) waits for it indefinitely;
        // poll the stop flag so a hangup here still ends the leg (and
        // `stop_subscriber`'s join returns), and give up at the setup window.
        let subscribe = session
            .node
            .subscribe(ticket.path().clone(), Reach::Direct(ticket.peer()));
        let subscription = tokio::select! {
            subscription = subscribe => subscription?,
            _ = wait_for_stop(stop) => return Ok(true),
            _ = tokio::time::sleep_until(setup_deadline) => {
                redial = setup_stalled(attempt, &mut leg.stalls_in_row, used_session.as_ref(), "subscribe");
                call.set_sub_state(SUB_RECONNECTING);
                return Err(anyhow::anyhow!(SubscribeEndError::Transient));
            }
        };
        if let Some(serving) = subscription.session() {
            used_session = Some(serving);
        }
        // The member's publisher answered: its link is up.
        if let Some(link) = &leg.link {
            link.up();
        }
        // The connection the attempt subscribed over: whether it is dead
        // ([`link_dead`]) decides, at a stall or during a declared pause,
        // between redialing and resubscribing over it.
        let peer_conn = subscription
            .session()
            .map(|peer_session| peer_session.connection().clone());
        if let (Some(link), Some(conn)) = (&leg.link, peer_conn.as_ref()) {
            *lock(&link.conn) = Some(conn.clone());
        }
        // Path events, logged for triage only (a call's audio gaps line up
        // against them); they decide nothing, see [`link_dead`].
        let attempt_alive = Arc::new(());
        if let Some(conn) = peer_conn.clone() {
            let alive = Arc::downgrade(&attempt_alive);
            let watch_stop = stop.clone();
            tokio::spawn(async move {
                use n0_future::StreamExt;
                // Subscribed before the snapshot, so no change falls between.
                let mut events = conn.path_events();
                let mut selected = conn
                    .paths()
                    .iter()
                    .find(|path| path.is_selected())
                    .map(|path| path.id());
                while let Some(event) = events.next().await {
                    // Stop with the call, or once this attempt is gone: a
                    // resubscribe on the same connection runs its own watcher.
                    if watch_stop.load(Ordering::Relaxed) || alive.strong_count() == 0 {
                        break;
                    }
                    match event {
                        iroh::endpoint::PathEvent::Selected { id, .. } => {
                            tracing::info!(target: "idfon.media", path = ?id, "path selected");
                            selected = Some(id);
                        }
                        iroh::endpoint::PathEvent::Closed { id, .. } if selected == Some(id) => {
                            let open = conn.paths().len();
                            tracing::info!(target: "idfon.media", path = ?id, open, "selected path closed");
                            selected = None;
                        }
                        iroh::endpoint::PathEvent::Lagged { .. } => {
                            tracing::info!(target: "idfon.media", "path events lagged");
                        }
                        _ => {}
                    }
                }
            });
        }
        let broadcast = subscription.broadcast();
        let remote = subscription.remote_broadcast();
        // What the peer reports of our stream steers our video rate; the
        // reader ends with the subscription.
        let _reports = crate::forward::spawn_reader(call.id, ticket.peer(), session.node.id(), &subscription);
        // What the peer draws in the call (crate::ink); ends with it too.
        let _ink = crate::ink::spawn_reader(call.id, ticket.peer(), &subscription);
        // What the peer says of its camera (crate::camera); ends with it too.
        let _camera = leg
            .link
            .clone()
            .map(|link| crate::camera::spawn_reader(call.id, link, &subscription));
        let signals = crate::health::signals_of(&subscription);
        // Health checks sample this session's downlink (docs/media-adaptation.md §B2.2).
        if let Some(conn) = peer_conn.as_ref() {
            crate::health::attach(call, &session.endpoint, conn, signals.clone());
        }
        // The publisher writes an empty catalog first and adds the audio
        // rendition once its encoder is probed, so the first snapshot a
        // fast subscriber sees may not carry it yet: wait for it.
        let mut catalog_watch = remote.catalog();
        let catalog = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= setup_deadline {
                redial = setup_stalled(attempt, &mut leg.stalls_in_row, used_session.as_ref(), "catalog");
                call.set_sub_state(SUB_RECONNECTING);
                return Err(anyhow::anyhow!(SubscribeEndError::Transient));
            }
            if let Some(catalog) = catalog_watch
                .borrow()
                .as_ref()
                .filter(|catalog| !catalog.audio.renditions.is_empty())
                .cloned()
            {
                break catalog;
            }
            // Gone before its audio came: nothing more to wait for here.
            if remote.is_closed() {
                tracing::warn!(attempt, "the broadcast ended before its audio");
                call.set_sub_state(SUB_RECONNECTING);
                return Err(anyhow::anyhow!(SubscribeEndError::Transient));
            }
            let _ = tokio::time::timeout(std::time::Duration::from_millis(100), catalog_watch.changed()).await;
        };
        // A publisher may offer the same audio in several codecs (LiquidCodec + Opus); the subscriber
        // picks, and can switch mid-call (crate::audio_rendition).
        let preferred = lock(&call.audio_preference).clone().filter(|_| !leg.offer_replaced);
        let mut policy = crate::audio_rendition::Policy::new();
        // The policy's loss: what the playing consumer's decoder made up, not the connection's.
        let mut incoming_loss = crate::audio_rendition::IncomingLoss::default();
        let renditions = audio_renditions(&catalog);
        let Some((chosen, reason)) = policy
            .choose_with_reason(&renditions, preferred.as_deref(), |rendition| leg.can_decode(rendition))
            .map(|(chosen, reason)| (chosen.clone(), reason))
        else {
            anyhow::bail!("broadcast has no audio track this side can decode");
        };
        tracing::info!(
            target: "idfon.media",
            offered = ?renditions.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            preference = preferred.as_deref().unwrap_or("none"),
            liquid_model = crate::liquid::model().as_deref().unwrap_or("none"),
            chosen = %chosen.name,
            %reason,
            attempt,
            "audio rendition chosen"
        );
        let config = catalog
            .audio
            .renditions
            .get(&chosen.name)
            .ok_or_else(|| anyhow::anyhow!("audio catalog missing"))?
            .clone();
        let name = chosen.name.clone();
        let mut offered = catalog.clone();
        let mut current = chosen;
        let liquid_track = current.codec == "liquid";
        *lock(&call.incoming_codec) = Some(current.codec.clone());
        let mut output = moq_audio::decode::Output::default();
        output.format = Format::F32;
        output.sample_rate = Some(48_000);
        // Native channel count from the catalog (mono or stereo): the shell
        // renders stereo natively — old mono publishers decode as mono. With several
        // renditions the layout is pinned to the first one's, so a switch keeps feeding
        // playback the same channel count (moq-audio remixes).
        output.layout = if renditions.len() > 1 {
            moq_audio::Layout::from_channels(config.channel_count).ok()
        } else {
            None
        };
        let mut decode = moq_audio::decode::Options::default();
        decode.output = output;
        // How long a missing packet holds back the ones after it (moq-mux waits
        // until the newest audio is this far past the hole) before it is rebuilt
        // from the next packet. Starts long; with paced playback on a long round
        // trip the read loop brings it inside the playout target (`DecodeWait`).
        decode.delay.max = Some(DECODE_WAIT_MAX);
        // Live playout rebuilds lost packets from the next packet's in-band FEC copy or
        // DRED, concealing what neither covers (moq-audio's recovering decode; LiquidCodec
        // recovers from its redundant copy by default). Holes past the codec's burst bound
        // still read as gaps.
        decode.recover = Some(true);
        let consumer = tokio::time::timeout_at(
            setup_deadline,
            moq_audio::decode::Consumer::new(&broadcast, &config, name, decode.clone()),
        );
        let consumer = tokio::select! {
            consumer = consumer => consumer,
            _ = wait_for_stop(stop) => return Ok(true),
        };
        let Ok(consumer) = consumer else {
            redial = setup_stalled(attempt, &mut leg.stalls_in_row, used_session.as_ref(), "audio track");
            call.set_sub_state(SUB_RECONNECTING);
            return Err(anyhow::anyhow!(SubscribeEndError::Transient));
        };
        let mut consumer = match consumer {
            Ok(consumer) => consumer,
            Err(error) => {
                if liquid_track && codec_fault(&error) {
                    leg.liquid_failed(&error);
                }
                return Err(error.into());
            }
        };
        let input = AudioInput {
            format: Format::F32,
            sample_rate: 48_000,
            channels: consumer.layout().channels(),
        };
        *channels_out = input.channels;
        crate::health::set_channels(call.id, input.channels as u64);
        // Shell playback renders remote call audio on the app's playback bus,
        // which is the VoiceProcessingIO echo reference (docs/audio-media.md);
        // the bundled device engine is the fallback when no callback is set.
        // LiquidCodec packets carry 80 ms each (and recovering a lost one needs
        // the next): hold a packet plus slack, not Opus's 60 ms.
        let playout_floor = liquid_track.then_some(std::time::Duration::from_millis(LIQUID_PLAYOUT_FLOOR_MS));
        let mut playout_handle: Option<idfon_media::seam::PlayoutHandle> = None;
        // Copied out: the fallback arm awaits, and the guard must not live
        // across it.
        let playback_cb = *AUDIO_PLAYBACK_CB.lock().unwrap();
        let mut playback: Box<dyn AudioPlayback> = match playback_cb {
            Some((ctx, cb)) => {
                // Every leg feeds the mixer, which hands the shell one stream
                // (a 1:1 call is a mix of one).
                // A held call's legs stay in the mixer, silent (`audible` is its focus).
                let member = Arc::new(mixer_member(
                    ctx,
                    cb,
                    call.id,
                    ticket.to_string(),
                    input.channels,
                    call.capture.focused.clone(),
                ));
                leg.place = Some(member.clone());
                let channels = input.channels;
                // Reused per 10 ms chunk; only the pacing thread takes it.
                let scratch = Mutex::new(Vec::<f32>::new());
                let paced = PacedPlayback::new(
                    input,
                    Box::new(move |pcm| {
                        let mut samples = scratch.lock().unwrap_or_else(|poison| poison.into_inner());
                        samples.clear();
                        samples.extend(pcm.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
                        member.push(&samples, channels);
                    }),
                );
                if let Some(floor) = playout_floor {
                    paced.set_target_floor(floor);
                }
                // A group member's playout counts into its own leg's
                // counter (one member's uplink pauses only their tile).
                let dry = match (&leg.link, call.is_group_peer(&ticket.peer())) {
                    (Some(link), true) => link.audio_dry.clone(),
                    _ => call.audio_dry.clone(),
                };
                paced.count_dry_into(dry);
                playout_handle = Some(paced.handle());
                Box::new(paced)
            }
            None => {
                // Legs share one engine, which mixes their sinks.
                let shared = PLAYBACK_ENGINE.lock().unwrap().clone();
                let device_playback = match shared {
                    Some(engine) => DevicePlayback::on_engine(engine, input)?,
                    None => DevicePlayback::open(input).await?,
                };
                PLAYBACK_ENGINE.lock().unwrap().replace(device_playback.engine());
                let control = device_playback.control();
                control.set_volume(VOLUME.load(Ordering::Relaxed) as f32 / 100.0);
                *PLAYBACK_CONTROL.lock().unwrap() = Some(control);
                Box::new(device_playback)
            }
        };
        // A/V sync: video presents against the audio playout clock (av.rs).
        // The 1:1 leg drives the call's clock; a group member's leg drives
        // its own, which a watch of that member's video presents against.
        let group_leg = call.is_group_peer(&ticket.peer());
        let av_clock: Option<Arc<crate::av::Clock>> = group_leg
            .then(|| leg.link.as_ref().map(|link| link.clock.clone()))
            .flatten();
        let anchors_video = !group_leg || av_clock.is_some();
        let av = |pts_us: u64, delay: std::time::Duration| match av_clock.as_ref() {
            Some(clock) => clock.anchor_audio(pts_us, delay),
            None => call.av.anchor_audio(pts_us, delay),
        };
        match av_clock.as_ref() {
            Some(clock) => clock.reset(),
            None if anchors_video => call.av.reset(),
            None => {}
        }
        // Match PacedPlayback's target so startup buffering is one hold, not
        // a second delay before the jitter buffer can start draining.
        let startup_prebuffer_frames: usize =
            (playout_floor.map_or(idfon_media::seam::PLAYOUT_TARGET_MS, |floor| floor.as_millis() as u64) as usize
                * 48_000)
                / 1_000;
        let mut startup = Vec::new();
        let mut started = false;
        let mut last_arrival = None;
        let mut expected_pts_us: Option<u128> = None;
        // The holder publishes continuous frames (silence on underflow), so a
        // multi-second frame gap while the call is active means the
        // subscription stalled (observed on iOS: the publisher's serve stream
        // died without SUBSCRIBE_END, and consumer.read() then never returns
        // — neither frames nor a track end). Treat it like an early end.
        let mut last_frame = std::time::Instant::now();
        // The publisher declared a pause (a voice encode's discontinuous
        // transmission: a silent talker sends nothing): the quiet that follows
        // is not a stall. Cleared by the next frame. Carried from the last
        // attempt, whose pause a fresh subscription may not hear again.
        let mut paused = leg.paused;
        if paused {
            // Playout running dry is that silence, not a dropout.
            playback.set_paused(true);
            // Subscribed again within the pause: the call is up, the talker
            // silent. Not "reconnecting" until they speak (a resubscribe at
            // the pause backstop never hears the marker again).
            call.set_sub_state(SUB_PLAYING);
        }
        let mut first_frame_seen = false;
        let mut last_choice = std::time::Instant::now();
        // The track opening alongside the playing one, and how long to rest
        // after one that did not get there.
        let mut opening: Option<Opening> = None;
        let mut opening_rest = CHOICE_EVERY;
        let mut open_after = last_choice;
        // Where the playing audio ends (`expected_pts_us`), for `opening`.
        let playhead = Arc::new(AtomicU64::new(0));
        // After a cut-over: the listener has heard the call up to here.
        let mut heard_until: Option<u128> = None;
        // The current consumer's loss counters already folded into the health record.
        let mut losses_seen = moq_audio::decode::Losses::default();
        // The wait for a missing packet, and the current consumer's.
        let mut decode_wait = DecodeWait::default();
        let mut decode_wait_set = DECODE_WAIT_MAX;
        loop {
            if stop.load(Ordering::Relaxed) {
                if !started && !startup.is_empty() {
                    let _ = playback.write(&apply_playback_gain(&startup, call.focused()), 0);
                }
                return Ok(true);
            }
            let relay = subscription.serving_link().is_some_and(|link| link.sample.relayed);
            // A fresh attempt gets the full window before its first frame: the 500 ms window after a
            // path change is for noticing a stream that went quiet, and a resubscribe needs longer
            // than that to deliver anything, so it used to end every retry before audio could arrive.
            let mut routine_backstop = false;
            let window = if paused {
                // A long silence is ordinary. Only a dead link ends the attempt
                // (the connection closed, or has no path), or this backstop.
                if peer_conn.as_ref().is_some_and(link_dead) {
                    std::time::Duration::ZERO
                } else {
                    routine_backstop = true;
                    pause_backstop()
                }
            } else if first_frame_seen {
                stall_window(leg.kicked(call), relay, attempt_started)
            } else {
                stall_window(leg.kicked(call), relay, attempt_started).max(normal_stall_window(relay))
            };
            if last_frame.elapsed() >= window {
                let open_paths = peer_conn.as_ref().map(|conn| conn.paths().len());
                let no_path = open_paths == Some(0);
                let conn_closed = peer_conn.as_ref().is_some_and(|conn| conn.close_reason().is_some());
                redial = leg.stalled(paused, no_path, conn_closed);
                tracing::warn!(
                    attempt,
                    decoded = *decoded_total,
                    media_secs = media_samples as f64 / (48_000.0 * input.channels as f64),
                    stall_secs = last_frame.elapsed().as_secs_f64(),
                    stalls_in_row = leg.stalls_in_row,
                    paused,
                    open_paths,
                    no_path,
                    conn_closed,
                    redial,
                    "subscribe stalled: no frames within the window; treating as early track end"
                );
                // The pause backstop on a live link is a routine refresh of
                // a silent talker's subscription, not an outage: the call
                // still reads as playing (the bar's 1 s tick caught the
                // ~0.2 s blip as "Reconnecting…"). If the refresh fails, its
                // setup says reconnecting.
                leg.refresh = routine_backstop;
                if !leg.refresh {
                    call.set_sub_state(SUB_RECONNECTING);
                }
                #[cfg(test)]
                if leg.refresh {
                    PAUSE_REFRESHES.fetch_add(1, Ordering::Relaxed);
                }
                return Err(anyhow::anyhow!(SubscribeEndError::Transient));
            }
            // Rendition choice: re-checked every 500 ms against the catalog, what this side can
            // decode now, and the network. A change opens the new track alongside the old one.
            if last_choice.elapsed() >= CHOICE_EVERY {
                last_choice = std::time::Instant::now();
                let losses = consumer.losses();
                let loss = incoming_loss.read(
                    last_choice,
                    consumer.stats().decoded,
                    losses.recovered + losses.concealed,
                );
                policy.sample(last_choice, loss, signals.borrow().delivery_bps);
                let Some(catalog) = remote.catalog().borrow().clone() else {
                    continue;
                };
                // Other audio in the place of ours, perhaps in another layout:
                // playback opens again for it, not a switch alongside.
                if offer_replaced(&offered, &catalog, &current) {
                    return Err(leg.replaced(&current, attempt));
                }
                let renditions = audio_renditions(&catalog);
                // Rest after a failed opening only while the playing track is
                // still offered.
                let rested = last_choice >= open_after || !renditions.iter().any(|r| r.name == current.name);
                let want = (opening.is_none() && rested)
                    .then(|| policy.choose(&renditions, preferred.as_deref(), |rendition| leg.can_decode(rendition)))
                    .flatten()
                    .filter(|want| want.name != current.name)
                    .cloned();
                if let Some(want) = want {
                    tracing::info!(target: "idfon.media", from = %current.codec, to = %want.codec,
                        constrained = policy.constrained(), "audio rendition switch: opening");
                    opening = Some(Box::pin(open_beside(
                        broadcast.clone(),
                        Want {
                            rendition: want,
                            offer: catalog,
                        },
                        decode.clone(),
                        input.channels,
                        playhead.clone(),
                    )));
                }
            }
            let rtt = subscription
                .serving_link()
                .and_then(|link| link.sample.rtt.or(link.sample.min_rtt));
            let wait = decode_wait.wait_for(&current.codec, playout_handle.as_ref().map(|h| h.target()), rtt);
            if wait != decode_wait_set {
                consumer.set_max_delay(wait);
                decode_wait_set = wait;
            }
            let step = tokio::select! {
                opened = async { opening.as_mut().expect("guarded").await }, if opening.is_some() => {
                    opening = None;
                    match opened {
                        (want, Opened::Ready(next, first)) => Step::Switch(want, next, first),
                        (want, failed) => {
                            leg.not_opened(&want, &failed);
                            open_after = std::time::Instant::now() + opening_rest;
                            opening_rest = (opening_rest * 2).min(OPENING_REST_MAX);
                            continue;
                        }
                    }
                }
                read = tokio::time::timeout(std::time::Duration::from_millis(200), next_read(&mut consumer)) => match read {
                    Ok(Ok(Some(Next::Paused))) => {
                        if !paused {
                            tracing::debug!(target: "idfon.media", attempt, "publisher paused (silent talker)");
                            playback.set_paused(true);
                            crate::health::note_pause(call.id);
                            if let Some(link) = leg.link.as_ref() {
                                link.silent.store(true, Ordering::Relaxed);
                                link.pauses.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        paused = true;
                        // A declared pause: the link delivers, and a silent
                        // far side is a call that plays, not one connecting.
                        call.set_sub_state(SUB_PLAYING);
                        leg.paused = true;
                        leg.delivered();
                        last_frame = std::time::Instant::now();
                        continue;
                    }
                    Ok(Ok(Some(Next::Frame(frame)))) => Step::Frame(frame),
                    Ok(Ok(None)) => Step::Ended(None),
                    Ok(Err(err)) => Step::Ended(Some(err)),
                    Err(_) => continue,
                },
            };
            let (switched, frame) = match step {
                Step::Frame(frame) => (None, frame),
                Step::Switch(want, next, first) => (Some((want, next)), first),
                Step::Ended(error) => {
                    let fault = error.as_ref().is_some_and(codec_fault);
                    if let Some(error) = error.as_ref().filter(|_| fault && current.codec == "liquid") {
                        // The next choice is without LiquidCodec once it has
                        // failed enough on this leg.
                        leg.liquid_failed(error);
                    }
                    match after_track_end(leg, opening.take(), fault, &mut catalog_watch, &offered, &current, stop)
                        .await
                    {
                        AfterEnd::Replaced => return Err(leg.replaced(&current, attempt)),
                        AfterEnd::Switch(want, next, first) => (Some((want, next)), first),
                        AfterEnd::Over => {
                            if let Some(error) = error {
                                return Err(error.into());
                            }
                            // Normal only if the caller stopped it; otherwise
                            // the holder is still publishing and this is a transient break.
                            let media_secs = media_samples as f64 / (48_000.0 * input.channels as f64);
                            tracing::warn!(
                                attempt,
                                decoded = decoded_total,
                                media_secs,
                                wall_secs = capture_started.elapsed().as_secs_f64(),
                                "subscribe track ended early"
                            );
                            return Err(anyhow::anyhow!(SubscribeEndError::Transient));
                        }
                    }
                }
            };
            if let Some((want, next)) = switched {
                // Measured from this offer now: against the attempt's first
                // one, a track that came later reads as "replaced", and the
                // leg subscribed all over again half a second after moving
                // to it.
                offered = want.offer;
                let want = want.rendition;
                tracing::info!(target: "idfon.media", from = %current.codec, to = %want.codec,
                    "audio rendition switch: cut over");
                let floor = if want.codec == "liquid" {
                    std::time::Duration::from_millis(LIQUID_PLAYOUT_FLOOR_MS)
                } else {
                    std::time::Duration::ZERO
                };
                // Go on where the old track stopped. A codec that needs more
                // audio queued than there is takes the difference from what
                // was just played: heard twice (at most the floor), where it
                // would otherwise be a dropout a little longer than that. In
                // a pause there is nothing to bridge, and nothing to repeat.
                let short = if paused {
                    std::time::Duration::ZERO
                } else {
                    floor.saturating_sub(playback.buffered())
                };
                heard_until = expected_pts_us.map(|until| until.saturating_sub(short.as_micros()));
                if let Some(handle) = playout_handle.as_ref() {
                    handle.set_floor(floor);
                }
                *lock(&call.incoming_codec) = Some(want.codec.clone());
                consumer = *next;
                decode_wait_set = DECODE_WAIT_MAX;
                losses_seen = moq_audio::decode::Losses::default();
                incoming_loss.reset();
                current = want;
                opening_rest = CHOICE_EVERY;
            }
            last_frame = std::time::Instant::now();
            if current.codec == "liquid" {
                leg.liquid_decoded(last_frame);
            }
            let Some(frame) = unheard(&mut heard_until, frame, input.channels) else {
                continue;
            };
            if paused {
                playback.set_paused(false);
                if let Some(link) = leg.link.as_ref() {
                    link.silent.store(false, Ordering::Relaxed);
                }
            }
            paused = false;
            leg.paused = false;
            if !first_frame_seen {
                first_frame_seen = true;
                leg.delivered();
                tracing::info!(
                    target: "idfon.media",
                    attempt,
                    elapsed_ms = attempt_started.elapsed().as_millis() as u64,
                    codec = %current.codec,
                    "first audio frame of attempt"
                );
            }
            // Frames flow again: the foreground kick has done its job.
            leg.answer_kick(call);
            let decoded = AUDIO_FRAMES_DECODED.fetch_add(1, Ordering::Relaxed) + 1;
            *decoded_total = decoded as usize;
            let arrived = std::time::Instant::now();
            let arrival_us = capture_started.elapsed().as_micros();
            let arrival_gap_us = last_arrival
                .map(|last: std::time::Instant| arrived.duration_since(last).as_micros())
                .unwrap_or(0);
            let pts_us = frame.timestamp.as_micros().unwrap_or(0);
            let media_gap_us = expected_pts_us
                .map(|expected| pts_us.saturating_sub(expected))
                .unwrap_or(0);
            let frame_samples = frame.data.len() / 4;
            let pts_gap_us = frame_pts_gap_us(frame.data.as_ref(), input.channels);
            expected_pts_us = Some(pts_us + pts_gap_us);
            playhead.store((pts_us + pts_gap_us) as u64, Ordering::Relaxed);
            last_arrival = Some(arrived);
            // Per-call quality record: one fold tick per decoded frame (§C1).
            crate::health::note_frame(call.id, pts_us as u64, pts_gap_us as u64);
            let losses = consumer.losses();
            crate::health::note_losses(
                call.id,
                losses.recovered.saturating_sub(losses_seen.recovered),
                losses.concealed.saturating_sub(losses_seen.concealed),
                losses.gaps.saturating_sub(losses_seen.gaps),
            );
            losses_seen = losses;
            // Dropouts the listener heard: playout ran dry outside a declared
            // pause. One line each, so a call's log lines them up against
            // video rung changes and path events.
            let trouble = playback.take_trouble();
            for (_, quiet) in &trouble.starvations {
                tracing::info!(
                    target: "quality",
                    call = call.id,
                    attempt,
                    quiet_ms = quiet.as_millis() as u64,
                    buffered_ms = playback.buffered().as_millis() as u64,
                    "audio starved"
                );
                if !group_leg {
                    crate::call_quality::note(call, last_frame, |quality| quality.audio_dry(last_frame, *quiet));
                }
            }
            crate::health::note_playout_trouble(call.id, &trouble);
            media_samples += frame_samples;
            if let Some(timing) = timing.as_deref_mut() {
                timing.push_str(&format!(
                    "{decoded},{arrival_us},{arrival_gap_us},{pts_us},{media_gap_us},{frame_samples},{:.2}\n",
                    playback.buffered().as_secs_f64() * 1_000.0
                ));
            }
            if !started {
                startup.extend_from_slice(&frame.data);
                if startup.len() / 4 < startup_prebuffer_frames * input.channels as usize {
                    continue;
                }
                playback.write(&apply_playback_gain(&startup, call.focused()), pts_us as u64)?;
                crate::health::note_playout(call.id, playback.buffered());
                // What is buffered ends with this frame: its end plays once
                // the buffer drains.
                if anchors_video {
                    av((pts_us + pts_gap_us) as u64, playback.buffered());
                }
                startup.clear();
                started = true;
            } else {
                // NetEq-style shrink: the sink parks ahead-writes and never
                // drains back on its own, so discard down to the playout
                // target instead of ratcheting delay after every stall.
                // Trim only genuine overflow: above the adaptive target
                // ceiling plus a burst. A tighter cap (80 ms until
                // 2026-11-04) pulled the buffer back under the cellular
                // arrival bursts it had just absorbed, which clicked.
                const SINK_TARGET_LATENCY: f64 = 0.40;
                let buffered = playback.buffered().as_secs_f64();
                let mut data = frame.data.as_ref();
                if buffered > SINK_TARGET_LATENCY && data.len() >= 4 {
                    // Drop whole frames only: a half frame would swap the
                    // channels of every later sample on a stereo call.
                    let mut excess_samples =
                        (((buffered - SINK_TARGET_LATENCY) * 48_000.0) as usize).min(data.len() / 4);
                    excess_samples -= excess_samples % input.channels as usize;
                    data = &data[excess_samples * 4..];
                }
                playback.write(&apply_playback_gain(data, call.focused()), pts_us as u64)?;
                crate::health::note_playout(call.id, playback.buffered());
                // Anchored at the end of what was written (a trim only cut
                // its front): that end plays once the buffer drains. The
                // start of the write would be one frame early, since the
                // buffer includes it (video waited ~20 ms too long).
                if anchors_video {
                    av((pts_us + pts_gap_us) as u64, playback.buffered());
                }
            }
            // Audio has reached the sink: the call is audible again.
            call.set_sub_state(SUB_PLAYING);
            if let Some(samples) = samples.as_deref_mut() {
                for chunk in frame.data.as_chunks::<4>().0 {
                    samples.push(f32::from_le_bytes(*chunk));
                }
            }
        }
    };
    // Its LiquidCodec decodes run inline here: they belong to this call's record.
    let result = crate::health::in_call(call.id, res).await;
    // Without a network the session stays until there is one: closed now, a
    // video watch would dial at once, into nothing.
    leg.cut_off = result.is_err() && offline(&session.endpoint);
    if result.is_err() && redial && !leg.cut_off {
        if let Some(peer_session) = used_session.take() {
            tracing::info!(
                target: "idfon.media",
                attempt,
                peer = %peer_session.peer().fmt_short(),
                elapsed_ms = attempt_started.elapsed().as_millis() as u64,
                "subscribe attempt ended early; closing its session so the retry redials"
            );
            peer_session.close(moq_net::SessionError::Cancel.into());
            peer_session
                .connection()
                .close(0u32.into(), b"subscribe stalled; redialing");
        }
    } else if result.is_err() {
        tracing::info!(
            target: "idfon.media",
            attempt,
            elapsed_ms = attempt_started.elapsed().as_millis() as u64,
            "subscribe attempt ended early; resubscribing on the same session"
        );
    }
    result
}

/// How long a declared pause may last before the attempt is rebuilt anyway:
/// a backstop for a link that died without closing. On a live link the
/// rebuild is a routine refresh the call UI never sees ([`LegRetry::refresh`]).
const PAUSE_BACKSTOP: std::time::Duration = std::time::Duration::from_secs(30);

/// [`PAUSE_BACKSTOP`], or the shorter one a test set (`tests::ShortBackstop`).
fn pause_backstop() -> std::time::Duration {
    #[cfg(test)]
    {
        let ms = PAUSE_BACKSTOP_TEST_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return std::time::Duration::from_millis(ms);
        }
    }
    PAUSE_BACKSTOP
}

/// A test's pause backstop in ms; 0 for [`PAUSE_BACKSTOP`].
#[cfg(test)]
// carried-state: scope=test, ends=ShortBackstop::drop sets it back to 0
static PAUSE_BACKSTOP_TEST_MS: AtomicU64 = AtomicU64::new(0);

/// Routine refreshes at the pause backstop, for the test that checks the
/// call reads as playing through them.
#[cfg(test)]
// carried-state: scope=test, ends=never reset; the test reads it as a delta
static PAUSE_REFRESHES: AtomicU64 = AtomicU64::new(0);

/// Whether a call connection is dead: closed, or left with no open path.
///
/// WARNING: Regression Zone. Until 2026-12-11 the link also counted as dead
/// when the selected path closed and no other was selected since. That says
/// nothing: iroh selects a path and abandons it within a millisecond while the
/// connection keeps other open paths and keeps delivering, and when a
/// connection has no path for the address iroh selects, it clears the
/// selection without an event (one phone's connection had none for 18 s of a
/// working call). With the talker in a declared pause (window zero on a dead
/// link), a live attempt ended the moment the next pause marker arrived, and
/// the redial's own first attempt was ended 55 ms in the same way: a
/// two-iPhone call lost 3 s of audio (2026-12-11). Never read the selection
/// here. A connection rarely reaches no path at all (noq refuses to close the
/// last one locally; when the peer abandons it, noq closes the connection
/// about 3 s later), so this is close to "closed"; a dead peer during a pause
/// is found by the connection's idle timeout or [`PAUSE_BACKSTOP`]. Check:
/// `a_closed_selected_path_is_not_a_dead_link`; on a device call, no
/// `subscribe stalled … no_path=true` line with `open_paths=Some(n)`, n > 0.
fn link_dead(conn: &iroh::endpoint::Connection) -> bool {
    dead_link(conn.close_reason().is_some(), conn.paths().len())
}

fn dead_link(closed: bool, open_paths: usize) -> bool {
    closed || open_paths == 0
}

/// What the live read loop gets next.
enum Next {
    Frame(AudioFrame),
    /// The publisher stopped its encoder (`Read::End`): a voice encode's
    /// declared silence, or a pause. Nothing arrives until it resumes.
    Paused,
}

/// The next decoded frame or declared pause; `Read::Gap` is skipped. `None`
/// when the track ends.
async fn next_read(consumer: &mut moq_audio::decode::Consumer) -> Result<Option<Next>, moq_audio::Error> {
    loop {
        match consumer.read().await? {
            Some(moq_audio::decode::Read::Frame(frame)) => return Ok(Some(Next::Frame(frame))),
            Some(moq_audio::decode::Read::End { .. }) => return Ok(Some(Next::Paused)),
            Some(_) => continue,
            None => return Ok(None),
        }
    }
}

/// The next decoded frame, skipping the track-boundary events (`Read::Gap`,
/// `Read::End`) the old consumer folded into its frame stream. `None` when the
/// track ends.
async fn next_frame(consumer: &mut moq_audio::decode::Consumer) -> Result<Option<AudioFrame>, moq_audio::Error> {
    loop {
        match consumer.read().await? {
            Some(moq_audio::decode::Read::Frame(frame)) => return Ok(Some(frame)),
            Some(_) => continue,
            None => return Ok(None),
        }
    }
}

/// Expected pts gap in µs for one frame: f32 samples at 48 kHz over `channels`.
fn frame_pts_gap_us(data: &[u8], channels: u32) -> u128 {
    (data.len() / 4) as u128 * 1_000_000 / (48_000 * channels as u128)
}

/// Stop the call's listen legs (its publication keeps running) and forget its
/// audio preference. No-op for an unknown call.
#[ffi_export]
pub fn media_live_unsubscribe(call: u64) {
    if let Some(call) = lookup(call) {
        unsubscribe(&call);
    }
}

fn unsubscribe(call: &MediaCall) {
    drain_legs(call);
    *lock(&call.incoming_codec) = None;
    *lock(&call.audio_preference) = None;
    release_playback_if_idle();
    call.set_sub_state(SUB_IDLE);
}

/// Stop every listen leg of `call` (one in a 1:1 call, one per member in a
/// group call) and forget its group members.
fn drain_legs(call: &MediaCall) {
    let legs: Vec<Subscriber> = {
        let mut state = call.state();
        let legs = state.subscribers.drain().map(|(_, leg)| leg).collect();
        call.sync_audience(&state);
        legs
    };
    for leg in legs {
        stop_subscriber(leg);
    }
    lock(&call.group_peers).clear();
    crate::video::unwatch_all(call);
}

/// Drop the mixer and the bundled playback engine once no call listens.
fn release_playback_if_idle() {
    release_mixer_if_idle();
    let listening = calls().values().any(|call| !call.state().subscribers.is_empty());
    if !listening {
        PLAYBACK_CONTROL.lock().unwrap().take();
        PLAYBACK_ENGINE.lock().unwrap().take();
    }
}

/// Add one remote member to the call (group call, docs/group-live-chat.md G0):
/// subscribe to `ticket`'s publisher without ending the call's other legs.
/// `addrs` is the member's dial address JSON, as for
/// `media_live_subscribe_with_addrs` (empty when unknown). Every member's
/// audio plays through one mix.
///
/// Returns 0 on success, 1 for an unknown call, a bad ticket or no media
/// plane, 2 when the member is already in the call, 3 when the call is full
/// (12 people).
#[ffi_export]
pub fn media_live_add_member(call: u64, ticket: char_p::Ref<'_>, addrs: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let Ok(ticket) = ticket.to_str().parse::<BroadcastTicket>() else {
        return 1;
    };
    let peer = ticket.peer();
    {
        let state = call.state();
        if state.subscribers.contains_key(&peer) {
            return 2;
        }
        if state.subscribers.len() >= MAX_REMOTE_MEMBERS {
            return 3;
        }
    }
    let addrs = addrs.to_str();
    let addr = (!addrs.is_empty()).then(|| known_addr(&ticket, addrs)).flatten();
    let plane = match tokio_executor(plane(&call.identity())) {
        Ok(plane) => plane,
        Err(err) => {
            call.set_error(Some(format!("{err:#}")));
            return 1;
        }
    };
    lock(&call.group_peers).insert(peer);
    tracing::info!(target: "idfon.media", call = call.id, peer = %peer.fmt_short(), "group member added");
    if call.sub_state.load(Ordering::Relaxed) == SUB_IDLE {
        call.set_sub_state(SUB_CONNECTING);
    }
    start_listen_leg(&call, plane, ticket, addr)
}

/// Remove one remote member from the call: stop its leg and drop it from the
/// mix. The others keep playing. `peer` is the member's broadcast ticket (as
/// the room roster carries it) or its endpoint id (hex). Returns 0, or 1 for
/// an unknown call or when no such member is in it.
#[ffi_export]
pub fn media_live_remove_member(call: u64, peer: char_p::Ref<'_>) -> u8 {
    let Some(call) = lookup(call) else {
        return 1;
    };
    let text = peer.to_str();
    let Some(peer) = text
        .parse::<BroadcastTicket>()
        .map(|ticket| ticket.peer())
        .ok()
        .or_else(|| text.parse::<EndpointId>().ok())
    else {
        return 1;
    };
    let leg = {
        let mut state = call.state();
        let leg = state.subscribers.remove(&peer);
        call.sync_audience(&state);
        leg
    };
    let Some(leg) = leg else {
        return 1;
    };
    stop_subscriber(leg);
    lock(&call.group_peers).remove(&peer);
    // After its leg (and the leg's marks reader) stopped: a member who left
    // stayed listed until the call closed.
    call.ink.left(&peer);
    crate::video::unwatch(&call, &peer);
    tracing::info!(target: "idfon.media", call = call.id, peer = %peer.fmt_short(), "group member removed");
    release_mixer_if_idle();
    0
}

/// Members of this group call whose link has been down for
/// [`LEG_LOST_AFTER`] (20 s): a JSON array of their broadcast tickets (as the
/// room roster carries them). Each down spell is reported once; a member is
/// reported again only after its link came back up and went down again. The
/// app passes each to `room.call.peer_lost`. `[]` for an unknown call. Cheap;
/// poll it with the levels.
#[ffi_export]
pub fn media_live_take_lost_members(call: u64) -> char_p::Box {
    let lost: Vec<String> = match lookup(call) {
        Some(call) => {
            let now = mono_ms();
            let state = call.state();
            state
                .subscribers
                .values()
                .filter(|leg| leg.link.take_lost(now, LEG_LOST_AFTER))
                .map(|leg| leg.link.ticket.clone())
                .collect()
        }
        None => Vec::new(),
    };
    serde_json::to_string(&lost)
        .unwrap_or_else(|_| "[]".into())
        .try_into()
        .unwrap_or_else(|_| char_p::new("[]"))
}

/// Each remote member's audio level in this call, for speaking indicators:
/// JSON `{"<broadcast ticket>": level}` (the ticket the room roster carries),
/// level a smoothed RMS in 0..1 (speech is roughly 0.02 and up; 0 while the
/// call is on hold). Empty `{}` without a shell mix (the device fallback keeps
/// no levels) or for an unknown call. Cheap; poll it from the call UI.
#[ffi_export]
pub fn media_live_member_levels(call: u64) -> char_p::Box {
    let levels: serde_json::Map<String, serde_json::Value> = match lookup(call) {
        Some(call) => MIXER
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .map(|mixer| {
                mixer
                    .levels(call.id)
                    .into_iter()
                    .map(|(label, level)| (label, serde_json::json!((level * 1000.0).round() / 1000.0)))
                    .collect()
            })
            .unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    serde_json::Value::Object(levels)
        .to_string()
        .try_into()
        .unwrap_or_else(|_| char_p::new("{}"))
}

/// How loud the call's speech is now, whoever speaks: the louder of what this
/// side sends (0 while muted or on hold) and what it hears, a smoothed RMS in
/// 0..1 (speech is roughly 0.02 and up). 0 for an unknown call. For one
/// indicator that moves while anyone talks; who talks is
/// `media_live_member_levels`. Cheap; poll it from the call UI.
#[ffi_export]
pub fn media_live_speech_level(call: u64) -> f32 {
    let Some(call) = lookup(call) else {
        return 0.0;
    };
    let heard = MIXER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_ref()
        .map(|mixer| mixer.levels(call.id))
        .unwrap_or_default();
    heard
        .into_iter()
        .map(|(_, level)| level)
        .fold(call.capture.mic_level(std::time::Instant::now()), f32::max)
}

/// CoreVideo capture is BGRA; `Surface::rgba` reads red first. Feeding BGRA
/// straight in swaps red and blue, which encodes as blue skin on the wire.
fn bgra_to_rgba(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

/// Camera frames pushed so far (`media_video_push_frame`), every call's.
pub(crate) fn video_frames_pushed() -> u64 {
    VIDEO_FRAMES_PUSHED.load(Ordering::Relaxed)
}

/// One camera frame: `width` x `height` BGRA pixels. The camera is one
/// device: the frame reaches every focused call whose camera is on
/// (`media_live_set_video_enabled`).
///
/// `pts_ms` is the frame's capture time; `source` names what captured it.
/// Give a new `source` whenever the frames start coming from another capture
/// (a camera session started or rebuilt, the other camera, the screen):
/// each source's timestamps are mapped to the call's timeline on their own
/// ([`VideoPtsClock`]).
///
/// # Safety
///
/// `data` is NULL or valid for `len` reads.
#[ffi_export]
pub unsafe fn media_video_push_frame(data: *const u8, len: usize, width: u32, height: u32, pts_ms: u64, source: u32) {
    if data.is_null() || width == 0 || height == 0 || len < width as usize * height as usize * 4 {
        return;
    }
    push_pixels(width, height, pts_ms, source, || {
        let mut pixels = unsafe { std::slice::from_raw_parts(data, width as usize * height as usize * 4) }.to_vec();
        bgra_to_rgba(&mut pixels);
        Pixels::Rgba(pixels)
    });
}

/// Park one camera frame for every call that sends video someone watches.
/// `pixels` runs only when there is one: a camera on in a room nobody shows
/// costs no copy here, and the pump would drop the frame anyway.
fn push_pixels(width: u32, height: u32, pts_ms: u64, source: u32, pixels: impl FnOnce() -> Pixels) {
    VIDEO_FRAMES_PUSHED.fetch_add(1, Ordering::Relaxed);
    let targets: Vec<Arc<Capture>> = calls()
        .values()
        .filter(|call| call.capture.sending_video() && !call.capture.video_paused() && call.capture.watched())
        .map(|call| call.capture.clone())
        .collect();
    let Some((last, rest)) = targets.split_last() else {
        return;
    };
    let now = std::time::Instant::now();
    let pixels = pixels();
    for capture in rest {
        capture.park_frame(width, height, pixels.clone(), pts_ms, source, now);
    }
    last.park_frame(width, height, pixels, pts_ms, source, now);
}

/// [`media_video_push_frame`] for a camera that delivers 4:2:0 planes, as
/// Android's do (`YUV_420_888`, full range BT.601): no trip through RGB.
///
/// `y`, `u` and `v` are the planes with their readable lengths; `y_stride`
/// and `uv_stride` are bytes from one row to the next; `uv_step` is 1 for
/// planar chroma and 2 for interleaved (`u` and `v` then point into the same
/// plane, a byte apart). An odd width or height loses its last column or
/// row. A frame whose planes are too short for its size is dropped.
///
/// # Safety
///
/// `y`, `u` and `v` are NULL or valid for their lengths' reads.
#[ffi_export]
#[allow(clippy::too_many_arguments, reason = "a C entry: three planes and their layout")]
pub unsafe fn media_video_push_yuv(
    y: *const u8,
    y_len: usize,
    y_stride: usize,
    u: *const u8,
    u_len: usize,
    v: *const u8,
    v_len: usize,
    uv_stride: usize,
    uv_step: usize,
    width: u32,
    height: u32,
    pts_ms: u64,
    source: u32,
) {
    let (width, height) = (width & !1, height & !1);
    if y.is_null() || u.is_null() || v.is_null() || width == 0 || height == 0 {
        return;
    }
    let planes = Planes {
        y: unsafe { std::slice::from_raw_parts(y, y_len) },
        y_stride,
        u: unsafe { std::slice::from_raw_parts(u, u_len) },
        v: unsafe { std::slice::from_raw_parts(v, v_len) },
        uv_stride,
        uv_step,
    };
    if !planes.hold(width as usize, height as usize) {
        return;
    }
    push_pixels(width, height, pts_ms, source, || {
        Pixels::I420(planes.pack(width as usize, height as usize))
    });
}

/// A camera's 4:2:0 planes with their row padding (`media_video_push_yuv`).
#[derive(Clone, Copy)]
struct Planes<'a> {
    y: &'a [u8],
    y_stride: usize,
    u: &'a [u8],
    v: &'a [u8],
    uv_stride: usize,
    uv_step: usize,
}

impl Planes<'_> {
    /// Whether every row of a `width` x `height` picture (both even) is there.
    /// The last row may end at its last sample, without its padding.
    fn hold(&self, width: usize, height: usize) -> bool {
        let (half_w, half_h) = (width / 2, height / 2);
        let covers = |len: usize, stride: usize, rows: usize, row: usize| {
            stride >= row
                && (rows - 1)
                    .checked_mul(stride)
                    .and_then(|start| start.checked_add(row))
                    .is_some_and(|end| len >= end)
        };
        matches!(self.uv_step, 1 | 2)
            && covers(self.y.len(), self.y_stride, height, width)
            && [self.u.len(), self.v.len()]
                .into_iter()
                .all(|len| covers(len, self.uv_stride, half_h, (half_w - 1) * self.uv_step + 1))
    }

    /// The picture as packed I420. Call only when [`Self::hold`] says so.
    fn pack(&self, width: usize, height: usize) -> Vec<u8> {
        let (half_w, half_h) = (width / 2, height / 2);
        let mut out = Vec::with_capacity(width * height * 3 / 2);
        for row in 0..height {
            out.extend_from_slice(&self.y[row * self.y_stride..][..width]);
        }
        for plane in [self.u, self.v] {
            for row in 0..half_h {
                let line = &plane[row * self.uv_stride..];
                if self.uv_step == 1 {
                    out.extend_from_slice(&line[..half_w]);
                } else {
                    out.extend(line.iter().step_by(2).take(half_w));
                }
            }
        }
        out
    }
}

/// Nonzero samples waiting in the calls' capture queues (a capture probe).
#[ffi_export]
pub fn media_audio_probe(_duration_ms: u64) -> usize {
    calls()
        .values()
        .map(|call| {
            call.capture
                .audio_queue()
                .lock()
                .map(|queue| queue.iter().filter(|sample| sample.abs() > 0.001).count())
                .unwrap_or(0)
        })
        .sum()
}
#[ffi_export]
pub fn media_audio_input_count() -> usize {
    tokio_executor(async {
        moq_audio::capture::devices()
            .await
            .map(|devices| devices.len())
            .unwrap_or(0)
    })
}
#[ffi_export]
pub fn media_audio_output_count() -> usize {
    tokio_executor(async {
        moq_audio::playback::devices()
            .await
            .map(|devices| devices.len())
            .unwrap_or(0)
    })
}
#[ffi_export]
pub fn media_audio_set_volume(percent: u8) -> u8 {
    let value = percent.min(100);
    VOLUME.store(value, Ordering::Relaxed);
    if let Some(control) = PLAYBACK_CONTROL.lock().unwrap().as_ref() {
        control.set_volume(value as f32 / 100.0);
    }
    0
}
/// Set the Opus voice bitrate per channel calls open their encoders at
/// (bits per second, 8,000 to 510,000): a user setting ([`BITRATE`]), for
/// calls that publish from now on. Returns 0, or 1 out of range.
#[ffi_export]
pub fn media_audio_set_bitrate(bitrate: u32) -> u8 {
    if !(8_000..=510_000).contains(&bitrate) {
        return 1;
    }
    BITRATE.store(bitrate as u64, Ordering::Relaxed);
    0
}

/// Flip in-band FEC on every call's live audio track (docs/media-adaptation.md §B2.4).
///
/// The degradation ladder's stereo step calls this: stereo on is quality
/// mode (FEC off, the LBRR copy would couple the channels), auto stereo-off
/// is resilience mode (FEC on, the measured recovery win is mono speech).
/// `fec` on selects the `inband` redundancy mode; off returns to the
/// automatic split ([`redundancy_for`]). The mode lasts while a call is
/// open: the last call's close sets it back to automatic. Only a call whose
/// Opus encoding the change moves is rebuilt: a rebuild restarts the
/// encoder, and the app sets the mode on every call start, which used to
/// rebuild every call's track (the new call's just after its publish) for
/// nothing. Returns 0 on
/// success, 1 when no call has a live audio track (or a rebuild failed).
///
/// Each call's track is compared with what it was built with
/// (`MediaCall::audio_redundancy`), not with the last setting: a rebuild
/// that failed leaves the track on its old mode, and the next call of this
/// entry, the same mode or not, tries it again.
#[ffi_export]
pub fn media_audio_set_fec(fec: u8) -> u8 {
    let mode = if fec != 0 { redundancy::INBAND } else { redundancy::AUTO };
    REDUNDANCY.store(mode, Ordering::Relaxed);
    let mut ok = false;
    for call in every_call() {
        let Some(config) = lock(&call.live_config).clone().filter(|config| config.audio) else {
            continue;
        };
        let want = opus_redundancy(mode, config.codec, config.channels, config.video);
        let have = call.applied_redundancy();
        if have == Some(want) {
            ok = true;
            continue;
        }
        tracing::info!(target: "idfon.media", call = call.id, ?have, ?want, "audio redundancy differs: rebuilding the track");
        if rebuild_audio_track(&call, mode) {
            ok = true;
        } else {
            tracing::warn!(target: "idfon.media", call = call.id, "audio track rebuild failed; the next set tries again");
        }
    }
    u8::from(!ok)
}

/// The redundancy mode override `mode` gives a call's Opus rendition, if
/// the call has one: the only encoding the mode changes (LiquidCodec carries
/// its own redundancy, PCM none). Follows [`call_renditions`]: an Opus
/// call's first rendition, a LiquidCodec call's Opus alternate.
fn opus_redundancy(mode: u8, codec: AudioCodec, channels: u32, video: bool) -> Option<u8> {
    matches!(codec, AudioCodec::Opus | AudioCodec::Liquid)
        .then(|| redundancy_for(mode, AudioCodec::Opus, channels, video))
}

/// The calls whose audio track was rebuilt, in order, for the test that
/// checks only changed ones are.
#[cfg(test)]
// carried-state: scope=test, ends=never cleared; tests count only their own call's handle, and handles never repeat
static AUDIO_REBUILT: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Replace the call's live audio track with one built from
/// [`call_options`] with redundancy override `redundancy`. Replacing restarts the encoder, which the ladder's
/// channel change costs anyway. Runs inside the shared executor: the shells
/// call the FFI entries from bare threads (Swift `Task.detached`), where tokio
/// timers panic with "there is no reactor running" — `into_source` builds a
/// time-based stream. Returns whether the call had a live audio track.
fn rebuild_audio_track(call: &MediaCall, redundancy: u8) -> bool {
    let Some(config) = lock(&call.live_config).clone().filter(|config| config.audio) else {
        return false;
    };
    replace_audio(call, &config, redundancy)
}

/// Replace the call's live audio with `config`'s ([`rebuild_audio_track`],
/// `media_live_switch_audio`); false leaves what was there.
fn replace_audio(call: &MediaCall, config: &LiveConfig, redundancy: u8) -> bool {
    let LiveConfig {
        video,
        push_audio,
        file_audio,
        codec,
        sample_rate,
        channels,
        ..
    } = config.clone();
    tokio_executor(async move {
        let alternate = call.audio_alternate.load(Ordering::Relaxed);
        let Ok(renditions) = call_renditions(redundancy, codec, sample_rate, channels, video, alternate) else {
            return false;
        };
        let liquid = renditions.iter().any(|options| options.codec == AudioCodec::Liquid);
        // The shell queue is shared across replaces, so a push source keeps
        // whatever it holds; a device source re-opens.
        let capture: Box<dyn AudioCapture> = if push_audio {
            Box::new(ShellAudioCapture {
                call: call.id,
                capture: call.capture.clone(),
                sample_rate,
                channels,
            })
        } else if let Some(path) = file_audio {
            match FileAudioCapture::open(&path, false).await {
                Ok(capture) => Box::new(capture),
                Err(_) => return false,
            }
        } else {
            Box::new(DeviceAudioCapture::new(None))
        };
        let source = capture.into_source();
        let abr = opus_abr_target(&renditions);
        let state = call.state();
        let Some(publication) = state.publication.as_ref() else {
            return false;
        };
        if publication
            .broadcast()
            .set_audio_renditions(source, audio_renditions_of(renditions))
            .is_err()
        {
            return false;
        }
        drop(state);
        call.sends_liquid.store(liquid, Ordering::Relaxed);
        call.set_applied_redundancy(opus_redundancy(redundancy, codec, channels, video));
        #[cfg(test)]
        lock(&AUDIO_REBUILT).push(call.id);
        // The replaced encoders start at their configured rates: restart ABR from there.
        match abr {
            Some((rendition, total, channels)) => {
                crate::abr::start(call.id, rendition, total, channels);
            }
            None => crate::abr::stop(call.id),
        }
        true
    })
}

/// Stop every call's media: publications, listen legs and incoming video.
/// The handles stay valid (and empty); close them as usual.
#[ffi_export]
pub fn media_emergency_stop() {
    for call in every_call() {
        crate::video::stop_all(&call);
        stop_live(&call);
        unsubscribe(&call);
    }
}
#[cfg(test)]
mod tests {
    use super::{
        wait_inside_target, AudioCodec, DecodeWait, VideoCodec, DECODE_WAIT_MARGIN, DECODE_WAIT_MAX, DECODE_WAIT_MIN,
        LIQUID_DECODE_WAIT, LIQUID_PLAYOUT_FLOOR_MS,
    };
    use std::sync::Arc;

    /// Direct on loopback: tests never use a public relay. The relay
    /// selection is per process, and every test here wants the same.
    fn no_relay() {
        idfon_core::relay::test_without_relay();
    }

    /// Drop the shell playback callback (and the mixer that calls it).
    fn clear_playback_cb() {
        *super::AUDIO_PLAYBACK_CB.lock().unwrap() = None;
        super::MIXER.lock().unwrap_or_else(|poison| poison.into_inner()).take();
    }

    /// A call opened for one test; closed when dropped.
    struct TestCall {
        handle: u64,
        call: Arc<super::MediaCall>,
    }

    impl TestCall {
        fn open() -> Self {
            no_relay();
            let handle = super::media_call_open(c"test".into());
            let call = super::lookup(handle).expect("just opened");
            Self { handle, call }
        }

        /// Publish the call's audio from the shell's pushes; its ticket.
        ///
        /// WARNING: Regression Zone. Never from the host's microphone: mono
        /// Opus is a voice encode, which sends nothing while its talker is
        /// silent (moq-audio's DTX gate), so in a quiet room the mic tests'
        /// subscriber got no frame and "never played" in most full-suite runs
        /// (2026-12-15). A test that needs audio pushes it ([`Talker`]).
        /// Check: no `opened microphone` line in a `cargo test -p iroh-c-ffi
        /// --lib` log.
        fn publish(&self, codec: AudioCodec, sample_rate: u32, channels: u32) -> String {
            let config = super::LiveConfig {
                audio: true,
                video: false,
                push_audio: true,
                file_audio: None,
                codec,
                sample_rate,
                channels,
            };
            super::start_live(&self.call, config).expect("publish")
        }

        /// How many remote members the call holds (listen legs).
        fn members(&self) -> usize {
            self.call.state().subscribers.len()
        }
    }

    impl Drop for TestCall {
        fn drop(&mut self) {
            super::media_call_close(self.handle);
        }
    }

    /// A shorter pause backstop for one test, back to [`super::PAUSE_BACKSTOP`]
    /// when dropped (media tests run one at a time).
    struct ShortBackstop;

    impl ShortBackstop {
        fn set(backstop: std::time::Duration) -> Self {
            super::PAUSE_BACKSTOP_TEST_MS.store(backstop.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
            Self
        }
    }

    impl Drop for ShortBackstop {
        fn drop(&mut self) {
            super::PAUSE_BACKSTOP_TEST_MS.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The shell's mic for a test call: 48 kHz tones pushed in real time
    /// until dropped, paced by a clock so the send pump never pads a gap into
    /// them. The push reaches every call sending as many channels, so it
    /// stops with its test.
    struct Talker {
        stop: Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Talker {
        /// Mono 440 Hz (RMS ~0.177, which a voice encode sends).
        fn start() -> Self {
            Self::tones(&[440.0], 0.25)
        }

        /// Stereo: 440 Hz left, 880 Hz right.
        fn stereo() -> Self {
            Self::tones(&[440.0, 880.0], 0.5)
        }

        /// One tone per channel, interleaved.
        fn tones(hz: &'static [f64], amplitude: f64) -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = stop.clone();
            let thread = std::thread::spawn(move || {
                let clock = std::time::Instant::now();
                let mut n = 0usize;
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let frame: Vec<f32> = (n..n + 960)
                        .flat_map(|i| {
                            hz.iter().map(move |hz| {
                                ((2.0 * std::f64::consts::PI * hz * i as f64 / 48_000.0).sin() * amplitude) as f32
                            })
                        })
                        .collect();
                    unsafe { super::media_audio_push_frames(frame.as_ptr(), 960, hz.len() as u32) };
                    n += 960;
                    let due = clock + std::time::Duration::from_micros(n as u64 * 1_000_000 / 48_000);
                    if let Some(wait) = due.checked_duration_since(std::time::Instant::now()) {
                        std::thread::sleep(wait);
                    }
                }
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Talker {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// One paced chunk the far side played: when, how many channels, and each side's level.
    struct Heard {
        at: std::time::Instant,
        channels: u32,
        left: f32,
        right: f32,
    }
    // carried-state: scope=test, ends=each test that reads it clears it first, under MEDIA_TEST_GUARD
    static HEARD: std::sync::Mutex<Vec<Heard>> = std::sync::Mutex::new(Vec::new());

    /// Music mode and back in a live call (`media_live_switch_audio`), heard by a real leg: LiquidCodec with Opus
    /// beside it, then stereo Opus alone, then LiquidCodec again, then two Opus layouts under one track name. The
    /// far side follows each time, in the new layout, on the subscription's own connection; the ticket never
    /// changes, and its call never reads as reconnecting.
    #[test]
    fn a_live_call_switches_its_audio_in_place() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        unsafe extern "C" fn hear(_: *const std::ffi::c_void, p: *const u8, n: usize, _: u32, channels: u32, _: u64) {
            let pcm = unsafe { std::slice::from_raw_parts(p, n) };
            let pcm: Vec<f32> = pcm.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let level = |side: usize| {
                let side: Vec<f32> = pcm.iter().skip(side).step_by(channels as usize).copied().collect();
                (side.iter().map(|s| s * s).sum::<f32>() / side.len().max(1) as f32).sqrt()
            };
            super::lock(&HEARD).push(Heard {
                at: Instant::now(),
                channels,
                left: level(0),
                right: level(channels as usize - 1),
            });
        }
        super::lock(&HEARD).clear();
        register_stand_in_liquid();
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), hear), 0);

        // The near side's mic: a tone at the rate and layout the call sends, louder on the right.
        static RATE: AtomicU32 = AtomicU32::new(24_000);
        static CHANNELS: AtomicU32 = AtomicU32::new(1);
        static HOLD: AtomicBool = AtomicBool::new(false);
        RATE.store(24_000, Ordering::Relaxed);
        CHANNELS.store(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let mic = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (mut n, mut due) = (0u64, Instant::now());
                while !stop.load(Ordering::Relaxed) {
                    let (rate, channels) = (RATE.load(Ordering::Relaxed), CHANNELS.load(Ordering::Relaxed));
                    let frames = rate as usize / 100;
                    let pcm: Vec<f32> = (0..frames)
                        .flat_map(|_| {
                            n += 1;
                            let s = (2.0 * std::f64::consts::PI * 440.0 * n as f64 / f64::from(rate)).sin() as f32;
                            (0..channels).map(move |side| s * if side == 0 { 0.25 } else { 0.5 })
                        })
                        .collect();
                    if !HOLD.load(Ordering::Relaxed) {
                        unsafe { super::media_audio_push_frames(pcm.as_ptr(), frames, channels) };
                    }
                    due += Duration::from_millis(10);
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
            })
        };

        let near = TestCall::open();
        let far = TestCall::open();
        let ticket_text = near.publish(AudioCodec::Liquid, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        super::media_live_set_audio_preference(far.handle, c"liquid".into());
        let leg = super::start_listen_leg(
            &far.call,
            remote_listener(&near),
            ticket,
            Some(publisher_addr(near.handle)),
        );
        assert_eq!(leg, 0, "subscribe");
        let codec = || super::lock(&far.call.incoming_codec).clone().unwrap_or_default();
        let last = || {
            super::lock(&HEARD)
                .last()
                .map(|h| (h.channels, h.left, h.right))
                .unwrap_or_default()
        };
        let wait_for = |what: &str, done: &dyn Fn() -> bool, playing: bool| {
            let started = Instant::now();
            while !done() {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "{what}: {} {:?}",
                    codec(),
                    last()
                );
                if playing {
                    assert_eq!(super::media_live_state(far.handle), super::SUB_PLAYING, "{what}");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            started.elapsed()
        };
        wait_for("first audio", &|| codec() == "liquid" && last().1 > 0.02, false);
        std::thread::sleep(Duration::from_secs(1));

        let switch = |to: &str, rate: u32, channels: u32, alternate: u8| {
            HOLD.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(15));
            super::media_live_set_audio_alternate(near.handle, alternate);
            let name = std::ffi::CString::new(to).unwrap();
            assert_eq!(
                super::media_live_switch_audio(
                    near.handle,
                    name.as_c_str().into(),
                    rate,
                    channels,
                    u8::from(channels == 1)
                ),
                0
            );
            RATE.store(rate, Ordering::Relaxed);
            CHANNELS.store(channels, Ordering::Relaxed);
            HOLD.store(false, Ordering::Relaxed);
            Instant::now()
        };
        let offered = || -> Vec<String> {
            let state = near.call.state();
            let status = state.publication.as_ref().unwrap().broadcast().status();
            let names = status.borrow().renditions.keys().cloned().collect();
            names
        };
        // The longest the far side heard nothing from `since` until now.
        let hole = |since: Instant| {
            let heard = super::lock(&HEARD);
            let (mut worst, mut loud_at) = (Duration::ZERO, since);
            for h in heard.iter().filter(|h| h.at >= since && h.left.max(h.right) > 0.02) {
                worst = worst.max(h.at - loud_at);
                loud_at = h.at;
            }
            worst.max(loud_at.elapsed())
        };
        for (to, rate, channels, alternate, want) in [
            ("opus", 48_000, 2, 0, "music"),
            ("liquid", 24_000, 1, 1, "back to LiquidCodec"),
            ("opus", 48_000, 1, 0, "one voice quality"),
            ("opus", 48_000, 2, 0, "music under the same track name"),
        ] {
            let since = switch(to, rate, channels, alternate);
            wait_for(want, &|| codec() == to && last().0 == channels && last().1 > 0.02, true);
            let settle = Instant::now();
            while settle.elapsed() < Duration::from_millis(1_500) {
                assert_eq!(
                    super::media_live_state(far.handle),
                    super::SUB_PLAYING,
                    "{want}: settled"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let (_, left, right) = last();
            let hole = hole(since);
            eprintln!(
                "DIAG {want}: offers {:?}, longest silence {} ms, left {left:.3} right {right:.3}",
                offered(),
                hole.as_millis()
            );
            assert_eq!(
                offered().len(),
                if alternate == 1 { 2 } else { 1 },
                "{want}: {:?}",
                offered()
            );
            assert!(
                channels == 1 || right > left * 1.5,
                "{want}: stereo, not a copy: {left} {right}"
            );
            assert!(hole < Duration::from_millis(900), "{want}: silent for {hole:?}");
        }
        assert_eq!(
            near.call.state().publication.as_ref().unwrap().ticket,
            ticket_text,
            "the same ticket"
        );

        // The loss protection came with the switch: setting it now replaces nothing.
        let rebuilt = || {
            super::lock(&super::AUDIO_REBUILT)
                .iter()
                .filter(|id| **id == near.handle)
                .count()
        };
        let before = rebuilt();
        assert_eq!(super::media_audio_set_fec(0), 0);
        assert_eq!(rebuilt(), before, "one replacement per switch");

        // What a call can't send leaves the audio it has.
        let refused = |codec: &std::ffi::CStr, rate, channels| {
            super::media_live_switch_audio(near.handle, codec.into(), rate, channels, 0)
        };
        assert_eq!(refused(c"liquid", 24_000, 2), 1, "LiquidCodec is mono");
        assert_eq!(refused(c"opus", 44_100, 1), 1, "no such profile");
        assert_eq!(
            near.call.capture.push_channels.load(Ordering::Relaxed),
            2,
            "still stereo"
        );
        let bare = TestCall::open();
        assert_eq!(
            super::media_live_switch_audio(bare.handle, c"opus".into(), 48_000, 1, 0),
            1,
            "nothing live"
        );

        stop.store(true, Ordering::Relaxed);
        mic.join().unwrap();
        super::media_live_unsubscribe(far.handle);
        super::media_live_stop(near.handle);
        moq_audio::external::register_liquid(None);
        clear_playback_cb();
    }

    /// A far side that answers and stays silent sends no audio, only its
    /// voice encode's declared pause: the leg reads as playing on it, not
    /// "connecting" until they speak (iOS said "Still connecting…" to a
    /// caller whose callee answered and was quiet, 2026-12-15), and keeps
    /// reading as playing through the pause backstop's refresh (a 7–200 ms
    /// "reconnecting" blip there, which the bar's 1 s tick could show).
    #[test]
    fn a_silent_talker_reads_as_playing() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        let backstop = std::time::Duration::from_secs(4);
        let _backstop = ShortBackstop::set(backstop);
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket: super::BroadcastTicket = call.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        // Nothing pushed: the send pump sends silence, which the encode
        // withholds after its first packets. It encodes only while someone
        // listens, so one far side does already; subscribe past those
        // packets, as a late joiner.
        let first = TestCall::open();
        assert_eq!(
            super::start_listen_leg(
                &first.call,
                remote_listener(&call),
                ticket.clone(),
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while super::media_live_state(first.handle) != super::SUB_PLAYING && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let decoded = || super::AUDIO_FRAMES_DECODED.load(std::sync::atomic::Ordering::Relaxed);
        let before = decoded();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while super::media_live_state(call.handle) != super::SUB_PLAYING && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(
            super::media_live_state(call.handle),
            super::SUB_PLAYING,
            "a declared pause reads as playing"
        );
        // Silent past the backstop: its refresh never shows.
        let refreshes = super::PAUSE_REFRESHES.load(std::sync::atomic::Ordering::Relaxed);
        let until = std::time::Instant::now() + backstop + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < until {
            assert_eq!(
                super::media_live_state(call.handle),
                super::SUB_PLAYING,
                "a silent talker's refresh reads as playing"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            super::PAUSE_REFRESHES.load(std::sync::atomic::Ordering::Relaxed) >= refreshes + 2,
            "the pause backstop refreshed both subscriptions"
        );
        assert_eq!(decoded(), before, "nothing was heard: the talker is silent");
        // And the talker is heard once they speak.
        let _talker = Talker::start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while decoded() == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(decoded() > before, "the talker is heard");
        assert_eq!(super::media_live_state(call.handle), super::SUB_PLAYING);
        super::media_live_stop(call.handle);
        super::media_live_unsubscribe(call.handle);
        super::media_live_unsubscribe(first.handle);
        clear_playback_cb();
    }

    /// A talker and a silent member: the silent one's refresh at the pause
    /// backstop leaves the mix as it is. It took the member out and in again,
    /// and each time the mix stopped and started, a hole in the talker's voice.
    #[test]
    fn a_silent_members_refresh_leaves_the_mix_alone() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let backstop = std::time::Duration::from_secs(4);
        let _backstop = ShortBackstop::set(backstop);
        start_group_collect();
        let talker = tone_publisher(440.0);
        let silent = TestCall::open();
        let ticket: super::BroadcastTicket = silent.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        let call = TestCall::open();
        assert_eq!(subscribe(&call, &talker), 0);
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&silent),
                ticket,
                Some(publisher_addr(silent.handle))
            ),
            0,
            "subscribe"
        );
        let mixed = || {
            super::lock(&super::MIXER)
                .as_ref()
                .map_or(0, crate::mixer::Mixer::member_count)
        };
        let refreshes = || super::PAUSE_REFRESHES.load(std::sync::atomic::Ordering::Relaxed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while mixed() < 2 {
            assert!(std::time::Instant::now() < deadline, "both in the mix");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let before = refreshes();
        let deadline = std::time::Instant::now() + backstop * 5;
        while refreshes() < before + 2 {
            assert!(std::time::Instant::now() < deadline, "the silent member's refreshes");
            assert!(mixed() >= 2, "the silent member left the mix");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // One place a member: the old one goes when the next is taken.
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert_eq!(mixed(), 2);
        super::media_live_unsubscribe(call.handle);
        assert_eq!(mixed(), 0, "the mix ends with its legs");
        clear_playback_cb();
        shutdown_publishers(vec![talker]);
    }

    /// The first plane taken for a call fixes its identity: a set after a
    /// preconnect task read it fails instead of leaving that dial on the
    /// other identity's endpoint.
    #[test]
    fn a_call_identity_is_fixed_by_its_first_use() {
        let call = TestCall::open();
        assert_eq!(super::media_call_set_identity(call.handle, c"anonymous".into()), 0);
        assert_eq!(
            super::media_call_set_identity(call.handle, c"anonymous".into()),
            0,
            "still unused"
        );
        assert_eq!(call.call.identity(), "anonymous", "as a preconnect would read it");
        assert_eq!(super::media_call_set_identity(call.handle, c"default".into()), 2);
        assert_eq!(call.call.identity(), "anonymous");
    }

    /// A listener on its own endpoint and node, as the far phone would be. The
    /// media plane is per process, so an in-process listener on the plane's
    /// node would read the publication locally, not over the network.
    fn remote_listener(call: &TestCall) -> Arc<super::MediaPlane> {
        let listener = unadmitted_listener();
        // A real far phone is in the audience because the call listens to it;
        // this one is never listened to, so admit it.
        super::admit_test_listener(&call.call, listener.endpoint.id(), true);
        listener
    }

    fn unadmitted_listener() -> Arc<super::MediaPlane> {
        no_relay();
        super::tokio_executor(async {
            let endpoint = super::bind_call_endpoint().await.expect("listener endpoint");
            // The layout grant, as a real session: each peer may publish under its own id.
            let node = super::Node::new(endpoint.clone(), super::LiveLayout::default().config());
            Arc::new(super::MediaPlane {
                endpoint,
                node,
                accept: None,
            })
        })
    }

    /// Subscribe `listener` to `ticket`'s broadcast at `addr`, waiting at most `wait` seconds.
    fn subscribe_within(
        listener: &super::MediaPlane,
        addr: &iroh::EndpointAddr,
        ticket: &super::BroadcastTicket,
        wait: u64,
    ) -> Result<anyhow::Result<iroh_live::Subscription>, tokio::time::error::Elapsed> {
        let node = listener.node.clone();
        let addr = addr.clone();
        let path = ticket.path().clone();
        let peer = ticket.peer();
        super::tokio_executor(async move {
            let _session = node.connect(addr).await.expect("dial the publisher");
            tokio::time::timeout(
                std::time::Duration::from_secs(wait),
                node.subscribe(path, super::Reach::Direct(peer)),
            )
            .await
            .map(|subscription| subscription.map_err(anyhow::Error::from))
        })
    }

    /// The retry waits by failures in a row, not the call's attempts: a
    /// call that played between outages, or refreshed a silent talker's
    /// subscription, retries its next outage as fast as its first.
    #[test]
    fn the_retry_backoff_counts_failures_in_a_row() {
        let ms = std::time::Duration::from_millis;
        let mut leg = super::LegRetry::default();
        let waits: Vec<_> = (0..6).map(|_| leg.retry_backoff()).collect();
        assert_eq!(waits, [ms(200), ms(400), ms(800), ms(1_000), ms(1_000), ms(1_000)]);
        leg.delivered();
        assert_eq!(leg.retry_backoff(), ms(200), "audio came: the next outage starts over");
        leg.delivered();
        leg.refresh = true;
        for _ in 0..5 {
            assert_eq!(leg.retry_backoff(), ms(0), "a routine refresh waits nothing");
        }
        leg.refresh = false;
        assert_eq!(leg.retry_backoff(), ms(200), "and counts for nothing");
    }

    /// Offline an endpoint lists nothing but loopback: that is no network to
    /// dial from, and a hang-up ends the wait for one.
    #[tokio::test]
    async fn a_redial_waits_for_a_network_until_the_call_ends() {
        let id = iroh::SecretKey::generate().public();
        let at = |addr: &str| iroh::EndpointAddr::new(id).with_ip_addr(addr.parse().unwrap());
        assert!(!super::has_network(&iroh::EndpointAddr::new(id)));
        assert!(!super::has_network(&at("127.0.0.1:1")) && !super::has_network(&at("[::1]:1")));
        assert!(super::has_network(&at("192.168.0.7:1")) && super::has_network(&at("[2001:db8::7]:1")));

        #[allow(clippy::disallowed_methods, reason = "bound to loopback")]
        let endpoint = idfon_core::relay::loopback_only(iroh::Endpoint::builder(iroh::endpoint::presets::Minimal))
            .bind()
            .await
            .unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let wait = super::wait_for_network(&endpoint, &stop);
        tokio::pin!(wait);
        let held = tokio::time::timeout(std::time::Duration::from_millis(200), &mut wait).await;
        assert!(held.is_err(), "dialed without a network");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        tokio::time::timeout(std::time::Duration::from_secs(1), wait)
            .await
            .expect("the hang-up ends the wait");
    }

    /// A long pause never redials while the link is up (it cut the silent
    /// member's own leg every 30 s); a dead link or a second real stall does.
    #[test]
    fn a_pause_never_redials_while_the_link_is_up() {
        let mut leg = super::LegRetry::default();
        for _ in 0..10 {
            assert!(!leg.stalled(true, false, false), "a pause backstop only resubscribes");
        }
        assert_eq!(leg.stalls_in_row, 0);
        assert!(leg.paused, "the next attempt waits for the pause");
        assert!(leg.stalled(true, false, true), "a closed connection redials");
        let mut leg = super::LegRetry::default();
        assert!(leg.stalled(true, true, false), "no path redials");
        let mut leg = super::LegRetry::default();
        assert!(!leg.stalled(false, false, false), "the first real stall resubscribes");
        assert!(!leg.stalled(true, false, false), "a pause between doesn't count");
        assert!(leg.stalled(false, false, false), "the second real stall redials");
    }

    /// The 2026-12-11 call: iroh selected a path and closed it within a
    /// millisecond while the connection kept another open path and kept
    /// delivering, and the watchdog called that a dead link. A connection is
    /// dead only when it closed or has no path left; its selection is never
    /// read.
    #[test]
    fn a_closed_selected_path_is_not_a_dead_link() {
        assert!(
            !super::dead_link(false, 1),
            "an open path is a live link, selected or not"
        );
        assert!(!super::dead_link(false, 2));
        assert!(super::dead_link(false, 0), "no path left");
        assert!(super::dead_link(true, 2), "closed");
        // And on a real connection: live until it closes.
        let near = unadmitted_listener();
        super::tokio_executor(async move {
            let endpoint = super::bind_call_endpoint().await.expect("far endpoint");
            let node = super::Node::new(endpoint.clone(), super::LiveLayout::default().config());
            let _router = node.mount(iroh::protocol::Router::builder(endpoint.clone())).spawn();
            // Loopback on the bound ports: a fresh test binary may lack macOS
            // local-network permission for the LAN addresses (`publisher_addr`).
            let loopback = endpoint.bound_sockets().into_iter().map(|socket| {
                let ip: std::net::IpAddr = if socket.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                };
                iroh::TransportAddr::Ip(std::net::SocketAddr::new(ip, socket.port()))
            });
            let addr = iroh::EndpointAddr::from_parts(endpoint.id(), loopback.collect::<Vec<_>>());
            let session = tokio::time::timeout(std::time::Duration::from_secs(10), near.node.connect(addr))
                .await
                .expect("connect in time")
                .expect("connect");
            let conn = session.connection().clone();
            assert!(!super::link_dead(&conn), "a fresh connection is live");
            conn.close(0u32.into(), b"done");
            assert!(super::link_dead(&conn), "a closed connection is dead");
        });
    }

    /// A member is lost once its leg stays down `LEG_LOST_AFTER`, reported
    /// once per down spell; a leg that never came up counts from its start.
    #[test]
    fn a_leg_down_long_enough_is_reported_once() {
        let after = std::time::Duration::from_millis(1_000);
        let link = super::LegLink::new("ilv1:m".into());
        let start = link.down_since_ms.load(std::sync::atomic::Ordering::Relaxed);
        assert!(start > 0, "down until its first subscription answers");
        assert!(!link.take_lost(start + 999, after));
        assert!(link.take_lost(start + 1_000, after), "never came up: lost");
        assert!(!link.take_lost(start + 5_000, after), "reported once");
        link.up();
        assert!(!link.take_lost(start + 60_000, after), "up");
        link.down();
        let again = link.down_since_ms.load(std::sync::atomic::Ordering::Relaxed);
        link.down();
        assert_eq!(
            link.down_since_ms.load(std::sync::atomic::Ordering::Relaxed),
            again,
            "a retry keeps the spell's start"
        );
        assert!(!link.take_lost(again + 500, after));
        assert!(link.take_lost(again + 1_000, after), "a new spell is reported again");
    }

    /// Security review 2026-11-26 C2: the node admits every peer, so a call's
    /// publication must be visible only to its members. A peer outside the
    /// audience waits on the path; admitted, it gets it; dropped, it loses it.
    /// Multi-call: two calls share one plane, and a member of call A cannot
    /// subscribe to call B.
    #[test]
    fn only_call_members_can_subscribe_to_the_call() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (a, b) = (TestCall::open(), TestCall::open());
        let ticket_a: super::BroadcastTicket = a.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        let ticket_b: super::BroadcastTicket = b.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        for ticket in [&ticket_a, &ticket_b] {
            assert!(
                ticket.path().to_string().contains("idfon-live-")
                    && !ticket.path().to_string().ends_with(&std::process::id().to_string()),
                "the broadcast name is random, not the pid: {}",
                ticket.path()
            );
        }
        assert_eq!(ticket_a.peer(), ticket_b.peer(), "the calls share one media plane");
        assert_ne!(ticket_a.path(), ticket_b.path(), "each call has its own broadcast");
        let stranger = unadmitted_listener();
        let addr = publisher_addr(a.handle);
        assert!(
            subscribe_within(&stranger, &addr, &ticket_a, 3).is_err(),
            "a peer outside the call must not see the broadcast"
        );
        // How a caller admits the callee that answered its invite.
        assert_eq!(
            super::media_live_admit(a.handle, c"not an id".into()),
            1,
            "garbage admits no one"
        );
        let stranger_id = std::ffi::CString::new(stranger.endpoint.id().to_string()).expect("id");
        assert_eq!(super::media_live_admit(a.handle, stranger_id.as_c_str().into()), 0);
        let subscription = subscribe_within(&stranger, &addr, &ticket_a, 15)
            .expect("an admitted member sees the broadcast")
            .expect("subscribe");
        assert!(
            subscribe_within(&stranger, &addr, &ticket_b, 3).is_err(),
            "a member of call A must not see call B's broadcast"
        );
        super::admit_test_listener(&a.call, stranger.endpoint.id(), false);
        let dropped = super::tokio_executor(async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), subscription.closed()).await
        });
        assert!(dropped.is_ok(), "a removed member loses the broadcast");
        drop((a, b));
        super::tokio_executor(async move { stranger.node.shutdown().await });
    }

    /// The in-process publisher's dial address, as the invite's `addr=` carries it, plus
    /// loopback on the same ports. A freshly built test binary may lack macOS
    /// local-network permission, which blocks the LAN addresses and sends every call
    /// through a public relay (slow and rate-limited); loopback is exempt.
    fn publisher_addr(call: u64) -> iroh::EndpointAddr {
        let json = super::media_live_endpoint_addr(call).to_str().to_string();
        let mut value: serde_json::Value = serde_json::from_str(&json).expect("publisher addr");
        if let Some(addrs) = value.get_mut("addrs").and_then(|addrs| addrs.as_array_mut()) {
            let loopback: Vec<serde_json::Value> = addrs
                .iter()
                .filter_map(|addr| addr.get("Ip")?.as_str()?.parse::<std::net::SocketAddr>().ok())
                .map(|socket| {
                    let ip: std::net::IpAddr = if socket.is_ipv4() {
                        std::net::Ipv4Addr::LOCALHOST.into()
                    } else {
                        std::net::Ipv6Addr::LOCALHOST.into()
                    };
                    serde_json::json!({ "Ip": std::net::SocketAddr::new(ip, socket.port()).to_string() })
                })
                .collect();
            addrs.extend(loopback);
        }
        serde_json::from_value(value).expect("publisher addr")
    }

    #[test]
    fn decode_wait_holds_for_a_retransmit_that_lands_in_time() {
        let ms = std::time::Duration::from_millis;
        let mut wait = DecodeWait::default();
        // No round trip yet, or a short one: wait for the retransmit.
        assert_eq!(wait.wait(ms(60), None), DECODE_WAIT_MAX);
        assert_eq!(wait.wait(ms(60), Some(ms(90))), DECODE_WAIT_MAX);
        // A 300 ms round trip: the retransmit lands ~360 ms late, so give up inside the target.
        assert_eq!(wait.wait(ms(200), Some(ms(300))), ms(160));
        assert_eq!(wait.wait(ms(60), Some(ms(300))), DECODE_WAIT_MIN);
        assert_eq!(wait.wait(ms(LIQUID_PLAYOUT_FLOOR_MS), Some(ms(300))), ms(80));
        // Near the edge it keeps its choice until clearly back inside.
        assert_eq!(wait.wait(ms(200), Some(ms(170))), ms(160));
        assert_eq!(wait.wait(ms(200), Some(ms(150))), DECODE_WAIT_MAX);
        assert_eq!(wait.wait(ms(200), Some(ms(180))), DECODE_WAIT_MAX);
        assert_eq!(wait.wait(ms(200), Some(ms(185))), ms(160));
        // Unknown keeps the last choice.
        assert_eq!(wait.wait(ms(200), None), ms(160));
        // LiquidCodec rebuilds from the next packet at once, whatever the round trip.
        for rtt in [None, Some(ms(60)), Some(ms(300))] {
            assert_eq!(wait.wait_for("liquid", Some(ms(210)), rtt), LIQUID_DECODE_WAIT);
            assert_eq!(wait.wait_for("liquid", None, rtt), LIQUID_DECODE_WAIT);
        }
        assert_eq!(wait.wait_for("opus", Some(ms(200)), Some(ms(150))), DECODE_WAIT_MAX);
        assert_eq!(wait.wait_for("opus", None, Some(ms(150))), DECODE_WAIT_MAX);
        for target in (60..=400).step_by(5) {
            let inside = wait_inside_target(ms(target));
            assert!(inside <= DECODE_WAIT_MAX);
            assert!(inside + DECODE_WAIT_MARGIN <= ms(target).max(DECODE_WAIT_MIN + DECODE_WAIT_MARGIN));
        }
    }

    #[test]
    fn liquid_profile_is_refused_without_an_implementation() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        moq_audio::external::register_liquid(None);
        let refused =
            super::media_live_start_with_profile(call.handle, 1, 0, c"push".into(), c"liquid".into(), 24_000, 1);
        assert!(refused.to_str().is_empty(), "liquid must be refused");
        assert_eq!(crate::liquid::media_liquid_available(), 0);
    }

    #[test]
    fn the_video_ladder_keeps_motion_at_every_rung() {
        for (codec, low) in [(VideoCodec::H264, (360, 640)), (VideoCodec::H265, (480, 854))] {
            // Sizes as written (portrait); `the_ladder_is_shaped_like_the_camera` turns them.
            let ladder = super::live_video_rungs_shaped(codec, false);
            assert_eq!(
                ladder.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
                ["low", "medium", "high"]
            );
            assert!(ladder
                .iter()
                .all(|rung| rung.config.codec == codec && rung.rate.is_none()));
            let size = |i: usize| ladder[i].size.map(|size| (size.width, size.height));
            assert_eq!(size(0), Some(low));
            assert_eq!(size(1), Some((720, 1_280)));
            let bps = |i: usize| ladder[i].config.bitrate.map(|rate| rate.as_bps());
            assert_eq!(bps(0), Some(200_000));
            assert_eq!(bps(1), Some(700_000));
            assert_eq!(bps(2), Some(2_000_000));
        }
    }

    /// Every Mac and iPhone the apps run on has an HEVC encoder, and the probe
    /// must find it.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn apple_devices_open_an_hevc_encoder() {
        assert!(super::hevc_encoder());
    }

    /// A refused probe (VideoToolbox in the background) is asked again at
    /// the next publish; a yes is kept.
    #[test]
    fn a_refused_hevc_probe_is_asked_again_and_a_yes_is_kept() {
        use std::sync::atomic::AtomicBool;
        let (opens, refused) = (AtomicBool::new(false), AtomicBool::new(false));
        let asked = &std::cell::Cell::new(0);
        let probe = |answer: bool| {
            move || {
                asked.set(asked.get() + 1);
                answer
            }
        };
        assert!(!super::probe_once_it_opens(&opens, &refused, probe(false)));
        assert!(!super::probe_once_it_opens(&opens, &refused, probe(false)));
        assert_eq!(asked.get(), 2, "a no is asked again");
        assert!(super::probe_once_it_opens(&opens, &refused, probe(true)));
        assert!(super::probe_once_it_opens(&opens, &refused, probe(false)));
        assert_eq!(asked.get(), 3, "a yes is kept");
    }

    /// HEVC is fail-closed: with no switch answer (unit tests never look it
    /// up), the ladder is H.264 even where the encoder opens.
    #[test]
    fn the_ladder_is_h264_until_the_switch_allows_hevc() {
        assert!(!idfon_core::switches::hevc());
        assert!(super::live_video_rungs()
            .iter()
            .all(|rung| rung.config.codec == VideoCodec::H264));
    }

    #[test]
    fn rotation_rounds_to_a_clockwise_quarter_turn() {
        for (degrees, turn) in [
            (0, 0),
            (44, 0),
            (45, 90),
            (90, 90),
            (180, 180),
            (270, 270),
            (300, 270),
            (315, 0),
            (360, 0),
            (450, 90),
        ] {
            assert_eq!(super::quarter_turn(degrees), turn, "{degrees}");
        }
    }

    /// Every rung stands like the camera: a Mac's landscape frames went out
    /// stretched into portrait rungs. The OS picks the shape by default.
    #[test]
    fn the_ladder_is_shaped_like_the_camera() {
        for landscape in [false, true] {
            for codec in [VideoCodec::H264, VideoCodec::H265] {
                for rung in super::live_video_rungs_shaped(codec, landscape) {
                    let size = rung.size.expect("every rung has a size");
                    assert_eq!(size.width > size.height, landscape, "{}", rung.name);
                }
            }
        }
        assert_eq!(
            super::CAMERA_LANDSCAPE.load(std::sync::atomic::Ordering::Relaxed),
            cfg!(target_os = "macos")
        );
    }

    #[test]
    fn video_pts_map_to_audio_epoch_and_keep_capture_spacing() {
        use std::time::Duration;
        let epoch = std::time::Instant::now();
        let mut clock = super::VideoPtsClock::default();
        let first = clock.map(1, 9_000_000, epoch, epoch + Duration::from_secs(2));
        let next = clock.map(1, 9_000_033, epoch, epoch + Duration::from_secs(3));
        let restarted = clock.map(1, 0, epoch, epoch + Duration::from_secs(4));
        assert_eq!(first, 2_000_000);
        assert_eq!(next, 2_033_000, "capture spacing, not push spacing");
        assert_eq!(restarted, 4_000_000, "a capture clock going back starts over");
    }

    /// 2026-12-15: the camera stamps frames ~58 ms before the screen does,
    /// against the push. Back on the camera after a screen share, its frames
    /// kept the screen's mapping, read 58 ms late at the viewer, and the
    /// sender cut video to its floor for 30 s.
    #[test]
    fn each_video_source_maps_to_its_own_push_time() {
        use std::time::Duration;
        let epoch = std::time::Instant::now();
        let at = |ms: u64| epoch + Duration::from_millis(ms);
        let mut clock = super::VideoPtsClock::default();
        // Camera: captured 60 ms before each push.
        assert_eq!(clock.map(1, 10_000, epoch, at(1_060)), 1_060_000);
        assert_eq!(clock.map(1, 10_033, epoch, at(1_093)), 1_093_000);
        // Screen: captured 2 ms before each push.
        assert_eq!(clock.map(2, 10_100, epoch, at(1_102)), 1_102_000);
        assert_eq!(clock.map(2, 10_133, epoch, at(1_135)), 1_135_000);
        // Back to a camera session: its frames sit on their push time again,
        // not 58 ms before it.
        assert_eq!(clock.map(3, 11_000, epoch, at(2_060)), 2_060_000);
        assert_eq!(clock.map(3, 11_033, epoch, at(2_093)), 2_093_000);
    }

    /// A source's offset is its fastest push: a first frame that came late
    /// does not set it, and pts never go back.
    #[test]
    fn video_pts_take_the_fastest_push_and_only_go_forward() {
        use std::time::Duration;
        let epoch = std::time::Instant::now();
        let at = |ms: u64| epoch + Duration::from_millis(ms);
        let mut clock = super::VideoPtsClock::default();
        assert_eq!(clock.map(1, 10_000, epoch, at(1_080)), 1_080_000, "80 ms late");
        assert_eq!(
            clock.map(1, 10_033, epoch, at(1_093)),
            1_093_000,
            "60 ms: the new offset"
        );
        assert_eq!(clock.map(1, 10_066, epoch, at(1_126)), 1_126_000);
        assert_eq!(
            clock.map(1, 10_099, epoch, at(1_190)),
            1_159_000,
            "a late push keeps capture spacing"
        );
        let mut clock = super::VideoPtsClock::default();
        let first = clock.map(1, 10_000, epoch, at(1_080));
        let faster = clock.map(1, 10_001, epoch, at(1_002));
        assert!(faster > first, "{faster} after {first}");
    }

    /// The send pump keeps pace with capture when it wakes late: it reads the
    /// frames it missed, so the queue keeps no backlog to trim. It used to
    /// move its schedule by every wake-up more than 5 ms late (tokio's
    /// `Delay`), and the queue trimmed that much speech: choppy audio the
    /// far side heard, with nothing lost on the way (2026-12-20). Capture
    /// pushes 1024 samples a time, as the iPhone's 2048-frame tap does at
    /// 48 kHz, and the pump wakes 15 ms late every tenth frame.
    #[test]
    fn a_late_send_pump_catches_up_instead_of_trimming_speech() {
        use n0_future::StreamExt;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let before = super::mic_counts();
        let (trimmed, padded, frames, spacing) = runtime.block_on(async {
            let capture = Arc::new(super::Capture::new());
            capture.push_channels.store(1, std::sync::atomic::Ordering::Relaxed);
            capture.queue_rate.store(24_000, std::sync::atomic::Ordering::Relaxed);
            let queue = capture.audio_queue();
            let mut pump = super::audio_stream(0, capture.clone(), queue, 24_000, 1);
            let mic = capture.clone();
            let pushing = tokio::spawn(async move {
                // 1024 samples at 24 kHz.
                let mut tap = tokio::time::interval(std::time::Duration::from_micros(42_667));
                loop {
                    tap.tick().await;
                    mic.push_audio(&[0.25; 1_024]);
                }
            });
            let mut pts = Vec::new();
            for frame in 0..500 {
                if frame % 10 == 9 {
                    // Past the next tick's deadline, so it wakes 15 ms late.
                    tokio::time::sleep(std::time::Duration::from_millis(35)).await;
                }
                pts.push(pump.next().await.unwrap().timestamp.as_micros().unwrap());
            }
            pushing.abort();
            let spacing: std::collections::BTreeSet<u128> = pts.windows(2).map(|w| w[1] - w[0]).collect();
            (
                capture.overflows.load(std::sync::atomic::Ordering::Relaxed),
                capture.underruns.load(std::sync::atomic::Ordering::Relaxed),
                pts.len(),
                spacing,
            )
        });
        let after = super::mic_counts();
        assert_eq!(frames, 500);
        assert_eq!(
            (after.late_wakes - before.late_wakes, after.late_us - before.late_us),
            (50, 50 * 15_000),
            "each late wake-up counted once, catch-up frames not"
        );
        assert_eq!(trimmed, 0, "no speech trimmed");
        // The mic's first samples arrive with the first tick; nothing after.
        assert_eq!(padded, 0, "and no silence padded in");
        assert_eq!(
            spacing,
            [20_000].into(),
            "frames keep 20 ms spacing through each catch-up"
        );
    }

    /// A send pump asleep longer than the queue holds (a suspended app)
    /// starts its schedule again from where it wakes: the time asleep stays
    /// in the timestamps, and no burst of padding goes out for it.
    #[test]
    fn a_send_pump_asleep_past_its_queue_starts_its_schedule_again() {
        use n0_future::StreamExt;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let gaps = runtime.block_on(async {
            let capture = Arc::new(super::Capture::new());
            capture.push_channels.store(1, std::sync::atomic::Ordering::Relaxed);
            capture.queue_rate.store(24_000, std::sync::atomic::Ordering::Relaxed);
            let queue = capture.audio_queue();
            let mut pump = super::audio_stream(0, capture.clone(), queue, 24_000, 1);
            let mut pts = Vec::new();
            for frame in 0..10 {
                if frame == 5 {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                pts.push(pump.next().await.unwrap().timestamp.as_micros().unwrap());
            }
            pts.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>()
        });
        let woke = [
            20_000, 20_000, 20_000, 20_000, 1_000_000, 20_000, 20_000, 20_000, 20_000,
        ];
        assert_eq!(gaps, woke, "one jump for the sleep, then 20 ms frames");
    }

    /// A muted mic must read as silence at once: an indicator that still
    /// moved would say you are heard.
    #[test]
    fn the_mic_level_is_what_the_call_sends() {
        use std::sync::atomic::Ordering;
        let capture = super::Capture::new();
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        assert_eq!(capture.mic_level(start), 0.0, "nothing pushed yet");
        capture.hear_mic(&[0.5; 960], 1, start);
        assert!((capture.mic_level(at(20)) - 0.5).abs() < 1e-3);
        capture.audio_enabled.store(false, Ordering::Relaxed);
        assert_eq!(capture.mic_level(at(20)), 0.0, "muted");
        capture.audio_enabled.store(true, Ordering::Relaxed);
        capture.focused.store(false, Ordering::Relaxed);
        assert_eq!(capture.mic_level(at(20)), 0.0, "on hold");
        capture.focused.store(true, Ordering::Relaxed);
        assert_eq!(capture.mic_level(at(400)), 0.0, "the mic stopped pushing");
        capture.hear_mic(&[0.0; 960], 1, at(400));
        assert_eq!(capture.mic_level(at(401)), 0.0, "an old level doesn't come back");
    }

    /// The mic's startup is no gap, padding inside a frame is no gap, and a
    /// run of padding a frame or longer is one gap when it ends, timed from
    /// its start (2026-12-14: the answering phone's audio engine restarted as
    /// its mic started sending, and the call read poor on the padding alone).
    #[test]
    fn mic_gaps_are_runs_of_a_frame_or_more_after_the_mic_delivers() {
        use super::{MicFrame, MicWatch};
        const FRAME: usize = 480; // 20 ms at 24 kHz mono
        let mut mic = MicWatch::default();
        assert_eq!(mic.frame(FRAME, FRAME), MicFrame::default(), "before the mic delivers");
        assert_eq!(mic.frame(FRAME, 300), MicFrame::default(), "the mic's first samples");
        assert_eq!(mic.frame(FRAME, 0), MicFrame::default());
        let jitter = mic.frame(FRAME, 32);
        assert_eq!((jitter.padded, jitter.gap), (32, false), "padding inside a frame");
        assert_eq!(mic.frame(FRAME, 0), MicFrame::default(), "and no gap ends");

        assert!(!mic.frame(FRAME, 200).gap);
        assert!(!mic.frame(FRAME, FRAME).gap, "a gap counts when it ends");
        assert!(!mic.frame(FRAME, FRAME).gap);
        let ended = mic.frame(FRAME, 0);
        assert!(ended.gap);
        assert_eq!(ended.gap_samples, 200 + 2 * FRAME, "timed from the run's start");
        assert_eq!(ended.ended, Some(200 + 2 * FRAME));

        // Muting ends a run; unmuting starts no new startup grace.
        mic.frame(FRAME, FRAME);
        mic.frame(FRAME, FRAME);
        let muted = mic.end(FRAME);
        assert_eq!((muted.gap, muted.ended), (true, Some(2 * FRAME)));
        assert!(mic.frame(FRAME, FRAME).padded > 0);
    }

    /// At hang-up the shell stops the mic just before the call's record
    /// folds: a run still going then is no gap (2026-12-14, 21 ms).
    #[test]
    fn a_gap_still_running_under_a_second_is_not_counted() {
        use super::MicWatch;
        const FRAME: usize = 480;
        let mut mic = MicWatch::default();
        mic.frame(FRAME, 0);
        for _ in 0..10 {
            let frame = mic.frame(FRAME, FRAME);
            assert!(!frame.gap && frame.gap_samples == 0);
        }
    }

    /// A mic that never delivers is counted once the startup second and then
    /// a second of gap are over: a mute mic must not read as a clean call.
    #[test]
    fn a_mic_that_never_delivers_is_a_gap_after_the_startup_second() {
        use super::{MicWatch, MIC_OPEN_GAP_FRAMES, MIC_STARTUP_FRAMES};
        const FRAME: usize = 960;
        let mut mic = MicWatch::default();
        for _ in 0..MIC_STARTUP_FRAMES {
            assert_eq!(mic.frame(FRAME, FRAME).padded, 0);
        }
        for _ in 1..MIC_OPEN_GAP_FRAMES {
            let frame = mic.frame(FRAME, FRAME);
            assert!(!frame.gap && frame.padded == FRAME);
        }
        let counted = mic.frame(FRAME, FRAME);
        assert!(counted.gap);
        assert_eq!(counted.gap_samples, FRAME * MIC_OPEN_GAP_FRAMES);
        let more = mic.frame(FRAME, FRAME);
        assert_eq!((more.gap, more.gap_samples), (false, FRAME), "one gap, still running");
    }

    #[test]
    fn pushed_capture_bytes_are_reordered_bgra_to_rgba() {
        // CoreVideo hands the shells B,G,R,A; the encoder wants R,G,B,A.
        let mut pixels = [10u8, 20, 30, 255, 1, 2, 3, 4];
        super::bgra_to_rgba(&mut pixels);
        assert_eq!(pixels, [30, 20, 10, 255, 3, 2, 1, 4]);
    }

    #[test]
    fn voice_agent_profiles_are_supported_but_other_rates_are_not() {
        assert!(super::supported_audio_profile(AudioCodec::Opus, 48_000));
        assert!(super::supported_audio_profile(AudioCodec::Pcm, 24_000));
        // The agent plane runs at 24 kHz: Opus there is the per-contact
        // alternative to raw PCM (384 kbps -> ~24-32 kbps, plus FEC/DRED).
        assert!(super::supported_audio_profile(AudioCodec::Opus, 24_000));
        assert!(!super::supported_audio_profile(AudioCodec::Pcm, 48_000));
        assert!(!super::supported_audio_profile(AudioCodec::Opus, 16_000));
    }

    /// The stall watchdog is 4 s direct / 2 s relay normally and 1.5 s after the shell asks for
    /// an immediate answer (foreground return) or the OS reports a path
    /// change. That shortening is what turns a 6 s transition hole into ~2 s.
    /// A path change shortens only an attempt that started before it: one
    /// that started after runs on the new network (iOS reported a change at
    /// launch, and every attempt for 15 s after it got the short window).
    #[test]
    fn foreground_kick_and_path_change_shorten_the_stall_window() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        *super::PATH_CHANGED_AT.lock().unwrap() = None;
        let mut leg = super::LegRetry::default();
        leg.answer_kick(&call.call);
        let started = std::time::Instant::now();
        // A direct path going quiet is usually a cell handover that resumes
        // on its own; a relay path has no such behavior.
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), false, started),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), true, started),
            std::time::Duration::from_secs(2)
        );

        super::media_live_reconnect();
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), false, started),
            std::time::Duration::from_millis(1_500)
        );
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), true, started),
            std::time::Duration::from_millis(1_500)
        );
        leg.answer_kick(&call.call);

        std::thread::sleep(std::time::Duration::from_millis(2));
        super::media_live_path_changed();
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), false, started),
            std::time::Duration::from_millis(1_500)
        );
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), true, started),
            std::time::Duration::from_millis(1_500)
        );
        // An attempt that started after the change runs on the new network.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let after = std::time::Instant::now();
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), false, after),
            std::time::Duration::from_secs(4)
        );
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), true, after),
            std::time::Duration::from_secs(2)
        );
        // And the change ages out for the attempt that predates it.
        *super::PATH_CHANGED_AT.lock().unwrap() =
            Some(std::time::Instant::now() - super::PATH_CHANGE_GRACE - std::time::Duration::from_millis(1));
        let long_before = std::time::Instant::now() - super::PATH_CHANGE_GRACE * 2;
        assert_eq!(
            super::stall_window(leg.kicked(&call.call), false, long_before),
            std::time::Duration::from_secs(4)
        );

        // The state the shell polls maps to the documented wire values.
        call.call.set_sub_state(super::SUB_RECONNECTING);
        assert_eq!(super::media_live_state(call.handle), 3);
        call.call.set_sub_state(super::SUB_IDLE);
        assert_eq!(super::media_live_state(call.handle), 0);
        *super::PATH_CHANGED_AT.lock().unwrap() = None;
    }

    #[test]
    fn known_addr_needs_a_matching_endpoint_id() {
        // C20: only the publisher's own live addresses may be dialed for a
        // ticket. The contact's stored (daemon-endpoint) addresses never match
        // a per-call live endpoint and must be ignored.
        let id = "0000000000000000000000000000000000000000000000000000000000000000";
        let peer: iroh::EndpointId = id.parse().expect("id");
        let ticket = super::BroadcastTicket::at(peer, moq_net::Path::new("live/x/t").expect("path").to_owned());
        let own = format!(r#"{{"id":"{id}","addrs":[{{"Ip":"127.0.0.1:1"}}]}}"#);
        let other = own.replace(id, "1111111111111111111111111111111111111111111111111111111111111111");
        let empty = format!(r#"{{"id":"{id}","addrs":[]}}"#);

        assert!(super::known_addr(&ticket, &own).is_some(), "own addresses are used");
        assert!(
            super::known_addr(&ticket, &other).is_none(),
            "foreign addresses are ignored"
        );
        assert!(super::known_addr(&ticket, "not json").is_none(), "garbage is ignored");
        assert!(
            super::known_addr(&ticket, &empty).is_none(),
            "no addresses, nothing to dial"
        );
    }

    #[test]
    fn frame_pts_gap_scales_with_channels() {
        // 20 ms @ 48 kHz: 960 mono samples, 1920 interleaved stereo samples.
        assert_eq!(super::frame_pts_gap_us(&vec![0u8; 960 * 4], 1), 20_000);
        assert_eq!(super::frame_pts_gap_us(&vec![0u8; 960 * 8], 2), 20_000);
    }

    /// `media_audio_set_fec` runs on bare threads (the shells call it from
    /// Swift `Task.detached`); its track rebuild must not need a caller tokio
    /// context — `into_source` builds a time-based stream and used to panic
    /// there ("there is no reactor running"), killing every call at publish.
    #[test]
    fn media_audio_set_fec_works_on_a_bare_thread() {
        no_relay();
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        // Stereo: its redundancy moves (DRED to in-band), so the track rebuilds.
        let ticket = super::media_live_start_with_profile(call.handle, 1, 0, c"push".into(), c"opus".into(), 48_000, 2);
        assert!(!ticket.to_str().is_empty(), "publish");
        // This test thread has no tokio runtime, exactly like the call site.
        assert_eq!(super::media_audio_set_fec(0), 0);
        assert_eq!(super::media_audio_set_fec(1), 0);
        // Leaves the mode on auto for the other tests.
        assert_eq!(super::media_audio_set_fec(0), 0);
        let rebuilt = super::lock(&super::AUDIO_REBUILT)
            .iter()
            .filter(|id| **id == call.handle)
            .count();
        assert_eq!(rebuilt, 2, "rebuilt on the bare thread");
        super::media_live_stop(call.handle);
    }

    /// The largest capture push, which sizes the mic queue's trim target,
    /// starts over at the stop and at the next publish: a big-burst device
    /// kept every later publish's queue (and its delay) as deep.
    #[test]
    fn the_capture_burst_starts_over_at_the_stop() {
        let call = TestCall::open();
        call.call.capture.push_audio(&[0.0; 4_800]);
        assert_eq!(
            call.call.capture.max_burst.load(std::sync::atomic::Ordering::Relaxed),
            4_800
        );
        super::media_live_stop(call.handle);
        assert_eq!(
            call.call.capture.max_burst.load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        call.call.capture.push_audio(&[0.0; 480]);
        assert_eq!(
            call.call.capture.max_burst.load(std::sync::atomic::Ordering::Relaxed),
            480,
            "the next device's bursts size its queue"
        );
        super::media_call_close(call.handle);
    }

    /// A mode change rebuilds only the calls whose Opus encoding it moves:
    /// mono voice is in-band FEC either way, stereo goes DRED → in-band.
    #[test]
    fn set_fec_rebuilds_only_the_calls_it_changes() {
        no_relay();
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let rebuilds = |call: &TestCall| {
            super::lock(&super::AUDIO_REBUILT)
                .iter()
                .filter(|id| **id == call.handle)
                .count()
        };
        // Start from auto, as every test leaves it.
        super::media_audio_set_fec(0);
        let mono = TestCall::open();
        let _mono = mono.publish(AudioCodec::Opus, 48_000, 1);
        assert_eq!(super::media_audio_set_fec(1), 0);
        assert_eq!(rebuilds(&mono), 0, "mono voice was in-band FEC already");
        assert_eq!(super::media_audio_set_fec(0), 0);
        assert_eq!(rebuilds(&mono), 0, "and stays so on auto");
        let stereo = TestCall::open();
        let _stereo = stereo.publish(AudioCodec::Opus, 48_000, 2);
        assert_eq!(super::media_audio_set_fec(1), 0);
        assert_eq!(rebuilds(&stereo), 1, "the stereo call moved (DRED to in-band)");
        assert_eq!(rebuilds(&mono), 0, "the mono call did not");
        assert_eq!(super::media_audio_set_fec(1), 0);
        assert_eq!(rebuilds(&stereo), 1, "the same mode again changes nothing");
        assert_eq!(super::media_audio_set_fec(0), 0);
        assert_eq!(rebuilds(&stereo), 2, "back to auto: the stereo call returns to DRED");
        assert_eq!(rebuilds(&mono), 0);

        // A rebuild that fails (here: no publication to put the track on)
        // leaves the track on its old mode, and the next set, the same mode
        // or not, tries again.
        let held = stereo.call.state().publication.take();
        assert_eq!(super::media_audio_set_fec(1), 0, "the mono call is fine");
        assert_eq!(rebuilds(&stereo), 2, "the rebuild failed");
        stereo.call.state().publication = held;
        assert_eq!(super::media_audio_set_fec(1), 0);
        assert_eq!(rebuilds(&stereo), 3, "the same mode again retries the failed rebuild");
        assert_eq!(super::media_audio_set_fec(1), 0);
        assert_eq!(rebuilds(&stereo), 3, "and once applied, changes nothing");
        assert_eq!(super::media_audio_set_fec(0), 0);
        super::media_live_stop(mono.handle);
        super::media_live_stop(stereo.handle);
        super::media_call_close(mono.handle);
        super::media_call_close(stereo.handle);
    }

    /// The ladder's FEC override lasts while a call is open: the last call's
    /// close puts it back to automatic, so the next call's first encoder is
    /// built on the automatic split, not on an earlier call's mode (a shell
    /// that sets it only on a re-publish never set it back). Through
    /// `forget_call` on a map of its own: other tests' calls stay open in
    /// the process's.
    #[test]
    fn the_fec_override_ends_with_the_last_call() {
        use super::redundancy;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (first, second) = (u64::MAX - 2, u64::MAX - 1);
        let mut calls = std::collections::BTreeMap::new();
        for handle in [first, second] {
            calls.insert(handle, Arc::new(super::MediaCall::new(handle, "fec-scope")));
        }
        let mode = || super::REDUNDANCY.load(std::sync::atomic::Ordering::Relaxed);
        super::REDUNDANCY.store(redundancy::INBAND, std::sync::atomic::Ordering::Relaxed);
        assert!(super::forget_call(&mut calls, first).is_some());
        assert_eq!(mode(), redundancy::INBAND, "a call is still open: its mode stays");
        assert!(super::forget_call(&mut calls, first).is_none(), "a stale handle");
        assert_eq!(mode(), redundancy::INBAND);
        assert!(super::forget_call(&mut calls, second).is_some());
        assert_eq!(mode(), redundancy::AUTO, "the last call closed");
    }

    /// The §D7.1 automatic split: DRED for stereo and for the audio of any
    /// video call (video is the shed rung, its audio must survive it), LBRR
    /// for mono voice, nothing for non-Opus. The ladder's forced FEC overrides it.
    #[test]
    fn redundancy_derives_from_the_call_shape() {
        use super::redundancy;
        let derive = super::redundancy_for;
        assert_eq!(derive(redundancy::AUTO, AudioCodec::Opus, 1, false), redundancy::INBAND);
        assert_eq!(derive(redundancy::AUTO, AudioCodec::Opus, 2, false), redundancy::DRED);
        assert_eq!(derive(redundancy::AUTO, AudioCodec::Opus, 1, true), redundancy::DRED);
        assert_eq!(derive(redundancy::AUTO, AudioCodec::Pcm, 1, false), redundancy::OFF);
        assert_eq!(
            derive(redundancy::INBAND, AudioCodec::Opus, 2, true),
            redundancy::INBAND
        );
    }

    /// Marks set on a call reach whoever reads its broadcast, on the `ink`
    /// track (crate::ink), checked on the way in: a stroke naming no
    /// picture is dropped, and the sharer's screen flag comes along.
    #[test]
    fn marks_reach_a_listener_of_the_call() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);

        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let drawer = ticket.peer().to_string();
        let before: serde_json::Value =
            serde_json::from_str(crate::ink::media_ink_peers(call.handle, 0).to_str()).expect("our id");
        assert_eq!(before["peers"], serde_json::json!({}), "no leg yet");
        let marks = cr#"{"strokes":[{"id":1,"tool":"pen","color":2,"done":true,"p":[0,0,4095,4095]},{"id":2,"tool":"","p":[1,1]}],"size":[393,852],"screen":true}"#;
        assert_eq!(crate::ink::media_ink_set(call.handle, marks.into()), 0);
        assert_eq!(crate::ink::media_ink_set(call.handle, c"not json".into()), 2);
        assert_eq!(crate::ink::media_ink_set(0, marks.into()), 1, "unknown call");
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );

        // The peer is listed, with no marks, as soon as its leg opens; its
        // marks follow.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        let (peers, read) = loop {
            let text = crate::ink::media_ink_peers(call.handle, 0).to_str().to_owned();
            let read: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let drawn = read["peers"][&drawer]["strokes"]
                .as_array()
                .is_some_and(|strokes| !strokes.is_empty());
            if drawn || std::time::Instant::now() > deadline {
                break (text, read);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert_eq!(read["me"], drawer.as_str(), "our own id: {peers}");
        let theirs = &read["peers"][&drawer];
        assert_eq!(theirs["strokes"].as_array().map(Vec::len), Some(1), "{peers}");
        assert_eq!(theirs["strokes"][0]["p"][2], 4095);
        assert_eq!(theirs["screen"], true);
        assert_eq!(theirs["size"], serde_json::json!([393, 852]));
        let version = read["version"].as_u64().expect("version");
        assert_eq!(
            crate::ink::media_ink_peers(call.handle, version).to_str(),
            "",
            "nothing new"
        );
    }

    /// A member's camera word reaches a listener of its call (idfon-home
    /// docs/group-video-tiles.md §5.3): off at first, on once the switch is
    /// on, and `media_live_member_video` names it by the member's ticket.
    #[test]
    fn a_members_camera_reaches_a_listener_of_the_call() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);

        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let member = ticket.peer();
        assert_eq!(super::media_call_set_room(call.handle, 1), 0);
        assert_eq!(super::media_call_set_room(0, 1), 1, "unknown call");
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let heard = |want: crate::camera::Camera| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
            loop {
                let now = call.call.leg(&member).and_then(|leg| leg.camera.get());
                if now == Some(want) || std::time::Instant::now() > deadline {
                    break now;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        };
        assert_eq!(heard(crate::camera::Camera::Off), Some(crate::camera::Camera::Off));
        let video = || crate::tiles::media_live_member_video(call.handle).to_str().to_owned();
        let read: serde_json::Value = serde_json::from_str(&video()).expect("json");
        assert_eq!(read[&ticket_text], "off", "{read}");

        assert_eq!(super::media_live_set_video_enabled(call.handle, 1), 0);
        assert_eq!(heard(crate::camera::Camera::On), Some(crate::camera::Camera::On));
        let read: serde_json::Value = serde_json::from_str(&video()).expect("json");
        assert_eq!(read[&ticket_text], "on", "a direct path: {read}");
        assert_eq!(crate::tiles::media_live_tile_budget(call.handle), 1);
    }

    /// Silence never takes a member's picture away (idfon-home
    /// docs/group-video-tiles.md §5.8): a member with the camera on who stops
    /// talking keeps reading `on`, and the budget keeps its tile, through the
    /// end of each remark and through the pause backstop's refresh of their
    /// subscription. The refresh opens the camera track again, and the word
    /// was forgotten until the new track said it: the member read `off`, and
    /// their tile left, every 30 s they said nothing.
    #[test]
    fn a_silent_member_keeps_their_picture() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        let backstop = std::time::Duration::from_secs(4);
        let _backstop = ShortBackstop::set(backstop);
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        assert_eq!(super::media_call_set_room(call.handle, 1), 0);
        assert_eq!(super::media_live_set_video_enabled(call.handle, 1), 0);
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let video = || {
            let read: serde_json::Value =
                serde_json::from_str(crate::tiles::media_live_member_video(call.handle).to_str()).expect("json");
            read[&ticket_text].as_str().unwrap_or("none").to_owned()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while video() != "on" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let keeps = |what: &str, span: std::time::Duration| {
            let until = std::time::Instant::now() + span;
            while std::time::Instant::now() < until {
                assert_eq!(video(), "on", "{what}");
                assert_eq!(crate::tiles::media_live_tile_budget(call.handle), 1, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        for _ in 0..4 {
            let talker = Talker::start();
            keeps("talking", std::time::Duration::from_millis(1_200));
            drop(talker);
            keeps("a remark ended", std::time::Duration::from_millis(1_500));
        }
        let refreshes = super::PAUSE_REFRESHES.load(std::sync::atomic::Ordering::Relaxed);
        keeps("a long silence", 2 * backstop + std::time::Duration::from_secs(2));
        assert!(
            super::PAUSE_REFRESHES.load(std::sync::atomic::Ordering::Relaxed) > refreshes,
            "the pause backstop refreshed the subscription"
        );
        super::media_live_stop(call.handle);
        super::media_live_unsubscribe(call.handle);
        clear_playback_cb();
    }

    /// The health card's source of truth (docs/media-adaptation.md §C1): two
    /// in-process endpoints — publish through `start_live`, subscribe through
    /// the entry the shells call — yield a readable record *mid-call*, and
    /// `media_live_stop` folds it into the report `/health-check` files under
    /// the peer. Also pins the read-and-clear hand-off: one record ships once.
    #[test]
    fn live_call_serves_a_health_record_midcall_and_at_hangup() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);

        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        // Talking until the test ends: the record folds whatever the hang-up finds.
        let _talker = Talker::start();
        // An id-only ticket resolves through discovery; talk to the publisher
        // directly, the way the invite's `addr=` does, from a separate node.
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );

        // Playback starts once the decoder has frames; the record has something
        // to fold from that point (deadlock guard, not a latency budget).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while super::media_live_state(call.handle) != super::SUB_PLAYING && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(
            super::media_live_state(call.handle),
            super::SUB_PLAYING,
            "subscriber never started playing"
        );
        // The sampler ticks twice a second: one tick with audio in it.
        std::thread::sleep(std::time::Duration::from_millis(1_500));

        let live_json = crate::health::media_health_live_report().to_str().to_string();
        let live: idfon_media::health::CallRecord = serde_json::from_str(&live_json).expect("mid-call record JSON");
        assert!(live.duration_ms > 0, "mid-call duration: {live_json}");
        assert!(!live.timeline.is_empty(), "mid-call timeline: {live_json}");
        assert!(live.audio.frames > 0, "mid-call audio stats: {live_json}");
        assert!(
            !live.path_switches.is_empty(),
            "the path the call started on: {live_json}"
        );

        super::media_live_stop(call.handle);
        let ended_json = crate::health::media_health_last_report().to_str().to_string();
        let ended: idfon_media::health::CallRecord = serde_json::from_str(&ended_json).expect("hangup record JSON");
        assert!(ended.duration_ms >= live.duration_ms, "{ended_json}");
        assert!(!ended.timeline.is_empty() && ended.audio.frames > 0, "{ended_json}");
        assert!(
            crate::health::media_health_live_report().to_str().is_empty(),
            "no record shows after the stop"
        );
        assert!(
            crate::health::media_health_last_report().to_str().is_empty(),
            "the record ships exactly once"
        );

        super::media_live_unsubscribe(call.handle);
        clear_playback_cb();
    }

    /// Audio ABR runs one driver per call: a second call's publish leaves
    /// the first call's running (call waiting), and stopping a driver ends
    /// its per-session followers at once, not when their sessions close.
    #[test]
    fn audio_abr_drives_each_call_and_its_followers_stop_with_it() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let a = TestCall::open();
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 1);
        assert!(crate::abr::running(a.handle), "publishing Opus voice starts ABR");
        let b = TestCall::open();
        assert!(crate::abr::start(b.handle, "0.opus".into(), 36_000, 1));
        assert!(crate::abr::running(b.handle));
        assert!(crate::abr::running(a.handle), "another call's driver keeps running");
        crate::abr::stop(b.handle);
        assert!(!crate::abr::running(b.handle));
        assert!(crate::abr::running(a.handle), "stopping one call leaves the other");

        // A listener's session gets a follower; the driver's stop ends it
        // while the session stays open.
        let listener = remote_listener(&a);
        let addr = publisher_addr(a.handle);
        let node = listener.node.clone();
        let session = super::tokio_executor(async move { node.connect(addr).await.expect("dial the publisher") });
        let followers = crate::abr::followers(a.handle).expect("a's driver");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while followers.load(std::sync::atomic::Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            followers.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the driver follows the listener's session"
        );
        crate::abr::stop(a.handle);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while followers.load(std::sync::atomic::Ordering::Relaxed) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            followers.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the followers end with their driver"
        );
        assert!(
            session.connection().close_reason().is_none(),
            "the session is still open"
        );
        super::media_live_stop(a.handle);
        super::media_call_close(a.handle);
        super::media_call_close(b.handle);
        drop(session);
    }

    /// The health record follows one call and nothing carries into the next
    /// (call waiting, glare): a newer call's attach folds the older call's
    /// record and starts its own, another call's notes never land in it,
    /// the stop folds it, the close ends it and clears what was attached,
    /// and a call that stopped or closed never attaches again (an orphan
    /// record the next call continued).
    #[test]
    fn the_health_record_follows_one_call_and_nothing_carries_into_the_next() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let a = TestCall::open();
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 1);
        let listener = remote_listener(&a);
        let addr = publisher_addr(a.handle);
        let node = listener.node.clone();
        let session = super::tokio_executor(async move { node.connect(addr).await.expect("dial the publisher") });
        let conn = session.connection().clone();
        let attach = |call: &TestCall| {
            let (_tx, signals) = tokio::sync::watch::channel(crate::health::NetworkSignals::default());
            crate::health::attach(&call.call, &listener.endpoint, &conn, signals)
        };
        let frames = || -> u64 {
            let json = crate::health::media_health_live_report().to_str().to_string();
            let record: idfon_media::health::CallRecord = serde_json::from_str(&json).expect("live record");
            record.audio.frames
        };
        crate::health::media_health_last_report();

        assert!(attach(&a), "an open call attaches");
        assert_eq!(crate::health::sampling_call(), Some(a.handle));
        crate::health::note_frame(a.handle, 20_000, 20_000);
        assert_eq!(frames(), 1);
        // A LiquidCodec decode is the record's only when the call's own leg
        // ran it; an encode only while one call sends LiquidCodec.
        let liquid_decodes = || -> u64 {
            let json = crate::health::media_health_live_report().to_str().to_string();
            let record: idfon_media::health::CallRecord = serde_json::from_str(&json).expect("live record");
            record.liquid.map_or(0, |liquid| liquid.decode.frames)
        };
        let decode = |call: Option<u64>| {
            let note =
                || crate::health::note_liquid(crate::health::LiquidWay::Decode, std::time::Duration::from_millis(9));
            match call {
                Some(call) => super::tokio_executor(crate::health::in_call(call, async move { note() })),
                None => note(),
            }
        };
        decode(None);
        let other = a.handle + 1_000;
        decode(Some(other));
        crate::health::note_liquid(crate::health::LiquidWay::Encode, std::time::Duration::from_millis(9));
        assert_eq!(
            liquid_decodes(),
            0,
            "another call's, or nobody's, Liquid frames stay out"
        );
        decode(Some(a.handle));
        assert_eq!(liquid_decodes(), 1);

        // A newer call takes over: the older call's record folds, cut short,
        // and the newer one starts its own. The older record is the older
        // call's: no other call's read takes it.
        let b = TestCall::open();
        assert!(attach(&b), "a newer call attaches");
        assert_eq!(crate::health::sampling_call(), Some(b.handle));
        assert_eq!(frames(), 0, "the newer call's record starts empty");
        crate::health::note_frame(a.handle, 40_000, 20_000);
        assert_eq!(frames(), 0, "the older call's frames stay out of it");
        crate::health::note_frame(b.handle, 20_000, 20_000);
        assert_eq!(frames(), 1);
        assert!(!attach(&a), "an older call never takes health back");
        assert!(
            crate::health::network_summary(a.handle).is_none(),
            "the older call's status line shows no path of another call's"
        );
        // A call that ends with no record of its own ships nothing, not the
        // older call's unread one.
        let d = TestCall::open();
        super::media_call_close(d.handle);
        assert!(
            crate::health::media_health_last_report().to_str().is_empty(),
            "a hang-up never ships another call's record"
        );

        // The stop folds the record; a leg that attaches between it and the
        // close starts no second record.
        super::media_live_stop(b.handle);
        assert!(!crate::health::media_health_last_report().to_str().is_empty());
        assert!(!attach(&b), "a stopped call starts no second record");
        assert!(crate::health::media_health_last_report().to_str().is_empty());
        // Its close ends the record, ships no second one, and clears what it
        // attached.
        super::media_call_close(b.handle);
        assert_eq!(crate::health::sampling_call(), None);
        assert!(crate::health::media_health_last_report().to_str().is_empty());
        assert!(!crate::health::attached(), "nothing attached outlives the call");
        assert!(!attach(&b), "a closed call never attaches");

        // The older call's own hang-up ships its record, cut short where the
        // newer call took over.
        super::media_live_stop(a.handle);
        let folded = crate::health::media_health_last_report().to_str().to_string();
        let folded: idfon_media::health::CallRecord = serde_json::from_str(&folded).expect("the older record");
        assert_eq!(folded.audio.frames, 1, "the older call's record kept its own frames");
        assert_eq!(folded.liquid.map(|liquid| liquid.decode.frames), Some(1));
        assert!(
            crate::health::media_health_call_report(a.handle).to_str().is_empty(),
            "shipped once"
        );

        // A closed call never attaches: its orphan record would be the next
        // call's.
        super::media_call_close(a.handle);
        assert!(!attach(&a), "a closed call never attaches");
        assert_eq!(crate::health::sampling_call(), None);
        assert!(!crate::health::attached());

        let c = TestCall::open();
        assert!(attach(&c));
        assert_eq!(frames(), 0, "the next call starts clean");
        super::media_call_close(c.handle);
        assert_eq!(crate::health::sampling_call(), None);
        assert!(!crate::health::attached());
        assert!(!crate::health::media_health_last_report().to_str().is_empty());
        drop(session);
    }

    /// The health probe answers the far end of the call health follows and
    /// nobody else: whoever had the endpoint id could read how a call was
    /// going, and a few who never asked kept the far end's own probe out.
    #[test]
    fn only_the_far_end_reads_a_calls_health() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let a = TestCall::open();
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 1);
        let (far, stranger) = (remote_listener(&a), unadmitted_listener());
        let addr = publisher_addr(a.handle);
        let dial = |from: &super::MediaPlane, alpn: &'static [u8]| {
            let (endpoint, addr) = (from.endpoint.clone(), addr.clone());
            super::tokio_executor(async move { endpoint.connect(addr, alpn).await.expect("dial the publisher") })
        };
        let conn = dial(&far, iroh_live::node::ACCEPTED_ALPNS[0]);
        let attach = |call: &TestCall| {
            let (_tx, signals) = tokio::sync::watch::channel(crate::health::NetworkSignals::default());
            crate::health::attach(&call.call, &far.endpoint, &conn, signals)
        };
        let answered = |from: &super::MediaPlane| {
            let probe = crate::health::fetch_remote_leg(from.endpoint.clone(), addr.clone(), 1);
            super::tokio_executor(probe).is_some()
        };

        assert!(attach(&a));
        let _silent: Vec<_> = (0..4).map(|_| dial(&stranger, crate::health::HEALTH_ALPN)).collect();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(answered(&far));
        assert!(!answered(&stranger));
        let b = TestCall::open();
        assert!(attach(&b));
        assert!(!answered(&far), "their call is no longer the one health follows");
        super::media_call_close(b.handle);
        super::media_call_close(a.handle);
    }

    /// A stop is not always the hang-up: stereo, or an audio route that
    /// changes the channel count, stops and publishes again on the same
    /// handle. The record continues across it (its legs keep playing and do
    /// not attach again on their own), its legs attach again, and the
    /// hang-up ships the whole call once; the close then clears everything.
    #[test]
    fn a_republish_on_the_same_handle_continues_the_health_record() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let a = TestCall::open();
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 1);
        let listener = remote_listener(&a);
        let addr = publisher_addr(a.handle);
        let node = listener.node.clone();
        let session = super::tokio_executor(async move { node.connect(addr).await.expect("dial the publisher") });
        let conn = session.connection().clone();
        let attach = |call: &TestCall| {
            let (_tx, signals) = tokio::sync::watch::channel(crate::health::NetworkSignals::default());
            crate::health::attach(&call.call, &listener.endpoint, &conn, signals)
        };
        let frames = |json: &str| -> u64 {
            let record: idfon_media::health::CallRecord = serde_json::from_str(json).expect("a record");
            record.audio.frames
        };
        crate::health::media_health_last_report();
        assert!(attach(&a));
        crate::health::note_frame(a.handle, 20_000, 20_000);

        // Stereo on: stop, then publish again on the handle. The stop's
        // record is the call so far.
        super::media_live_stop(a.handle);
        let so_far = crate::health::media_health_last_report().to_str().to_string();
        assert_eq!(frames(&so_far), 1);
        assert_eq!(crate::health::sampling_call(), Some(a.handle), "the sampler runs on");
        // Muted, and Music & Stereo turned on: the republish unmuted.
        assert_eq!(super::media_live_set_audio_enabled(a.handle, 0), 0);
        assert!(crate::health::attached(), "an open call keeps what it attached");
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 2);
        assert!(!a.call.capture.sending_audio(), "still muted");
        assert_eq!(super::media_live_set_audio_enabled(a.handle, 1), 0);
        assert!(a.call.capture.sending_audio());
        assert_eq!(crate::health::sampling_call(), Some(a.handle));
        crate::health::note_frame(a.handle, 40_000, 20_000);
        assert!(attach(&a), "its legs attach again");
        assert_eq!(crate::health::sampling_call(), Some(a.handle));

        // Stereo off: the unread record so far is withdrawn at the
        // republish, so only the whole call ships.
        super::media_live_stop(a.handle);
        let _ticket = a.publish(AudioCodec::Opus, 48_000, 1);
        assert!(crate::health::media_health_last_report().to_str().is_empty());
        crate::health::note_frame(a.handle, 60_000, 20_000);
        let live = crate::health::media_health_live_report().to_str().to_string();
        assert_eq!(frames(&live), 3, "one record across both republishes");

        // The hang-up: the stop folds the whole call, a late leg is refused,
        // and the close ships no second record and clears everything.
        super::media_live_stop(a.handle);
        let whole = crate::health::media_health_last_report().to_str().to_string();
        assert_eq!(frames(&whole), 3);
        assert!(!attach(&a), "a leg between the stop and the close is refused");
        super::media_call_close(a.handle);
        assert_eq!(crate::health::sampling_call(), None);
        assert!(!crate::health::attached());
        assert!(!attach(&a));
        assert!(crate::health::media_health_last_report().to_str().is_empty());
        drop(session);
    }

    /// Hanging up the publication first leaves the listen leg resubscribing to
    /// a broadcast that is gone; that subscribe waits indefinitely, so the
    /// unsubscribe that follows must still end the leg (it hung the join).
    #[test]
    fn unsubscribe_ends_a_leg_resubscribing_to_a_gone_broadcast() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        let _talker = Talker::start();
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while super::media_live_state(call.handle) != super::SUB_PLAYING && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(
            super::media_live_state(call.handle),
            super::SUB_PLAYING,
            "subscriber never played"
        );

        super::media_live_stop(call.handle);
        // Past the first backoff (200 ms): the leg is back in `subscribe`.
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            super::media_live_unsubscribe(call.handle);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(std::time::Duration::from_secs(10)).is_ok(),
            "unsubscribe hung on a leg waiting for a gone broadcast"
        );
        clear_playback_cb();
    }

    /// One endpoint per identity: with the daemon running in this process (as
    /// on iOS), a call publishes on the endpoint of the identity it runs as
    /// (which a webhook-mode relay admits), a separate node can subscribe to
    /// it, and hanging up unmounts the call without closing the daemon's
    /// endpoint. A call as the anonymous identity rides the anonymous
    /// endpoint, never the named one (linkability).
    #[test]
    fn live_call_rides_the_in_process_identity_endpoint() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        let dir = std::env::temp_dir().join(format!("idfon-inproc-call-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("data dir");
        let socket = dir.join("d.sock");
        let config = idfon_daemon::DaemonConfig {
            socket: socket.clone(),
            data_dir: dir.join("data"),
            transport: None,
            idle_exit: None,
        };
        let daemon = std::thread::spawn(move || idfon_daemon::run_blocking(config));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let transport = loop {
            if let Some(transport) = idfon_daemon::in_process_transport("default") {
                break transport;
            }
            assert!(std::time::Instant::now() < deadline, "daemon never bound");
            std::thread::sleep(std::time::Duration::from_millis(100));
        };

        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        assert_eq!(
            ticket.peer(),
            transport.endpoint().id(),
            "call is on the identity endpoint"
        );
        assert_eq!(
            super::start_listen_leg(
                &call.call,
                remote_listener(&call),
                ticket,
                Some(publisher_addr(call.handle))
            ),
            0,
            "subscribe"
        );
        let talker = Talker::start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while super::media_live_state(call.handle) != super::SUB_PLAYING && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert_eq!(
            super::media_live_state(call.handle),
            super::SUB_PLAYING,
            "subscriber never played"
        );

        // A build before 0.20 dials moq-lite-06 (idfon-home docs/forks.md): the
        // identity endpoint takes it as a MoQ session.
        super::tokio_executor(async {
            let wait = std::time::Duration::from_secs(10);
            let old = super::bind_call_endpoint().await.expect("old build's endpoint");
            let connection = tokio::time::timeout(
                wait,
                old.connect(publisher_addr(call.handle), iroh_live::node::PREVIOUS_ALPN),
            )
            .await
            .expect("moq-lite-06 dial timed out")
            .expect("moq-lite-06 dial");
            let transport = moq_transport_iroh::Transport::new(connection).expect("a MoQ ALPN");
            let (session, _driver) = tokio::time::timeout(
                wait,
                moq_net::Client::new().connect(moq_net::clock::Instant::now(), transport),
            )
            .await
            .expect("moq-lite-06 handshake timed out")
            .expect("moq-lite-06 handshake");
            assert_eq!(session.version().alpn(), "moq-lite-06");
            old.close().await;
        });

        super::media_live_stop(call.handle);
        drop(talker);
        super::media_live_unsubscribe(call.handle);
        clear_playback_cb();
        assert!(!super::plane_live(), "the media plane is gone after hangup");
        assert!(
            !transport.endpoint().is_closed(),
            "hangup left the daemon's endpoint open"
        );

        // A call with a contact of the anonymous identity, once its card is
        // out (which starts its endpoint).
        assert!(
            idfon_daemon::in_process_transport("anonymous").is_none(),
            "the anonymous endpoint waits for its card to go out"
        );
        let export = serde_json::json!({
            "version": idfon_protocol::PROTOCOL_VERSION,
            "id": "export",
            "method": "contact.export",
            "params": {"identity": "anonymous"},
        });
        let (_, ok) = idfon_daemon::request_json(export.to_string().as_bytes()).expect("export");
        assert!(ok, "the anonymous card exports");
        let anonymous = idfon_daemon::in_process_transport("anonymous").expect("anonymous endpoint started");
        let anonymous_call = TestCall::open();
        assert_eq!(
            super::media_call_set_identity(anonymous_call.handle, c"anonymous".into()),
            0
        );
        let ticket: super::BroadcastTicket = anonymous_call
            .publish(AudioCodec::Opus, 48_000, 1)
            .parse()
            .expect("ticket");
        assert_eq!(ticket.peer(), anonymous.endpoint().id(), "on the anonymous endpoint");
        assert_ne!(ticket.peer(), transport.endpoint().id(), "never on the named one");
        assert_eq!(
            super::media_call_set_identity(anonymous_call.handle, c"default".into()),
            2,
            "a publishing call keeps its identity"
        );
        drop(anonymous_call);
        assert!(!super::plane_live(), "the anonymous plane goes with its call");

        let mut client = idfon_client::Client::connect(&socket.to_string_lossy()).expect("connect");
        let shutdown = serde_json::json!({
            "version": idfon_protocol::PROTOCOL_VERSION,
            "id": "shutdown",
            "method": "daemon.shutdown",
            "params": {},
        });
        client.request(shutdown.to_string().as_bytes()).expect("shutdown");
        daemon.join().expect("daemon thread").expect("daemon exit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stereo E2E without hardware (docs/stereo-calls.md): a shell-pushed
    /// L=440 / R=880 Hz tone through the real MoQ publish → decode path must
    /// arrive with channel separation intact. Direct addressing keeps it
    /// deterministic — a LiveTicket is id-only and resolves via the relay lookup.
    #[test]
    fn stereo_tone_roundtrip_keeps_channel_separation() {
        use std::sync::atomic::Ordering;

        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        // No speaker in CI: the shell render callback is a no-op sink.
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket_text = call.publish(AudioCodec::Opus, 48_000, 2);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        // Talk to the in-process publisher's address directly, from a separate node.
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        // Talking for the whole decode.
        let talker = Talker::stereo();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let decoded_before = super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let watchdog = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // Deadlock guard, not a latency budget: the round trip must
                // finish eventually, however loaded the machine is. What the
                // test asserts is the captured audio, not the wall clock.
                // 4 s of it is plenty.
                for _ in 0..150 {
                    let decoded = super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed) - decoded_before;
                    if stop.load(Ordering::Relaxed) || decoded >= 200 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                stop.store(true, Ordering::Relaxed);
            })
        };
        let mut samples = Vec::new();
        let mut timing = String::new();
        let mut decoded_total = 0;
        let mut channels = 0u32;
        let ended = super::tokio_executor(async {
            super::subscribe_decode_once(
                &call.call,
                listener.clone(),
                ticket,
                Some(addr),
                &stop,
                Some(&mut samples),
                Some(&mut timing),
                &mut decoded_total,
                std::time::Instant::now(),
                1,
                &mut channels,
                &mut super::LegRetry::default(),
            )
            .await
        });
        drop(talker);
        stop.store(true, Ordering::Relaxed);
        watchdog.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        assert!(ended.expect("decode"), "watchdog should end the decode");
        assert_eq!(channels, 2, "stereo catalog must decode as stereo");
        assert!(samples.len() > 48_000, "capture too short: {}", samples.len());

        // Single-frequency correlation per channel over 100 ms Hann windows,
        // summed, skipping the encoder's first 0.2 s. 440 Hz must sit in ch0,
        // 880 Hz in ch1, and stay out of the other one. Per window, not one
        // sum over the capture: a gap the send pump padded shifts a tone's
        // phase, and the shifts cancelled the 880 Hz sum below the bar in a
        // full-suite run (2026-12-15).
        const WINDOW: usize = 4_800;
        let frames = samples.len() / 2;
        let magnitude = |channel: usize, freq: f64| -> f64 {
            let mut total = 0.0;
            let mut at = 48_000 / 5;
            while at + WINDOW <= frames {
                let (mut re, mut im) = (0.0f64, 0.0f64);
                for k in 0..WINDOW {
                    let hann = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * k as f64 / (WINDOW - 1) as f64).cos();
                    let x = f64::from(samples[(at + k) * 2 + channel]) * hann;
                    let phase = 2.0 * std::f64::consts::PI * freq * k as f64 / 48_000.0;
                    re += x * phase.cos();
                    im += x * phase.sin();
                }
                total += (re * re + im * im).sqrt();
                at += WINDOW;
            }
            total
        };
        let low = magnitude(0, 440.0);
        let high = magnitude(1, 880.0);
        eprintln!(
            "DIAG samples={} ch0: 440={low:.1} 880={:.1} | ch1: 440={:.1} 880={high:.1}",
            samples.len(),
            magnitude(0, 880.0),
            magnitude(1, 440.0),
        );
        assert!(low > 5.0 * magnitude(0, 880.0), "ch0 must carry 440 Hz");
        assert!(high > 5.0 * magnitude(1, 440.0), "ch1 must carry 880 Hz");
        assert!(low > 5.0 * magnitude(1, 440.0), "440 Hz must stay out of ch1");
        assert!(high > 5.0 * magnitude(0, 880.0), "880 Hz must stay out of ch0");
    }

    /// LiquidCodec through the real MoQ publish → decode path, with a stand-in codec registered through the same C
    /// callbacks the shell uses: a packet is the frame's mean, decoding yields a constant frame of it. Checks the
    /// 80 ms framing, the catalog, the decoder, and that the profile is refused before registration.
    #[test]
    fn liquid_profile_roundtrips_through_the_registered_codec() {
        use std::ffi::c_void;
        use std::sync::atomic::Ordering;

        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        moq_audio::external::register_liquid(None);
        let refused =
            super::media_live_start_with_profile(call.handle, 1, 0, c"push".into(), c"liquid".into(), 24_000, 1);
        assert!(
            refused.to_str().is_empty(),
            "liquid must be refused with no codec registered"
        );

        unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
            Box::into_raw(Box::new(0f32)) as *const c_void
        }
        unsafe extern "C" fn free(h: *const c_void) {
            drop(unsafe { Box::from_raw(h as *mut f32) });
        }
        unsafe extern "C" fn encode(_: *const c_void, pcm: *const f32, n: usize, out: *mut u8, cap: usize) -> i32 {
            assert_eq!(n, 1920);
            assert!(cap >= 4);
            let pcm = unsafe { std::slice::from_raw_parts(pcm, n) };
            let mean = pcm.iter().sum::<f32>() / n as f32;
            unsafe { std::ptr::copy_nonoverlapping(mean.to_le_bytes().as_ptr(), out, 4) };
            4
        }
        unsafe extern "C" fn decode(h: *const c_void, p: *const u8, len: usize, out: *mut f32, cap: usize) -> i32 {
            assert_eq!(len, 4);
            let mut b = [0u8; 4];
            unsafe { std::ptr::copy_nonoverlapping(p, b.as_mut_ptr(), 4) };
            let v = f32::from_le_bytes(b);
            unsafe { *(h as *mut f32) = v };
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(v);
            1920
        }
        unsafe extern "C" fn recover(
            h: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            out: *mut f32,
            cap: usize,
        ) -> i32 {
            let v = unsafe { *(h as *const f32) };
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(v);
            1920
        }
        unsafe extern "C" fn discard(_: *const c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        crate::liquid::media_liquid_register(std::ptr::null(), new, encode, free, new, decode, recover, free, 400);
        assert_eq!(crate::liquid::media_liquid_available(), 1);
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);

        let ticket_text = call.publish(AudioCodec::Liquid, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);

        // 0.25 for the whole push, in 20 ms chunks as the shell does, a little faster than real time so the
        // 20 ms pump never pads a chunk with silence (the capture-side trim bounds the backlog).
        let decoded_before = super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let pusher = std::thread::spawn(move || {
            // Push only once the subscriber decodes (the pump's silence padding), so the whole
            // signal reaches it: a live track doesn't replay what was sent before the subscribe,
            // and a slow first subscribe (cold caches) otherwise misses most of a 2.8 s push.
            let waited = std::time::Instant::now();
            while super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed) == decoded_before
                && waited.elapsed() < std::time::Duration::from_secs(8)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            // 80 ms bursts every 70 ms: the capture-side trim then keeps ~160 ms of slack for the pump.
            for _ in 0..40u32 {
                let frame = vec![0.25f32; 1920];
                unsafe { super::media_audio_push_frames(frame.as_ptr(), 1920, 1) };
                std::thread::sleep(std::time::Duration::from_millis(70));
            }
        });
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // Until the whole push is sent, and a second more for its end
                // to arrive.
                pusher.join().unwrap();
                std::thread::sleep(std::time::Duration::from_secs(1));
                stop.store(true, Ordering::Relaxed);
            })
        };
        let mut samples = Vec::new();
        let mut timing = String::new();
        let mut decoded_total = 0;
        let mut channels = 0u32;
        let ended = super::tokio_executor(async {
            super::subscribe_decode_once(
                &call.call,
                listener.clone(),
                ticket,
                Some(addr),
                &stop,
                Some(&mut samples),
                Some(&mut timing),
                &mut decoded_total,
                std::time::Instant::now(),
                1,
                &mut channels,
                &mut super::LegRetry::default(),
            )
            .await
        });
        stop.store(true, Ordering::Relaxed);
        watchdog.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        moq_audio::external::register_liquid(None);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        assert!(ended.expect("decode"), "watchdog should end the decode");
        assert_eq!(channels, 1, "liquid decodes mono");
        // Output is 48 kHz (resampled from the codec's 24 kHz). Skip the start (silence, then the resampler's ramp).
        assert!(samples.len() > 48_000, "capture too short: {}", samples.len());
        // The push lasts 3 s: measure 0.5-2.5 s after the signal starts.
        let first = samples.iter().position(|s| s.abs() > 1e-3).expect("decoded signal");
        let tail = &samples[first + 24_000..first + 120_000];
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        let at_level = tail.iter().filter(|s| (**s - 0.25).abs() < 0.01).count() as f32 / tail.len() as f32;
        eprintln!(
            "DIAG at_level={at_level:.3} underrun_samples={} overflow_samples={}",
            call.call.capture.underruns.load(Ordering::Relaxed),
            call.call.capture.overflows.load(Ordering::Relaxed)
        );
        let nonzero = samples.iter().filter(|s| s.abs() > 1e-4).count();
        eprintln!(
            "DIAG liquid samples={} nonzero={nonzero} decoded_total={decoded_total} pushed={} encoded={} steady mean={mean:.4}\n{timing}",
            samples.len(),
            super::AUDIO_SAMPLES_PUSHED.load(Ordering::Relaxed),
            super::AUDIO_FRAMES_ENCODED.load(Ordering::Relaxed),
        );
        assert!((mean - 0.25).abs() < 0.01, "steady level should be 0.25, got {mean}");
        assert!(
            at_level > 0.95,
            "nearly every steady sample should decode at 0.25, got {at_level}"
        );
    }

    /// A LiquidCodec rendition names the model its publisher loaded, and a subscriber on another
    /// model plays the call's Opus rendition instead of decoding with the wrong model; on the same
    /// model it plays LiquidCodec.
    #[test]
    fn a_liquid_rendition_from_another_model_plays_opus() {
        use std::ffi::c_void;

        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
            Box::into_raw(Box::new(0f32)) as *const c_void
        }
        unsafe extern "C" fn free(h: *const c_void) {
            drop(unsafe { Box::from_raw(h as *mut f32) });
        }
        unsafe extern "C" fn encode(_: *const c_void, _: *const f32, _: usize, out: *mut u8, _: usize) -> i32 {
            unsafe { std::ptr::copy_nonoverlapping(0f32.to_le_bytes().as_ptr(), out, 4) };
            4
        }
        unsafe extern "C" fn decode(_: *const c_void, _: *const u8, _: usize, out: *mut f32, cap: usize) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.0);
            1920
        }
        unsafe extern "C" fn recover(
            _: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            out: *mut f32,
            cap: usize,
        ) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.0);
            1920
        }
        unsafe extern "C" fn discard(_: *const c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(
            crate::liquid::media_liquid_set_model(c"pack-1".into()),
            1,
            "no codec registered yet"
        );
        crate::liquid::media_liquid_register(std::ptr::null(), new, encode, free, new, decode, recover, free, 400);
        assert_eq!(
            crate::liquid::media_liquid_set_model(c"pack 1".into()),
            1,
            "not a model id"
        );
        assert_eq!(crate::liquid::media_liquid_set_model(c"pack-1".into()), 0);
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"liquid".into());

        let ticket: super::BroadcastTicket = call.publish(AudioCodec::Liquid, 24_000, 1).parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        let status = call.call.state().publication.as_ref().unwrap().broadcast().status();
        let published: Vec<String> = status.borrow().renditions.keys().cloned().collect();
        assert_eq!(
            published,
            ["0.liquid.pack-1", "1.opus"],
            "the LiquidCodec track names its model"
        );

        // The rendition this side's leg chooses, read as soon as it chose.
        let chosen = |listener: &Arc<super::MediaPlane>| {
            *call.call.incoming_codec.lock().unwrap() = None;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (mut decoded_total, mut channels, mut leg) = (0, 0u32, super::LegRetry::default());
            super::tokio_executor(async {
                let decode = super::subscribe_decode_once(
                    &call.call,
                    listener.clone(),
                    ticket.clone(),
                    Some(addr.clone()),
                    &stop,
                    None,
                    None,
                    &mut decoded_total,
                    std::time::Instant::now(),
                    1,
                    &mut channels,
                    &mut leg,
                );
                tokio::pin!(decode);
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let mut codec = None;
                loop {
                    tokio::select! {
                        _ = &mut decode => break,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                            codec = codec.or_else(|| call.call.incoming_codec.lock().unwrap().clone());
                            if codec.is_some() || tokio::time::Instant::now() >= deadline {
                                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }
                codec
            })
        };
        // This side now runs another pack: the publisher's LiquidCodec is not for it.
        assert_eq!(crate::liquid::media_liquid_set_model(c"pack-2".into()), 0);
        assert_eq!(chosen(&listener).as_deref(), Some("opus"), "another model plays Opus");
        // No model named here while the publisher names one: Opus too.
        assert_eq!(crate::liquid::media_liquid_set_model(c"".into()), 0);
        assert_eq!(
            chosen(&listener).as_deref(),
            Some("opus"),
            "one side unnamed plays Opus"
        );
        assert_eq!(crate::liquid::media_liquid_set_model(c"pack-1".into()), 0);
        assert_eq!(
            chosen(&listener).as_deref(),
            Some("liquid"),
            "the same model plays LiquidCodec"
        );

        super::media_live_stop(call.handle);
        clear_playback_cb();
        moq_audio::external::register_liquid(None);
        assert_eq!(crate::liquid::media_liquid_set_model(c"".into()), 0);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
    }

    /// Two audio renditions through the real MoQ path: the publisher offers LiquidCodec (a stand-in that
    /// carries each frame's RMS) and Opus; the subscriber prefers LiquidCodec, then — when the codec goes
    /// away mid-call — switches to Opus on its own, without a gap the listener would hear.
    #[test]
    fn audio_renditions_switch_mid_call_without_a_gap() {
        use std::ffi::c_void;
        use std::sync::atomic::Ordering;

        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();

        unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
            Box::into_raw(Box::new(0f32)) as *const c_void
        }
        unsafe extern "C" fn free(h: *const c_void) {
            drop(unsafe { Box::from_raw(h as *mut f32) });
        }
        unsafe extern "C" fn encode(_: *const c_void, pcm: *const f32, n: usize, out: *mut u8, _: usize) -> i32 {
            let pcm = unsafe { std::slice::from_raw_parts(pcm, n) };
            let rms = (pcm.iter().map(|s| s * s).sum::<f32>() / n as f32).sqrt();
            unsafe { std::ptr::copy_nonoverlapping(rms.to_le_bytes().as_ptr(), out, 4) };
            4
        }
        unsafe extern "C" fn decode(h: *const c_void, p: *const u8, _: usize, out: *mut f32, cap: usize) -> i32 {
            let mut b = [0u8; 4];
            unsafe { std::ptr::copy_nonoverlapping(p, b.as_mut_ptr(), 4) };
            let v = f32::from_le_bytes(b);
            unsafe { *(h as *mut f32) = v };
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(v);
            1920
        }
        unsafe extern "C" fn recover(
            h: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            out: *mut f32,
            cap: usize,
        ) -> i32 {
            let v = unsafe { *(h as *const f32) };
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(v);
            1920
        }
        unsafe extern "C" fn discard(_: *const c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        crate::liquid::media_liquid_register(std::ptr::null(), new, encode, free, new, decode, recover, free, 400);
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"liquid".into());

        let ticket_text = call.publish(AudioCodec::Liquid, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        let status = call.call.state().publication.as_ref().unwrap().broadcast().status();
        let published: Vec<String> = status.borrow().renditions.keys().cloned().collect();
        assert_eq!(
            published,
            vec!["0.liquid".to_string(), "1.opus".to_string()],
            "both renditions published, named in publisher order"
        );

        // Every timing below runs from the subscriber's first decoded frame, not from the
        // publish: a subscribe through a relay takes seconds (a fresh test binary may lack
        // macOS local-network permission), and a fixed schedule would then unregister the
        // codec before the subscriber ever chose it.
        let decoded_before = super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let decoding = move || {
            let waited = std::time::Instant::now();
            while super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed) == decoded_before
                && waited.elapsed() < std::time::Duration::from_secs(10)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        // A 440 Hz tone at RMS ~0.177, in 80 ms bursts a little faster than real time.
        let pusher = std::thread::spawn(move || {
            decoding();
            for burst in 0..90u32 {
                let frame: Vec<f32> = (0..1920)
                    .map(|n| {
                        let t = (burst as usize * 1920 + n) as f32 / 24_000.0;
                        (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.25
                    })
                    .collect();
                unsafe { super::media_audio_push_frames(frame.as_ptr(), 1920, 1) };
                std::thread::sleep(std::time::Duration::from_millis(70));
            }
        });
        // LiquidCodec goes away 3 s in: the subscriber must move to Opus by itself.
        let unregister = std::thread::spawn(move || {
            decoding();
            std::thread::sleep(std::time::Duration::from_secs(3));
            moq_audio::external::register_liquid(None);
        });
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                // 7 s of decoding: past the switch at 3 s, inside the 6.3 s push plus slack,
                // before a silent (DTX) tail could read as a stall.
                decoding();
                for _ in 0..70 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                stop.store(true, Ordering::Relaxed);
            })
        };
        let (mut samples, mut timing, mut decoded_total, mut channels) = (Vec::new(), String::new(), 0, 0u32);
        let mut codec_seen = Vec::new();
        let ended = super::tokio_executor(async {
            let mut stalls = super::LegRetry::default();
            let decode = super::subscribe_decode_once(
                &call.call,
                listener.clone(),
                ticket,
                Some(addr),
                &stop,
                Some(&mut samples),
                Some(&mut timing),
                &mut decoded_total,
                std::time::Instant::now(),
                1,
                &mut channels,
                &mut stalls,
            );
            tokio::pin!(decode);
            loop {
                tokio::select! {
                    ended = &mut decode => break ended,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                        let codec = call.call.incoming_codec.lock().unwrap().clone();
                        if codec_seen.last() != Some(&codec) { codec_seen.push(codec); }
                    }
                }
            }
        });
        pusher.join().unwrap();
        unregister.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        watchdog.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        super::media_live_set_audio_preference(call.handle, c"".into());
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        assert!(ended.expect("decode"), "watchdog should end the decode");
        let codecs: Vec<String> = codec_seen.into_iter().flatten().collect();
        eprintln!("DIAG codecs over time: {codecs:?}");
        assert_eq!(
            codecs.first().map(String::as_str),
            Some("liquid"),
            "starts on the preferred codec"
        );
        assert_eq!(
            codecs.last().map(String::as_str),
            Some("opus"),
            "switches when LiquidCodec goes away"
        );

        // Level per 100 ms window (48 kHz mono) across the tone: no audible hole at the switch.
        let first = samples.iter().position(|s| s.abs() > 1e-3).expect("signal");
        let last = samples.iter().rposition(|s| s.abs() > 1e-3).expect("signal");
        let windows: Vec<f32> = samples[first + 4_800..last.saturating_sub(4_800)]
            .chunks(4_800)
            .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt())
            .collect();
        let quiet = windows.iter().filter(|rms| **rms < 0.05).count();
        eprintln!(
            "DIAG windows={} quiet={quiet} min_rms={:.3}",
            windows.len(),
            windows.iter().cloned().fold(f32::MAX, f32::min)
        );
        assert!(windows.len() > 30, "tone too short: {} windows", windows.len());
        assert!(quiet <= 1, "{quiet} silent 100 ms windows around the switch");
    }

    /// A hand-made broadcast of Opus tracks, each written 20 ms at a time by
    /// the test's own clock: what a switch between renditions meets when one
    /// of them is slow, or ends.
    struct Tracks {
        broadcast: moq_net::broadcast::Producer,
        catalog: moq_mux::catalog::Producer,
    }

    impl Tracks {
        /// Offers `name`; nothing is on it yet. The leg plays the lowest
        /// number it is offered (`N.opus`).
        fn offer(&self, name: &str) -> moq_audio::encode::Producer {
            let mono = moq_audio::Layout::from_channels(1).unwrap();
            let mut options = moq_audio::encode::Options::default();
            options.track = Some(name.into());
            options.config = moq_audio::encode::Config::new(48_000, mono);
            options.config.codec = moq_audio::encode::Codec::Opus;
            let input = moq_audio::encode::Input::new(48_000, mono);
            moq_audio::encode::Producer::new(&self.broadcast, self.catalog.clone(), input, &options).expect("track")
        }
    }

    /// Writes tick `n` (20 ms from `n * 20 ms`) of a tone.
    fn write_tone(track: &mut moq_audio::encode::Producer, n: u64, hz: f32) {
        let pcm: Vec<u8> = (n * 960..(n + 1) * 960)
            .flat_map(|at| {
                let t = (at % 48_000) as f32 / 48_000.0;
                ((2.0 * std::f32::consts::PI * hz * t).sin() * 0.25).to_le_bytes()
            })
            .collect();
        let timestamp = moq_net::Timestamp::from_micros(n * 20_000).unwrap();
        track
            .write(&super::AudioFrame::new(timestamp, bytes::Bytes::from(pcm)))
            .expect("write");
    }

    /// What one attempt of a leg played of a [`Tracks`] broadcast.
    struct Played {
        result: anyhow::Result<bool>,
        samples: Vec<f32>,
        /// Each written frame: arrival, first timestamp and length, in µs.
        frames: Vec<(u64, u64, u64)>,
    }

    impl Played {
        /// The longest wait between two frames that arrived past `from` µs.
        fn longest_wait(&self, from: u64) -> u64 {
            let frames = self.frames.windows(2).filter(|pair| pair[0].0 >= from);
            frames.map(|pair| pair[1].0 - pair[0].0).max().unwrap_or(u64::MAX)
        }

        /// The most that played twice, and that was left out, between two frames.
        fn overlap_and_gap(&self) -> (u64, u64) {
            self.frames.windows(2).fold((0, 0), |(overlap, gap), pair| {
                let (end, next) = (pair[0].1 + pair[0].2, pair[1].1);
                (overlap.max(end.saturating_sub(next)), gap.max(next.saturating_sub(end)))
            })
        }

        /// Whether the last half second is the tone `hz`, not `other`.
        fn ends_on(&self, hz: f32, other: f32) -> bool {
            let tail = &self.samples[self.samples.len().saturating_sub(24_000)..];
            tone_power(tail, hz) > 100.0 * tone_power(tail, other)
        }
    }

    /// Runs one attempt of a leg on a [`Tracks`] broadcast for `ticks` of
    /// 20 ms; `script` is called at each with its number, in real time.
    fn hear_tracks(ticks: u64, script: impl FnOnce(&Tracks) -> Box<dyn FnMut(u64) + Send>) -> Played {
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        let call = TestCall::open();
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let mut far: Publisher<moq_net::broadcast::Producer> = publisher();
        let catalog = moq_mux::catalog::Producer::new(&mut far.broadcast, moq_mux::catalog::Config::default());
        let tracks = Tracks {
            broadcast: far.broadcast.clone(),
            catalog: catalog.expect("catalog"),
        };
        let mut tick = script(&tracks);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let clock = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                for n in 0..ticks {
                    let due = started + std::time::Duration::from_millis(20) * n as u32;
                    std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
                    tick(n);
                }
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                tick
            })
        };
        let listener = unadmitted_listener();
        let ticket: super::BroadcastTicket = far.ticket.parse().expect("ticket");
        let addr = serde_json::from_str(&far.addr).expect("addr");
        let (mut samples, mut timing) = (Vec::new(), String::new());
        let result = super::tokio_executor(super::subscribe_decode_once(
            &call.call,
            listener.clone(),
            ticket,
            Some(addr),
            &stop,
            Some(&mut samples),
            Some(&mut timing),
            &mut 0,
            std::time::Instant::now(),
            1,
            &mut 0,
            &mut super::LegRetry::default(),
        ));
        // An attempt that ended before the script did leaves it to run out.
        drop(clock.join().unwrap());
        clear_playback_cb();
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
            far.router.shutdown().await.ok();
            far.node.shutdown().await;
            far.endpoint.close().await;
        });
        let frames = timing
            .lines()
            .map(|line| {
                let row: Vec<&str> = line.split(',').collect();
                let number = |at: usize| row[at].parse::<u64>().expect("a timing row");
                (number(1), number(3), number(5) * 1_000_000 / 48_000)
            })
            .collect();
        Played {
            result,
            samples,
            frames,
        }
    }

    /// The offered rendition's encoder is slow, or never delivers: the leg
    /// reads the one it plays all the while, however often it tries.
    #[test]
    fn the_old_track_plays_on_while_the_next_one_opens() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Offered at 2 s, and silent until 8 s: past one whole opening.
        let heard = hear_tracks(600, |tracks| {
            let mut old = tracks.offer("1.opus");
            let tracks = Tracks {
                broadcast: tracks.broadcast.clone(),
                catalog: tracks.catalog.clone(),
            };
            let mut new = None;
            Box::new(move |n| {
                write_tone(&mut old, n, 440.0);
                if n == 100 {
                    new = Some(tracks.offer("0.opus"));
                }
                if let Some(new) = new.as_mut().filter(|_| n >= 400) {
                    write_tone(new, n, 880.0);
                }
            })
        });
        assert!(heard.result.as_ref().expect("the attempt lasts"), "ended by the test");
        let wait = heard.longest_wait(1_000_000) / 1_000;
        assert!(wait < 400, "no audio for {wait} ms while a track opened");
        assert!(heard.ends_on(880.0, 440.0), "moved once the track delivered");
    }

    /// The new track starts with what the publisher still holds of it, up to
    /// 250 ms back: every frame of that was heard on the old one.
    #[test]
    fn a_cut_over_plays_nothing_twice() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let heard = hear_tracks(300, |tracks| {
            let mut old = tracks.offer("1.opus");
            let tracks = Tracks {
                broadcast: tracks.broadcast.clone(),
                catalog: tracks.catalog.clone(),
            };
            let mut new = None;
            Box::new(move |n| {
                write_tone(&mut old, n, 440.0);
                if n == 100 {
                    let mut track = tracks.offer("0.opus");
                    for back in 60..100 {
                        write_tone(&mut track, back, 880.0);
                    }
                    new = Some(track);
                }
                if let Some(new) = new.as_mut() {
                    write_tone(new, n, 880.0);
                }
            })
        });
        assert!(heard.result.as_ref().expect("the attempt lasts"), "ended by the test");
        assert!(heard.ends_on(880.0, 440.0), "moved to the new track");
        let (overlap, gap) = heard.overlap_and_gap();
        assert!(overlap <= 100, "{overlap} us played twice");
        assert!(gap <= 60_000, "{gap} us left out");
    }

    /// The old track ends while the new one opens (its encoder gave up): the
    /// opening goes on, and the attempt with it.
    #[test]
    fn a_track_that_ends_mid_switch_hands_over_to_the_next_one() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let heard = hear_tracks(350, |tracks| {
            let mut old = Some(tracks.offer("1.opus"));
            let tracks = Tracks {
                broadcast: tracks.broadcast.clone(),
                catalog: tracks.catalog.clone(),
            };
            let (mut new, mut ended) = (None, None);
            Box::new(move |n| {
                if let Some(old) = old.as_mut() {
                    write_tone(old, n, 440.0);
                }
                match n {
                    100 => new = Some(tracks.offer("0.opus")),
                    // Up to 500 ms to the next look at the catalog, and well
                    // inside the opening that starts then.
                    160 => ended = old.take().map(|old| old.finish().expect("finish")),
                    _ => {}
                }
                if let Some(new) = new.as_mut().filter(|_| n >= 165) {
                    write_tone(new, n, 880.0);
                }
                let _ = &ended;
            })
        });
        assert!(
            heard.result.as_ref().expect("the attempt outlives its first track"),
            "ended by the test"
        );
        assert!(heard.ends_on(880.0, 440.0), "moved to the new track");
        let wait = heard.longest_wait(1_000_000) / 1_000;
        assert!(wait < 600, "no audio for {wait} ms");
    }

    #[test]
    fn a_cut_over_drops_what_was_heard_and_never_mutes_the_new_track() {
        let frame = |pts_ms: u64, ms: usize| {
            let timestamp = moq_net::Timestamp::from_micros(pts_ms * 1_000).unwrap();
            // Stereo: each frame's samples count up, so a trim shows.
            let pcm: Vec<u8> = (0..ms * 48)
                .flat_map(|n| [n as f32, -(n as f32)])
                .flat_map(f32::to_le_bytes)
                .collect();
            super::AudioFrame::new(timestamp, bytes::Bytes::from(pcm))
        };
        let ms = |frame: &super::AudioFrame| {
            let samples = frame.data.len() / 4 / 2;
            (frame.timestamp.as_micros().unwrap() / 1_000, samples / 48)
        };
        let mut heard = Some(1_000_000);
        assert!(super::unheard(&mut heard, frame(900, 20), 2).is_none());
        assert!(
            super::unheard(&mut heard, frame(980, 20), 2).is_none(),
            "up to it exactly"
        );
        let first = super::unheard(&mut heard, frame(990, 20), 2).expect("reaches past it");
        assert_eq!(ms(&first), (1_000, 10), "only the rest of it");
        assert_eq!(first.data[..4], 480f32.to_le_bytes());
        assert_eq!(first.data[4..8], (-480f32).to_le_bytes(), "the channels stay in place");
        assert_eq!(heard, None);
        // Reordered later, nothing is dropped any more.
        assert_eq!(ms(&super::unheard(&mut heard, frame(500, 20), 2).unwrap()), (500, 20));

        // A track counting from elsewhere plays from its first frame.
        let mut heard = Some(90_000_000);
        let first = super::unheard(&mut heard, frame(20, 20), 2).expect("another timeline");
        assert_eq!((ms(&first), heard), ((20, 20), None));
    }

    /// A group call back in the foreground: one member still arriving does
    /// not answer for the others, whose dead legs keep the short window until
    /// they have audio of their own; and a member who is gone costs one quick
    /// retry, not a retry without a wait for the rest of the call.
    #[test]
    fn each_leg_answers_a_kick_itself() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        let (mut alive, mut dead) = (super::LegRetry::default(), super::LegRetry::default());
        for _ in 0..5 {
            dead.retry_backoff();
        }
        assert!(!dead.kicked(&call.call) && !dead.kick_skips_backoff(&call.call));

        super::media_live_reconnect();
        assert!(alive.kicked(&call.call) && dead.kicked(&call.call));
        alive.answer_kick(&call.call);
        assert!(!alive.kicked(&call.call), "its frames arrive");
        assert!(dead.kicked(&call.call), "another leg's do not");

        assert!(dead.kick_skips_backoff(&call.call), "tried again at once");
        assert_eq!(
            dead.retry_backoff(),
            std::time::Duration::from_millis(200),
            "and soon after"
        );
        assert!(!dead.kick_skips_backoff(&call.call), "once per kick");
        super::media_live_reconnect();
        assert!(dead.kick_skips_backoff(&call.call), "the next return counts again");
        dead.answer_kick(&call.call);
        assert!(!dead.kicked(&call.call) && !dead.kick_skips_backoff(&call.call));
    }

    /// A frame the encoder cannot take (an odd size while a window resizes)
    /// is skipped; it used to end the source, and the call's video with it.
    #[test]
    fn a_frame_that_does_not_convert_is_skipped() {
        let capture = Arc::new(super::Capture::new());
        capture.video_enabled.store(true, std::sync::atomic::Ordering::Relaxed);
        let (_watching, demand) = tokio::sync::watch::channel(true);
        *super::lock(&capture.demand) = Some(demand);
        let mut frames = super::video_stream(capture.clone());
        let park = |width: u32, height: u32, len: usize| {
            capture.park_frame(
                width,
                height,
                super::Pixels::Rgba(vec![0; len]),
                0,
                0,
                std::time::Instant::now(),
            );
        };
        super::tokio_executor(async move {
            use n0_future::StreamExt as _;
            let mut next =
                async |within: u64| tokio::time::timeout(std::time::Duration::from_millis(within), frames.next()).await;
            park(5, 4, 5 * 4 * 4);
            assert!(next(100).await.is_err(), "an odd width: skipped, the stream goes on");
            park(4, 4, 7);
            assert!(next(100).await.is_err(), "a short buffer");
            park(4, 4, 4 * 4 * 4);
            let frame = next(1_000).await.expect("in time").expect("the stream goes on");
            assert_eq!((frame.surface.width(), frame.surface.height()), (4, 4));
        });
    }

    /// Padded and interleaved camera planes come out packed, and planes too
    /// short for the picture are refused instead of read past their end.
    #[test]
    fn camera_planes_pack_to_i420() {
        // 4 x 2 with 6-byte rows; the last row has no padding.
        let y = [1, 2, 3, 4, 0, 0, 5, 6, 7, 8];
        let interleaved = [10, 20, 11, 21];
        let packed = [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21];
        let nv12 = super::Planes {
            y: &y,
            y_stride: 6,
            u: &interleaved,
            v: &interleaved[1..],
            uv_stride: 6,
            uv_step: 2,
        };
        assert!(nv12.hold(4, 2));
        assert_eq!(nv12.pack(4, 2), packed);
        let planar = super::Planes {
            u: &[10, 11],
            v: &[20, 21],
            uv_stride: 2,
            uv_step: 1,
            ..nv12
        };
        assert!(planar.hold(4, 2));
        assert_eq!(planar.pack(4, 2), packed);
        for short in [
            super::Planes { y: &y[..9], ..planar },
            super::Planes { v: &[20], ..planar },
            super::Planes { uv_stride: 1, ..planar },
            super::Planes { uv_step: 3, ..planar },
            super::Planes {
                y_stride: usize::MAX,
                ..planar
            },
        ] {
            assert!(!short.hold(4, 2));
        }
    }

    /// The far side restarts its broadcast (an outage) before its camera was
    /// ever on, and switches the camera on after: the picture still comes.
    /// The rung it also offers in a size no app sends is not the one shown.
    #[test]
    #[cfg(target_os = "macos")] // Elsewhere a host may have no encoder at all.
    fn a_watch_waiting_for_the_camera_survives_the_broadcasts_end() {
        use std::sync::atomic::{AtomicU64, Ordering};
        /// Pictures shown, and the longest side of any.
        // carried-state: scope=test, ends=this test sets them to 0 first
        static SHOWN: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
        unsafe extern "C" fn show(_: *const std::ffi::c_void, _: *const u8, len: usize, w: u32, h: u32, _: u64) {
            if len > 0 {
                SHOWN.0.fetch_add(1, Ordering::Relaxed);
                SHOWN.1.fetch_max(u64::from(w.max(h)), Ordering::Relaxed);
            }
        }
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        let within = |secs: u64, what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "not in {secs} s: {what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        SHOWN.0.store(0, Ordering::Relaxed);
        SHOWN.1.store(0, Ordering::Relaxed);
        let far = tone_publisher(440.0);
        let call = TestCall::open();
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let ticket = std::ffi::CString::new(far.ticket.clone()).unwrap();
        let addr = std::ffi::CString::new(far.addr.clone()).unwrap();
        let listen =
            super::media_live_subscribe_with_addrs(call.handle, ticket.as_c_str().into(), addr.as_c_str().into());
        assert_eq!(listen, 0);
        within(15, "the call plays", &|| {
            super::media_live_state(call.handle) == super::SUB_PLAYING
        });
        crate::video::media_video_set_render_cb(call.handle, std::ptr::null(), show);
        let watch = crate::video::media_video_start(call.handle, ticket.as_c_str().into());
        assert_eq!(watch.to_str(), "ok");
        // The watch has the audio-only catalog and waits for the camera.
        std::thread::sleep(std::time::Duration::from_millis(500));

        let old = far.broadcast.clone();
        super::tokio_executor(async move { old.close() });
        // Longer than the 3 s a broadcast's route may be gone before it reads
        // as closed; a shorter gap it bridges by itself.
        std::thread::sleep(std::time::Duration::from_secs(5));
        let node = far.node.clone();
        let again = super::tokio_executor(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match super::LiveLayout::default().publish::<super::LocalBroadcast>(&node, "tone") {
                    Ok(broadcast) => {
                        set_tone(&broadcast, 440.0);
                        break broadcast;
                    }
                    Err(error) => assert!(std::time::Instant::now() < deadline, "{error}"),
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert_eq!(SHOWN.0.load(Ordering::Relaxed), 0, "no camera yet");
        let camera = again.clone();
        super::tokio_executor(async move {
            let rung = |name: &str, width: u32, height: u32, bps: u64| {
                let mut rung = super::VideoRendition::new(name).with_size(super::Size { width, height });
                rung.config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(bps));
                rung
            };
            let ladder = vec![rung("low", 640, 360, 200_000), rung("huge", 2_560, 1_440, 2_000_000)];
            let size = super::Size {
                width: 2_560,
                height: 1_440,
            };
            let rate = moq_video::FrameRate::new(15, 1).unwrap();
            let source = super::VideoSource::test_pattern(size, rate).expect("a picture");
            camera
                .set_video(source, super::VideoEncoding::ladder(ladder))
                .expect("video");
        });
        within(20, "the picture shows", &|| SHOWN.0.load(Ordering::Relaxed) > 0);
        assert_eq!(SHOWN.1.load(Ordering::Relaxed), 640, "the rung that fits");

        crate::video::media_video_stop(call.handle);
        super::media_live_unsubscribe(call.handle);
        clear_playback_cb();
        drop(call);
        super::tokio_executor(async move {
            again.close();
            far.router.shutdown().await.ok();
            far.node.shutdown().await;
        });
    }

    /// A camera that is off is not watched, and is again once it is on. A
    /// player held for it opened a decoder here and an encoder there every
    /// 15 s of a voice call (`crate::video`).
    #[test]
    #[cfg(target_os = "macos")] // Elsewhere a host may have no encoder at all.
    fn a_camera_that_is_off_is_not_watched() {
        use std::sync::atomic::{AtomicU64, Ordering};
        // carried-state: scope=test, ends=this test sets it to 0 first
        static SHOWN: AtomicU64 = AtomicU64::new(0);
        unsafe extern "C" fn show(_: *const std::ffi::c_void, _: *const u8, len: usize, _: u32, _: u32, _: u64) {
            if len > 0 {
                SHOWN.fetch_add(1, Ordering::Relaxed);
            }
        }
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        let within = |secs: u64, what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "not in {secs} s: {what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        SHOWN.store(0, Ordering::Relaxed);
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        let (near, far) = (TestCall::open(), TestCall::open());
        assert_eq!(super::media_call_set_identity(far.handle, c"far".into()), 0);
        let near_ticket = near.publish(AudioCodec::Opus, 48_000, 1);
        let config = super::LiveConfig {
            audio: true,
            video: true,
            push_audio: true,
            file_audio: None,
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 1,
        };
        let far_ticket = super::start_live(&far.call, config).expect("publish");
        assert_eq!(super::media_live_set_video_enabled(far.handle, 0), 0);
        let _talker = Talker::start();
        for (call, ticket, other) in [(&far, &near_ticket, &near), (&near, &far_ticket, &far)] {
            let ticket = std::ffi::CString::new(ticket.clone()).unwrap();
            let addr = serde_json::to_string(&publisher_addr(other.handle)).unwrap();
            let addr = std::ffi::CString::new(addr).unwrap();
            let listen =
                super::media_live_subscribe_with_addrs(call.handle, ticket.as_c_str().into(), addr.as_c_str().into());
            assert_eq!(listen, 0);
        }
        within(15, "the call plays", &|| {
            super::media_live_state(near.handle) == super::SUB_PLAYING
        });
        crate::video::media_video_set_render_cb(near.handle, std::ptr::null(), show);
        let ticket = std::ffi::CString::new(far_ticket.clone()).unwrap();
        let watch = crate::video::media_video_start(near.handle, ticket.as_c_str().into());
        assert_eq!(watch.to_str(), "ok");
        let watched = || far.call.capture.watched();
        // The word may come after the watch began: then it lets go again.
        std::thread::sleep(std::time::Duration::from_secs(3));
        within(5, "nobody watches", &|| !watched());
        let quiet = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < quiet {
            assert!(!watched(), "watched again");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert_eq!(super::media_live_set_video_enabled(far.handle, 1), 0);
        let frame = vec![128u8; 360 * 640 * 4];
        let mut pts = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while SHOWN.load(Ordering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the camera is on, and nothing shows"
            );
            unsafe { super::media_video_push_frame(frame.as_ptr(), frame.len(), 360, 640, pts, 0) };
            pts += 33;
            std::thread::sleep(std::time::Duration::from_millis(33));
        }

        assert_eq!(super::media_live_set_video_enabled(far.handle, 0), 0);
        within(5, "nobody watches a camera that went off", &|| !watched());
        crate::video::media_video_stop(near.handle);
        clear_playback_cb();
    }

    /// Our video's encoders fail in the middle of a call: the camera track
    /// says `paused`, and the video comes back in the same tracks.
    #[test]
    #[cfg(target_os = "macos")] // Elsewhere a host may have no encoder at all.
    fn a_failed_video_is_set_again() {
        use iroh_live::media::SlotState;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        call.publish(AudioCodec::Opus, 48_000, 1);
        let broadcast = call.call.state().publication.as_ref().unwrap().broadcast().clone();
        call.call
            .capture
            .video_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let set = |rungs: Vec<super::VideoRendition>| {
            let encoding = super::VideoEncoding::ladder(rungs);
            let (broadcast, ladder, capture) = (broadcast.clone(), encoding.clone(), call.call.capture.clone());
            super::tokio_executor(async move { broadcast.set_video(super::shell_video_source(capture), ladder) })
                .expect("video");
            encoding
        };
        let within = |secs: u64, what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "not in {secs} s: {what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let state = || broadcast.status().borrow().video.clone();
        let rungs = || super::live_video_rungs_shaped(super::VideoCodec::H264, false);
        let encoding = set(rungs());
        crate::video_rate::start(call.handle, encoding, false);
        within(10, "the video runs", &|| state() == SlotState::Running);
        assert_eq!(call.call.camera_state(), crate::camera::Camera::On);

        let mut broken = rungs();
        for rung in &mut broken {
            rung.config.backend = moq_video::encode::Backend::Named("none-such".into());
        }
        set(broken);
        within(10, "the camera reads paused", &|| {
            call.call.camera_state() == crate::camera::Camera::Paused
        });
        assert!(matches!(state(), SlotState::Failed(_)), "{:?}", state());
        within(15, "the video runs again", &|| state() == SlotState::Running);
        within(5, "the camera reads on", &|| {
            call.call.camera_state() == crate::camera::Camera::On
        });
        super::media_live_stop(call.handle);
    }

    /// A tone pusher for the e2e tests: `bursts` 80 ms frames of 24 kHz mono at RMS ~0.177, a little
    /// faster than real time, starting once `start` returns.
    fn push_tone(bursts: u32, start: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            start();
            for burst in 0..bursts {
                let frame: Vec<f32> = (0..1920)
                    .map(|n| {
                        let t = (burst as usize * 1920 + n) as f32 / 24_000.0;
                        (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.25
                    })
                    .collect();
                unsafe { super::media_audio_push_frames(frame.as_ptr(), 1920, 1) };
                std::thread::sleep(std::time::Duration::from_millis(70));
            }
        })
    }

    /// A LiquidCodec stand-in that encodes nothing and decodes a constant: enough to be offered.
    fn register_stand_in_liquid() {
        stand_in_liquid(true);
    }

    /// The stand-in; with `decodes` false its decoder opens and then fails every packet, as Core ML
    /// models that load and cannot predict do.
    /// A stand-in LiquidCodec whose encoder fails every frame (a pack whose
    /// model does not match), its decoder fine.
    fn stand_in_liquid_that_cannot_encode() {
        use std::ffi::c_void;
        unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
            Box::into_raw(Box::new(0f32)) as *const c_void
        }
        unsafe extern "C" fn free(h: *const c_void) {
            drop(unsafe { Box::from_raw(h as *mut f32) });
        }
        unsafe extern "C" fn no_encode(_: *const c_void, _: *const f32, _: usize, _: *mut u8, _: usize) -> i32 {
            -1
        }
        unsafe extern "C" fn decode(_: *const c_void, _: *const u8, _: usize, out: *mut f32, cap: usize) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.1);
            1920
        }
        unsafe extern "C" fn recover(
            _: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            out: *mut f32,
            cap: usize,
        ) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.1);
            1920
        }
        crate::liquid::media_liquid_register(std::ptr::null(), new, no_encode, free, new, decode, recover, free, 400);
    }

    fn stand_in_liquid(decodes: bool) {
        use std::ffi::c_void;
        unsafe extern "C" fn new(_: *const c_void) -> *const c_void {
            Box::into_raw(Box::new(0f32)) as *const c_void
        }
        unsafe extern "C" fn free(h: *const c_void) {
            drop(unsafe { Box::from_raw(h as *mut f32) });
        }
        unsafe extern "C" fn encode(_: *const c_void, _: *const f32, _: usize, out: *mut u8, _: usize) -> i32 {
            unsafe { *out = 1 };
            1
        }
        unsafe extern "C" fn decode(_: *const c_void, _: *const u8, _: usize, out: *mut f32, cap: usize) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.1);
            1920
        }
        unsafe extern "C" fn recover(
            _: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            out: *mut f32,
            cap: usize,
        ) -> i32 {
            let out = unsafe { std::slice::from_raw_parts_mut(out, cap) };
            out[..1920].fill(0.1);
            1920
        }
        unsafe extern "C" fn no_decode(_: *const c_void, _: *const u8, _: usize, _: *mut f32, _: usize) -> i32 {
            -1
        }
        unsafe extern "C" fn no_recover(
            _: *const c_void,
            _: *const u8,
            _: usize,
            _: u32,
            _: *mut f32,
            _: usize,
        ) -> i32 {
            -1
        }
        if decodes {
            crate::liquid::media_liquid_register(std::ptr::null(), new, encode, free, new, decode, recover, free, 400);
        } else {
            crate::liquid::media_liquid_register(
                std::ptr::null(),
                new,
                encode,
                free,
                new,
                no_decode,
                no_recover,
                free,
                400,
            );
        }
    }

    /// A registered LiquidCodec whose decoder fails was chosen again by every retry, so the call
    /// stayed silent until hang-up (pre-launch review, 2026-12-10). After `LIQUID_GIVE_UP` faults the
    /// leg must play the publisher's Opus rendition, even when the invite names LiquidCodec.
    #[test]
    fn a_leg_whose_liquid_cannot_decode_falls_back_to_opus() {
        let faults = liquid_falls_back_to_opus(|| stand_in_liquid(false), 7);
        assert_eq!(
            faults,
            super::LIQUID_GIVE_UP,
            "LiquidCodec is tried a few times, then no more"
        );
    }

    /// A talker whose LiquidCodec encoder fails every frame (a pack whose model does not match
    /// now throws instead of trapping) is heard in Opus: the review of 2026-12-11 asked whether
    /// the listener would wait on a Liquid track that never delivers.
    #[test]
    fn a_talker_whose_liquid_cannot_encode_is_heard_in_opus() {
        liquid_falls_back_to_opus(stand_in_liquid_that_cannot_encode, 20);
    }

    /// Publishes with `stand_in` registered and LiquidCodec preferred, and listens until audio
    /// plays (at most `within_secs`): the leg must give up on LiquidCodec and play Opus.
    fn liquid_falls_back_to_opus(stand_in: fn(), within_secs: u64) -> u32 {
        use std::sync::atomic::Ordering;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        stand_in();
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"liquid".into());

        let ticket_text = call.publish(AudioCodec::Liquid, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);

        let decoded = || super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let start = decoded();
        let pusher = push_tone(110, || {});
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let waited = std::time::Instant::now();
                while decoded() < start + 5 && waited.elapsed() < std::time::Duration::from_secs(within_secs) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                stop.store(true, Ordering::Relaxed);
            })
        };
        let (attempts, faults) = super::tokio_executor({
            let stop = stop.clone();
            let listener = listener.clone();
            let leg_call = call.call.clone();
            async move {
                let (mut samples, mut timing, mut decoded_total, mut channels) = (Vec::new(), String::new(), 0, 0u32);
                let mut leg = super::LegRetry::default();
                let mut attempt = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    attempt += 1;
                    let ended = super::subscribe_decode_once(
                        &leg_call,
                        listener.clone(),
                        ticket.clone(),
                        Some(addr.clone()),
                        &stop,
                        Some(&mut samples),
                        Some(&mut timing),
                        &mut decoded_total,
                        std::time::Instant::now(),
                        attempt,
                        &mut channels,
                        &mut leg,
                    )
                    .await;
                    if ended.is_ok() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                (attempt, leg.liquid_faults)
            }
        });
        let codec = call.call.incoming_codec.lock().unwrap().clone();
        let played = decoded() - start;
        pusher.join().unwrap();
        watchdog.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        moq_audio::external::register_liquid(None);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        eprintln!("DIAG attempts={attempts} liquid_faults={faults} played={played} codec={codec:?}");
        assert_eq!(codec.as_deref(), Some("opus"), "the leg plays the Opus rendition");
        assert!(played >= 5, "audio plays after the fallback, got {played} frames");
        faults
    }

    /// A LiquidCodec fault is forgotten only once the codec has decoded for `LIQUID_PROVEN` since:
    /// a decoder that fails every few seconds still adds up, and a leg that gave up stays off it.
    #[test]
    fn liquid_faults_add_up_until_the_codec_proves_itself() {
        let mut leg = super::LegRetry::default();
        let start = std::time::Instant::now();
        let nearly = super::LIQUID_PROVEN - std::time::Duration::from_millis(1);
        leg.liquid_failed(&"test");
        leg.liquid_decoded(start);
        leg.liquid_decoded(start + nearly);
        assert_eq!(leg.liquid_faults, 1, "not proven yet");
        leg.liquid_failed(&"test");
        leg.liquid_decoded(start + super::LIQUID_PROVEN);
        assert_eq!(leg.liquid_faults, 2, "a fault starts the proof again");
        leg.liquid_decoded(start + super::LIQUID_PROVEN * 2);
        assert_eq!(leg.liquid_faults, 0, "proven: earlier faults are forgotten");

        for _ in 0..super::LIQUID_GIVE_UP {
            leg.liquid_failed(&"test");
        }
        assert!(leg.liquid_gave_up());
        leg.liquid_decoded(start + super::LIQUID_PROVEN * 4);
        leg.liquid_decoded(start + super::LIQUID_PROVEN * 6);
        assert!(leg.liquid_gave_up(), "a leg that gave up stays off LiquidCodec");
        let rendition = |name: &str, codec: &str| crate::audio_rendition::Rendition {
            name: name.into(),
            codec: codec.into(),
            bitrate: None,
            model: None,
        };
        assert!(!leg.can_decode(&rendition("0.liquid", "liquid")));
        assert!(leg.can_decode(&rendition("1.opus", "opus")));
    }

    /// The two-iPhone test of 2026-11-18 played LiquidCodec on a call whose publisher offered
    /// `[opus, liquid]`: the catalog map lists "liquid" first. With no preference the subscriber
    /// must play the publisher's first rendition.
    #[test]
    fn subscriber_plays_the_publishers_first_rendition_without_a_preference() {
        use std::sync::atomic::Ordering;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        register_stand_in_liquid();
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"".into());

        let ticket_text = call.publish(AudioCodec::Opus, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        let published: Vec<String> = call
            .call
            .state()
            .publication
            .as_ref()
            .unwrap()
            .broadcast()
            .status()
            .borrow()
            .renditions
            .keys()
            .cloned()
            .collect();
        assert_eq!(published, vec!["0.opus".to_string(), "1.liquid".to_string()]);

        let decoded_before = super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let decoding = move || {
            let waited = std::time::Instant::now();
            while super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed) == decoded_before
                && waited.elapsed() < std::time::Duration::from_secs(10)
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let pusher = push_tone(60, || {});
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watchdog = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                decoding();
                std::thread::sleep(std::time::Duration::from_secs(2));
                stop.store(true, Ordering::Relaxed);
            })
        };
        let (mut samples, mut timing, mut decoded_total, mut channels) = (Vec::new(), String::new(), 0, 0u32);
        let ended = super::tokio_executor(super::subscribe_decode_once(
            &call.call,
            listener.clone(),
            ticket,
            Some(addr),
            &stop,
            Some(&mut samples),
            Some(&mut timing),
            &mut decoded_total,
            std::time::Instant::now(),
            1,
            &mut channels,
            &mut super::LegRetry::default(),
        ));
        let codec = call.call.incoming_codec.lock().unwrap().clone();
        pusher.join().unwrap();
        watchdog.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        moq_audio::external::register_liquid(None);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        assert!(ended.expect("decode"));
        assert_eq!(codec.as_deref(), Some("opus"), "plays the publisher's first rendition");
        // Opus decodes in 20 ms frames (960 samples at 48 kHz); LiquidCodec in 80 ms ones.
        let sizes: std::collections::BTreeSet<String> = timing
            .lines()
            .skip(1)
            .filter_map(|l| l.split(',').nth(5))
            .map(str::to_string)
            .collect();
        eprintln!("DIAG decoded frame sizes: {sizes:?}");
        assert!(sizes.contains("960"), "20 ms Opus frames, got {sizes:?}");
    }

    /// The handoff bug of 2026-11-18: after the phone's path died, every retry reused the dead
    /// session and the call never came back. Closing the session from the publisher's side must end
    /// the attempt, and the retry must redial and play again.
    #[test]
    fn subscriber_recovers_after_its_session_is_closed() {
        use std::sync::atomic::Ordering;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"".into());
        let ticket_text = call.publish(AudioCodec::Opus, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        let listener_id = listener.endpoint.id();
        let publisher_node = call.call.state().publication.as_ref().unwrap().plane.node.clone();

        let decoded = || super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let start = decoded();
        let pusher = push_tone(130, move || {
            let waited = std::time::Instant::now();
            while decoded() == start && waited.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recovered_ms = std::sync::Arc::new(std::sync::Mutex::new(None::<u128>));
        let killer = {
            let stop = stop.clone();
            let recovered_ms = recovered_ms.clone();
            std::thread::spawn(move || {
                let waited = std::time::Instant::now();
                while decoded() < start + 25 && waited.elapsed() < std::time::Duration::from_secs(10) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                // Close the listener's session from the publisher's side, as a dead path would.
                let closed_at = super::tokio_executor(async move {
                    let sessions = {
                        use iroh::Watcher as _;
                        publisher_node.sessions().get()
                    };
                    for session in sessions.iter().filter(|s| s.peer() == listener_id) {
                        session.connection().close(0u32.into(), b"test: path died");
                    }
                    std::time::Instant::now()
                });
                std::thread::sleep(std::time::Duration::from_millis(300));
                let before = decoded();
                while decoded() < before + 5 && closed_at.elapsed() < std::time::Duration::from_secs(8) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if decoded() >= before + 5 {
                    *recovered_ms.lock().unwrap() = Some(closed_at.elapsed().as_millis());
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                stop.store(true, Ordering::Relaxed);
            })
        };
        let attempts = super::tokio_executor({
            let stop = stop.clone();
            let listener = listener.clone();
            let leg_call = call.call.clone();
            async move {
                let (mut samples, mut timing, mut decoded_total, mut channels) = (Vec::new(), String::new(), 0, 0u32);
                let mut attempt = 0u32;
                loop {
                    attempt += 1;
                    match super::subscribe_decode_once(
                        &leg_call,
                        listener.clone(),
                        ticket.clone(),
                        Some(addr.clone()),
                        &stop,
                        Some(&mut samples),
                        Some(&mut timing),
                        &mut decoded_total,
                        std::time::Instant::now(),
                        attempt,
                        &mut channels,
                        &mut super::LegRetry::default(),
                    )
                    .await
                    {
                        Ok(_) => break attempt,
                        Err(_) if attempt < 10 => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
                        Err(err) => panic!("no recovery after {attempt} attempts: {err:#}"),
                    }
                }
            }
        });
        pusher.join().unwrap();
        killer.join().unwrap();
        super::media_live_stop(call.handle);
        clear_playback_cb();
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        let recovered = *recovered_ms.lock().unwrap();
        eprintln!("DIAG attempts={attempts} recovered_after_ms={recovered:?}");
        assert!(attempts >= 2, "the close should end the first attempt");
        let recovered = recovered.expect("audio came back after the session closed");
        assert!(recovered < 6_000, "recovery took {recovered} ms");
    }

    /// A member whose phone died spends most of their leg dialing. Taking
    /// them out waited for the dial, and everyone who joined after them was
    /// silent for as long.
    #[test]
    fn taking_out_a_member_does_not_wait_for_their_dial() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        assert_eq!(super::media_call_set_room(call.handle, 1), 0);
        let ticket = call.publish(AudioCodec::Opus, 48_000, 1);
        // Someone else's ticket, at an address nothing answers (TEST-NET-1).
        let gone = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let mine: super::BroadcastTicket = ticket.parse().expect("ticket");
        let theirs = super::BroadcastTicket::at(gone, mine.path().clone()).to_string();
        let addr = iroh::EndpointAddr::new(gone).with_ip_addr("192.0.2.1:9".parse().unwrap());
        let theirs = std::ffi::CString::new(theirs).unwrap();
        let addr = std::ffi::CString::new(serde_json::to_string(&addr).unwrap()).unwrap();
        assert_eq!(
            super::media_live_add_member(call.handle, theirs.as_c_str().into(), addr.as_c_str().into()),
            0
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
        let asked = std::time::Instant::now();
        assert_eq!(
            super::media_live_remove_member(call.handle, theirs.as_c_str().into()),
            0
        );
        let took = asked.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
        assert_eq!(call.members(), 0);
        super::media_live_stop(call.handle);
    }

    /// A subscribe that is never answered (the broadcast is gone, or the session died unseen)
    /// must end the attempt at the setup window instead of waiting until hangup, and a second
    /// one in a row must redial (patchbay, 2026-12-03: a relayed call silent for 39 s).
    #[test]
    fn subscribe_to_a_missing_broadcast_ends_the_attempt() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        no_relay();
        let call = TestCall::open();
        let ticket_text = call.publish(AudioCodec::Opus, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let missing = super::BroadcastTicket::at(
            ticket.peer(),
            moq_net::Path::new(&format!("{}-gone", ticket.path())).expect("path"),
        );
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut leg = super::LegRetry::default();
        let mut ended = Vec::new();
        for attempt in 1..=2 {
            let started = std::time::Instant::now();
            let result = super::tokio_executor(super::subscribe_decode_once(
                &call.call,
                listener.clone(),
                missing.clone(),
                Some(addr.clone()),
                &stop,
                None,
                None,
                &mut 0,
                std::time::Instant::now(),
                attempt,
                &mut 0u32,
                &mut leg,
            ));
            let err = result.expect_err("an unanswered subscribe ends the attempt");
            assert!(
                matches!(
                    err.downcast_ref::<super::SubscribeEndError>(),
                    Some(super::SubscribeEndError::Transient)
                ),
                "{err:#}"
            );
            ended.push(started.elapsed());
        }
        super::media_live_stop(call.handle);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        for elapsed in &ended {
            assert!(
                *elapsed >= super::SETUP_WINDOW && *elapsed < super::SETUP_WINDOW + std::time::Duration::from_secs(3),
                "ended after {elapsed:?}"
            );
        }
        assert_eq!(leg.stalls_in_row, 2, "each counts as a stall");
    }

    /// Mixed shell output for the group test.
    static GROUP_MIX: std::sync::Mutex<Vec<f32>> = std::sync::Mutex::new(Vec::new());

    /// Power of `hz` in mono 48 kHz `samples` (Goertzel), normalized by length.
    fn tone_power(samples: &[f32], hz: f32) -> f32 {
        let coeff = 2.0 * (2.0 * std::f32::consts::PI * hz / 48_000.0).cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in samples {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2) / (samples.len() as f32).powi(2)
    }

    /// A remote member on its own endpoint, as a far phone would be, whose
    /// broadcast the test holds.
    struct Publisher<B> {
        endpoint: iroh::Endpoint,
        node: super::Node,
        router: iroh::protocol::Router,
        broadcast: B,
        ticket: String,
        addr: String,
    }

    /// One publishing a continuous tone.
    type TonePublisher = Publisher<super::LocalBroadcast>;

    fn tone_publisher(hz: f32) -> TonePublisher {
        let publisher: TonePublisher = publisher();
        let broadcast = publisher.broadcast.clone();
        super::tokio_executor(async move { set_tone(&broadcast, hz) });
        publisher
    }

    /// Inside the runtime: the source starts its task there.
    fn set_tone(broadcast: &super::LocalBroadcast, hz: f32) {
        let renditions = super::call_renditions(super::redundancy::AUTO, AudioCodec::Opus, 48_000, 1, false, true)
            .expect("renditions");
        broadcast
            .set_audio_renditions(
                super::AudioSource::tone(hz, moq_audio::Layout::from_channels(1).unwrap()).expect("tone"),
                super::audio_renditions_of(renditions),
            )
            .expect("audio");
    }

    fn publisher<B>() -> Publisher<B>
    where
        B: TryFrom<moq_net::broadcast::Producer, Error: std::error::Error + Send + Sync + 'static> + Send + 'static,
    {
        no_relay();
        super::tokio_executor(async move {
            let endpoint = super::bind_call_endpoint().await.expect("publisher endpoint");
            let layout = super::LiveLayout::default();
            let node = super::Node::new(endpoint.clone(), layout.config());
            let router = node.mount(iroh::protocol::Router::builder(endpoint.clone())).spawn();
            let broadcast: B = layout.publish(&node, "tone").expect("publish");
            let ticket = layout.ticket(node.id(), "tone").expect("ticket").to_string();
            // Loopback on the bound ports: a fresh test binary may lack local-network permission.
            let mut addr = endpoint.addr();
            for socket in endpoint.bound_sockets() {
                let ip: std::net::IpAddr = if socket.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                };
                addr.addrs
                    .insert(iroh::TransportAddr::Ip(std::net::SocketAddr::new(ip, socket.port())));
            }
            let addr = serde_json::to_string(&addr).expect("addr json");
            Publisher {
                endpoint,
                node,
                router,
                broadcast,
                ticket,
                addr,
            }
        })
    }

    /// A ringing callee dials the caller's media endpoint without subscribing
    /// (`media_live_preconnect`), so the call's connection has had the ring to
    /// find a direct path by Accept. The call holds that session until it
    /// closes; nothing is subscribed meanwhile.
    #[test]
    fn preconnect_dials_the_caller_and_holds_the_session_until_close() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let caller = tone_publisher(440.0);
        let call = TestCall::open();
        assert_eq!(
            super::media_live_preconnect(call.handle, c"not a ticket".into(), c"".into()),
            1
        );
        let ticket = std::ffi::CString::new(caller.ticket.clone()).expect("ticket");
        let addr = std::ffi::CString::new(caller.addr.clone()).expect("addr");
        assert_eq!(
            super::media_live_preconnect(call.handle, ticket.as_c_str().into(), addr.as_c_str().into()),
            0
        );
        let mut sessions = caller.node.sessions();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let session = loop {
            use iroh::Watcher;
            let accepted = sessions
                .get()
                .into_iter()
                .find(|session| session.direction() == iroh_live::node::Direction::Accepted);
            if accepted.is_some() || std::time::Instant::now() >= deadline {
                break accepted;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        .expect("the callee's warm-up dial reached the caller");
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(
            session.connection().close_reason().is_none(),
            "the call holds the warm-up's session"
        );
        assert_eq!(call.members(), 0, "a warm-up subscribes to nothing");
        assert_eq!(super::media_live_state(call.handle), super::SUB_IDLE);
        drop(call);
        let closed = super::tokio_executor(async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), session.closed()).await
        });
        assert!(closed.is_ok(), "closing the call releases the warm-up's session");
        super::tokio_executor(async move {
            caller.router.shutdown().await.ok();
            caller.node.shutdown().await;
        });
    }

    /// The session `publisher` accepted from the plane, once the plane's dial reaches it.
    fn accepted_session(publisher: &TonePublisher) -> iroh_live::Session {
        use iroh::Watcher;
        let mut sessions = publisher.node.sessions();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let accepted = sessions
                .get()
                .into_iter()
                .find(|session| session.direction() == iroh_live::node::Direction::Accepted);
            if let Some(session) = accepted {
                return session;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the plane's dial reached the publisher"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Whether `session` closes within `secs` seconds.
    fn closes_within(session: &iroh_live::Session, secs: u64) -> bool {
        let session = session.clone();
        super::tokio_executor(async move {
            tokio::time::timeout(std::time::Duration::from_secs(secs), session.closed())
                .await
                .is_ok()
        })
    }

    /// A call's end closes the media session to each peer it used once no
    /// open call uses that peer, even while another call keeps the plane up
    /// (a room open all day): the next call with the peer dials a new one
    /// instead of inheriting it. A peer another open call uses (a held call,
    /// a warm-up) keeps its session.
    #[test]
    fn a_call_end_closes_the_peer_session_no_open_call_uses() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let caller = tone_publisher(440.0);
        let ticket = std::ffi::CString::new(caller.ticket.clone()).expect("ticket");
        let addr = std::ffi::CString::new(caller.addr.clone()).expect("addr");
        // Holds the plane for the whole test, as a room would.
        let room = TestCall::open();
        let _room_ticket = room.publish(AudioCodec::Opus, 48_000, 1);
        let ended = TestCall::open();
        assert_eq!(
            super::media_live_preconnect(ended.handle, ticket.as_c_str().into(), addr.as_c_str().into()),
            0
        );
        let session = accepted_session(&caller);
        drop(ended);
        assert!(super::plane_live(), "the room keeps the plane up");
        assert!(
            closes_within(&session, 10),
            "no open call uses the peer: its session closes"
        );

        let held = TestCall::open();
        let current = TestCall::open();
        for call in [&held, &current] {
            assert_eq!(
                super::media_live_preconnect(call.handle, ticket.as_c_str().into(), addr.as_c_str().into()),
                0
            );
        }
        // Both warm-ups ride one new session.
        let session = loop {
            let session = accepted_session(&caller);
            if session.connection().close_reason().is_none() {
                break session;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        std::thread::sleep(std::time::Duration::from_millis(500));
        drop(current);
        assert!(!closes_within(&session, 2), "the held call still uses the peer");
        drop(held);
        assert!(closes_within(&session, 10), "the last call with the peer ended");
        drop(room);
        super::tokio_executor(async move {
            caller.router.shutdown().await.ok();
            caller.node.shutdown().await;
        });
    }

    /// G0: three remote members in one call. Every member is heard in the one mixed
    /// stream the shell gets, and a member removed mid-call leaves the mix while the
    /// others keep playing.
    #[test]
    fn group_call_mixes_every_member_and_drops_a_removed_one() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn collect(
            _: *const std::ffi::c_void,
            pcm: *const u8,
            len: usize,
            rate: u32,
            channels: u32,
            _: u64,
        ) {
            assert_eq!((rate, channels), (48_000, 1), "one mono 48 kHz stream");
            let bytes = unsafe { std::slice::from_raw_parts(pcm, len) };
            GROUP_MIX
                .lock()
                .unwrap()
                .extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        }
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), collect), 0);
        super::media_live_set_audio_preference(call.handle, c"".into());
        GROUP_MIX.lock().unwrap().clear();

        let tones = [440.0f32, 660.0, 990.0];
        let members: Vec<TonePublisher> = tones.iter().map(|&hz| tone_publisher(hz)).collect();
        for member in &members {
            let ticket = std::ffi::CString::new(member.ticket.clone()).unwrap();
            let addr = std::ffi::CString::new(member.addr.clone()).unwrap();
            assert_eq!(
                super::media_live_add_member(call.handle, ticket.as_c_str().into(), addr.as_c_str().into()),
                0
            );
        }
        // Adding a member twice is refused.
        let again = std::ffi::CString::new(members[0].ticket.clone()).unwrap();
        assert_eq!(
            super::media_live_add_member(call.handle, again.as_c_str().into(), c"".into()),
            2
        );
        assert_eq!(call.members(), 3);

        // Wait for every member's tone, then judge a fresh 1.5 s window.
        let heard = |window: &[f32], hz: f32| tone_power(window, hz) > 1e-4;
        let waited = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let mix = GROUP_MIX.lock().unwrap();
            let tail = &mix[mix.len().saturating_sub(24_000)..];
            if tail.len() == 24_000 && tones.iter().all(|&hz| heard(tail, hz)) {
                break;
            }
            assert!(
                waited.elapsed() < std::time::Duration::from_secs(15),
                "not every member was heard"
            );
        }
        GROUP_MIX.lock().unwrap().clear();
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        let all = GROUP_MIX.lock().unwrap().clone();
        let powers: Vec<f32> = tones.iter().map(|&hz| tone_power(&all, hz)).collect();
        eprintln!("DIAG all members: samples={} powers={powers:?}", all.len());
        assert!(all.len() >= 48_000, "the mix kept flowing: {} samples", all.len());
        assert!(
            tones.iter().all(|&hz| heard(&all, hz)),
            "every member in the mix: {powers:?}"
        );
        // Every member reports a level, named by its ticket as the roster carries it.
        let levels: serde_json::Value =
            serde_json::from_str(super::media_live_member_levels(call.handle).to_str()).expect("levels json");
        for member in &members {
            let level = levels[member.ticket.as_str()].as_f64().unwrap_or(0.0);
            assert!(level > 0.02, "a speaking member's level: {levels}");
        }

        // Every member is listed for marks (crate::ink) from the moment its leg opens.
        let marks = || -> serde_json::Value {
            serde_json::from_str(crate::ink::media_ink_peers(call.handle, 0).to_str()).expect("marks json")
        };
        let peer_of = |ticket: &str| {
            ticket
                .parse::<super::BroadcastTicket>()
                .expect("ticket")
                .peer()
                .to_string()
        };
        for member in &members {
            assert!(
                marks()["peers"].get(peer_of(&member.ticket)).is_some(),
                "listed: {}",
                marks()
            );
        }

        // The 660 Hz member leaves, named by its ticket as the room roster carries it.
        let leaving = members[1].ticket.clone();
        let leaving = std::ffi::CString::new(leaving).unwrap();
        assert_eq!(
            super::media_live_remove_member(call.handle, leaving.as_c_str().into()),
            0
        );
        assert_eq!(call.members(), 2);
        // No longer listed for marks: it stayed until the call closed.
        let listed = marks();
        assert!(listed["peers"].get(peer_of(&members[1].ticket)).is_none(), "{listed}");
        assert_eq!(
            listed["peers"].as_object().map(serde_json::Map::len),
            Some(2),
            "{listed}"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        GROUP_MIX.lock().unwrap().clear();
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        let rest = GROUP_MIX.lock().unwrap().clone();
        let powers: Vec<f32> = tones.iter().map(|&hz| tone_power(&rest, hz)).collect();
        eprintln!("DIAG after one left: samples={} powers={powers:?}", rest.len());
        assert!(
            heard(&rest, 440.0) && heard(&rest, 990.0),
            "the others keep playing: {powers:?}"
        );
        assert!(!heard(&rest, 660.0), "the removed member left the mix: {powers:?}");

        super::media_live_unsubscribe(call.handle);
        assert_eq!(call.members(), 0);
        assert!(
            super::MIXER.lock().unwrap().is_none(),
            "the mixer stops with the last leg"
        );
        clear_playback_cb();
        for member in members {
            super::tokio_executor(async move {
                let _ = member.router.shutdown().await;
                member.node.shutdown().await;
                member.endpoint.close().await;
            });
        }
    }

    /// A silent talker sends nothing (Opus voice DTX declares the pause). The listener must
    /// hold its one attempt through a silence longer than any stall window, and play what
    /// follows, instead of tearing the leg down and resubscribing.
    #[test]
    fn a_declared_silence_is_not_a_stall() {
        silence_holds_the_attempt(AudioCodec::Opus);
    }

    /// G3: a LiquidCodec talker withholds silence too (after its hangover), and the
    /// listener holds through it.
    #[test]
    fn a_liquid_silence_sends_nothing_and_holds() {
        silence_holds_the_attempt(AudioCodec::Liquid);
    }

    fn silence_holds_the_attempt(codec: AudioCodec) {
        use std::sync::atomic::Ordering;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        unsafe extern "C" fn discard(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), discard), 0);
        super::media_live_set_audio_preference(call.handle, c"".into());
        if codec == AudioCodec::Liquid {
            register_stand_in_liquid();
        }
        let ticket_text = call.publish(codec, 24_000, 1);
        let ticket: super::BroadcastTicket = ticket_text.parse().expect("ticket");
        let addr = publisher_addr(call.handle);
        let listener = remote_listener(&call);

        let decoded = || super::AUDIO_FRAMES_DECODED.load(Ordering::Relaxed);
        let start = decoded();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let after_silence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Decoded-frame counts 1 s into the silence (past any hangover) and at its end.
        let mid_silence = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Tone, then 6 s of digital silence pushed in real time, then tone again.
        let pusher = {
            let stop = stop.clone();
            let after_silence = after_silence.clone();
            let mid_silence = mid_silence.clone();
            std::thread::spawn(move || {
                let waited = std::time::Instant::now();
                while decoded() == start && waited.elapsed() < std::time::Duration::from_secs(10) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                let clock = std::time::Instant::now();
                let mut n = 0usize;
                let total = 24_000 * 9;
                while n < total {
                    let t = n as f32 / 24_000.0;
                    let amplitude = if (1.5..7.5).contains(&t) { 0.0 } else { 0.25 };
                    if (2.5..2.52).contains(&t) {
                        mid_silence.store(decoded(), Ordering::Relaxed);
                    }
                    if (7.5..7.52).contains(&t) {
                        after_silence.store(decoded(), Ordering::Relaxed);
                    }
                    let frame: Vec<f32> = (0..480)
                        .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (n + i) as f32 / 24_000.0).sin() * amplitude)
                        .collect();
                    unsafe { super::media_audio_push_frames(frame.as_ptr(), 480, 1) };
                    n += 480;
                    let due = clock + std::time::Duration::from_micros(n as u64 * 1_000_000 / 24_000);
                    if let Some(wait) = due.checked_duration_since(std::time::Instant::now()) {
                        std::thread::sleep(wait);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                stop.store(true, Ordering::Relaxed);
            })
        };
        let (mut samples, mut timing, mut decoded_total, mut channels, mut stalls) =
            (Vec::new(), String::new(), 0, 0u32, super::LegRetry::default());
        let ended = super::tokio_executor(super::subscribe_decode_once(
            &call.call,
            listener.clone(),
            ticket,
            Some(addr),
            &stop,
            Some(&mut samples),
            Some(&mut timing),
            &mut decoded_total,
            std::time::Instant::now(),
            1,
            &mut channels,
            &mut stalls,
        ));
        pusher.join().unwrap();
        let resumed = decoded() - after_silence.load(Ordering::Relaxed);
        let during = after_silence.load(Ordering::Relaxed) - mid_silence.load(Ordering::Relaxed);
        super::media_live_stop(call.handle);
        clear_playback_cb();
        if codec == AudioCodec::Liquid {
            moq_audio::external::register_liquid(None);
        }
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
        eprintln!("DIAG {codec:?} ended={ended:?} stalls={} during_silence={during} resumed_frames={resumed} decoded_total={decoded_total}", stalls.stalls_in_row);
        assert!(during <= 2, "nothing is sent through the silence: {during} frames");
        assert!(matches!(ended, Ok(true)), "one attempt, ended by stop: {ended:?}");
        assert_eq!(stalls.stalls_in_row, 0, "the silence was not a stall");
        assert!(resumed > 5, "audio after the silence played: {resumed} frames");
    }

    fn start_group_collect() {
        unsafe extern "C" fn collect(
            _: *const std::ffi::c_void,
            pcm: *const u8,
            len: usize,
            _rate: u32,
            _channels: u32,
            _: u64,
        ) {
            let bytes = unsafe { std::slice::from_raw_parts(pcm, len) };
            GROUP_MIX
                .lock()
                .unwrap()
                .extend(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        }
        assert_eq!(super::media_audio_set_playback_cb(std::ptr::null(), collect), 0);
        GROUP_MIX.lock().unwrap().clear();
    }

    fn add(call: &TestCall, member: &TonePublisher) -> u8 {
        let ticket = std::ffi::CString::new(member.ticket.clone()).unwrap();
        let addr = std::ffi::CString::new(member.addr.clone()).unwrap();
        super::media_live_add_member(call.handle, ticket.as_c_str().into(), addr.as_c_str().into())
    }

    /// The 1:1 entry: `call` listens to `member` alone.
    fn subscribe(call: &TestCall, member: &TonePublisher) -> u8 {
        let ticket = std::ffi::CString::new(member.ticket.clone()).unwrap();
        let addr = std::ffi::CString::new(member.addr.clone()).unwrap();
        super::media_live_subscribe_with_addrs(call.handle, ticket.as_c_str().into(), addr.as_c_str().into())
    }

    fn remove(call: &TestCall, member: &TonePublisher) -> u8 {
        let ticket = std::ffi::CString::new(member.ticket.clone()).unwrap();
        super::media_live_remove_member(call.handle, ticket.as_c_str().into())
    }

    /// Wait until every tone in `hz` is in the last 0.5 s of the mix (and none of `absent`).
    fn wait_for_mix(hz: &[f32], absent: &[f32], within: std::time::Duration) -> bool {
        let waited = std::time::Instant::now();
        while waited.elapsed() < within {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mix = GROUP_MIX.lock().unwrap();
            if mix.len() < 24_000 {
                continue;
            }
            let tail = &mix[mix.len() - 24_000..];
            if hz.iter().all(|&f| tone_power(tail, f) > 1e-4) && absent.iter().all(|&f| tone_power(tail, f) < 1e-5) {
                return true;
            }
        }
        false
    }

    fn shutdown_publishers(members: Vec<TonePublisher>) {
        for member in members {
            super::tokio_executor(async move {
                let _ = member.router.shutdown().await;
                member.node.shutdown().await;
                member.endpoint.close().await;
            });
        }
    }

    /// Corner cases on the media side of a group call: churn, a dead member, the
    /// cap, and the mix handing over between one member and several.
    #[test]
    fn group_media_corner_cases() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        start_group_collect();
        let tones = [440.0f32, 660.0, 990.0];
        let mut members: Vec<TonePublisher> = tones.iter().map(|&hz| tone_publisher(hz)).collect();
        for member in &members {
            assert_eq!(add(&call, member), 0);
        }
        assert!(
            wait_for_mix(&tones, &[], std::time::Duration::from_secs(15)),
            "all three heard"
        );

        // 1. Churn: drop and re-add one member five times.
        for round in 0..5 {
            assert_eq!(remove(&call, &members[1]), 0, "remove round {round}");
            assert_eq!(remove(&call, &members[1]), 1, "a second remove finds nobody");
            assert!(
                wait_for_mix(&[440.0, 990.0], &[660.0], std::time::Duration::from_secs(5)),
                "gone, round {round}"
            );
            assert_eq!(add(&call, &members[1]), 0, "re-add round {round}");
        }
        assert!(
            wait_for_mix(&tones, &[], std::time::Duration::from_secs(15)),
            "all three after churn"
        );
        assert_eq!(call.members(), 3);

        // 2. A member whose publisher dies: the others keep playing; removing it works.
        let dead = members.remove(2);
        shutdown_publishers(vec![dead]);
        assert!(
            wait_for_mix(&[440.0, 660.0], &[990.0], std::time::Duration::from_secs(10)),
            "the others play on"
        );
        assert_eq!(call.members(), 3, "its leg still retries until removed");

        // 3. Hand-over: down to one member (straight through), then two again (mixed).
        assert_eq!(remove(&call, &members[1]), 0);
        assert!(
            wait_for_mix(&[440.0], &[660.0], std::time::Duration::from_secs(5)),
            "one member, passed through"
        );
        assert_eq!(add(&call, &members[1]), 0);
        assert!(
            wait_for_mix(&[440.0, 660.0], &[], std::time::Duration::from_secs(10)),
            "two again, mixed"
        );

        // 4. The cap: 11 remote members at most (12 people with this one).
        // Two live members and the dead leg are 3; 8 more make 11.
        let fillers: Vec<TonePublisher> = (0..8).map(|i| tone_publisher(1_200.0 + 100.0 * i as f32)).collect();
        for filler in &fillers {
            assert_eq!(add(&call, filler), 0);
        }
        assert_eq!(call.members(), super::MAX_REMOTE_MEMBERS);
        let extra = tone_publisher(3_000.0);
        assert_eq!(add(&call, &extra), 3, "the 12th remote member is refused");

        super::media_live_unsubscribe(call.handle);
        assert_eq!(call.members(), 0);
        clear_playback_cb();
        shutdown_publishers(members);
        shutdown_publishers(fillers);
        shutdown_publishers(vec![extra]);
    }

    /// A full call: all 11 remote members come through the one mix.
    #[test]
    fn eleven_members_are_all_heard() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let call = TestCall::open();
        start_group_collect();
        // Spread so no tone sits on another's harmonic.
        let tones: Vec<f32> = (0..11).map(|i| 410.0 + 137.0 * i as f32).collect();
        let members: Vec<TonePublisher> = tones.iter().map(|&hz| tone_publisher(hz)).collect();
        for member in &members {
            assert_eq!(add(&call, member), 0);
        }
        let heard = wait_for_mix(&tones, &[], std::time::Duration::from_secs(25));
        let mix = GROUP_MIX.lock().unwrap().clone();
        let tail = &mix[mix.len().saturating_sub(24_000)..];
        let powers: Vec<String> = tones
            .iter()
            .map(|&hz| format!("{hz}:{:.1e}", tone_power(tail, hz)))
            .collect();
        let peak = tail.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        eprintln!("DIAG eleven: peak={peak:.2} {powers:?}");
        assert!(heard, "every member in the mix: {powers:?}");
        assert!(peak <= 0.901, "the limiter holds the mix under its ceiling: {peak}");
        super::media_live_unsubscribe(call.handle);
        clear_playback_cb();
        shutdown_publishers(members);
    }

    /// The mix since `GROUP_MIX` was last cleared carries none of `hz`
    /// (nothing at all reaching the shell counts as silent).
    fn mix_lacks(hz: f32) -> bool {
        let mix = GROUP_MIX.lock().unwrap();
        mix.is_empty() || tone_power(&mix, hz) < 1e-5
    }

    /// Multi-call: two calls on the shared plane, each publishing with a leg.
    /// Closing one leaves the other's publication and leg running and heard.
    #[test]
    fn stopping_one_call_leaves_the_other() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        start_group_collect();
        let members = vec![tone_publisher(440.0), tone_publisher(660.0)];
        let (a, b) = (TestCall::open(), TestCall::open());
        a.publish(AudioCodec::Opus, 48_000, 1);
        let ticket_b: super::BroadcastTicket = b.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        assert_eq!(subscribe(&a, &members[0]), 0);
        assert_eq!(subscribe(&b, &members[1]), 0);
        assert!(
            wait_for_mix(&[440.0, 660.0], &[], std::time::Duration::from_secs(15)),
            "both calls heard"
        );
        assert_eq!((a.members(), b.members()), (1, 1));

        let closed = a.handle;
        drop(a);
        assert!(super::lookup(closed).is_none(), "the closed handle is gone");
        assert!(
            wait_for_mix(&[660.0], &[440.0], std::time::Duration::from_secs(5)),
            "the other call plays on, alone"
        );
        assert_eq!(b.members(), 1, "its leg runs");
        assert_eq!(super::media_live_state(b.handle), super::SUB_PLAYING);
        assert!(b.call.state().publication.is_some(), "its publication stands");
        assert!(super::plane_live(), "the plane stays while a call uses it");
        // Still readable by its members.
        let listener = remote_listener(&b);
        let addr = publisher_addr(b.handle);
        let subscription = subscribe_within(&listener, &addr, &ticket_b, 15)
            .expect("a member still reaches the call")
            .expect("subscribe");
        drop(subscription);
        drop(b);
        assert!(!super::plane_live(), "the plane goes with the last call");
        clear_playback_cb();
        shutdown_publishers(members);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
    }

    /// Hold: an unfocused call keeps its publication and its legs, is silent
    /// in the mix, gets no capture (and its silence is no underrun), and
    /// refocusing brings it back.
    #[test]
    fn an_unfocused_call_keeps_its_legs() {
        use std::sync::atomic::Ordering;
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        start_group_collect();
        let member = tone_publisher(440.0);
        let call = TestCall::open();
        let ticket: super::BroadcastTicket = call.publish(AudioCodec::Opus, 48_000, 1).parse().expect("ticket");
        assert_eq!(subscribe(&call, &member), 0);
        assert!(
            wait_for_mix(&[440.0], &[], std::time::Duration::from_secs(15)),
            "heard while focused"
        );

        assert_eq!(super::media_call_set_focus(call.handle, 0), 0);
        std::thread::sleep(std::time::Duration::from_millis(300));
        GROUP_MIX.lock().unwrap().clear();
        let underruns = call.call.capture.underruns.load(Ordering::Relaxed);
        // Longer than the 4 s stall window: the leg must not read hold as a stall.
        for _ in 0..25 {
            let frame = vec![0.05f32; 960];
            unsafe { super::media_audio_push_frames(frame.as_ptr(), 960, 1) };
            assert!(
                call.call.capture.audio_queue().lock().unwrap().is_empty(),
                "capture reaches only focused calls"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(mix_lacks(440.0), "a held call is silent in the mix");
        assert_eq!(
            call.call.capture.underruns.load(Ordering::Relaxed),
            underruns,
            "the silence a held call sends is not an underrun"
        );
        assert_eq!(call.members(), 1, "the leg stays");
        assert_eq!(
            super::media_live_state(call.handle),
            super::SUB_PLAYING,
            "and keeps playing"
        );
        assert!(call.call.state().publication.is_some(), "the publication stays");
        let listener = remote_listener(&call);
        let addr = publisher_addr(call.handle);
        let subscription = subscribe_within(&listener, &addr, &ticket, 15)
            .expect("a member reaches the held call")
            .expect("subscribe");
        drop(subscription);

        assert_eq!(super::media_call_set_focus(call.handle, 1), 0);
        GROUP_MIX.lock().unwrap().clear();
        assert!(
            wait_for_mix(&[440.0], &[], std::time::Duration::from_secs(5)),
            "refocused, it is heard again"
        );
        let frame = vec![0.05f32; 4_800];
        unsafe { super::media_audio_push_frames(frame.as_ptr(), 4_800, 1) };
        assert!(
            !call.call.capture.audio_queue().lock().unwrap().is_empty(),
            "capture reaches it again"
        );
        drop(call);
        clear_playback_cb();
        shutdown_publishers(vec![member]);
        super::tokio_executor(async move {
            listener.node.shutdown().await;
            listener.endpoint.close().await;
        });
    }

    /// An error can quote the remote; a NUL in it is dropped, not a panic.
    #[test]
    fn the_last_error_survives_a_nul() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let handle = super::media_call_open(c"nul-error".into());
        let call = super::lookup(handle).expect("the call");
        call.set_error(Some("subscribe failed: unknown track \"au\0dio\"".into()));
        assert_eq!(
            super::media_live_last_error(handle).to_str(),
            "subscribe failed: unknown track \"audio\""
        );
        drop(call);
        super::media_call_close(handle);
    }

    /// A handle that names no call (never opened, closed, 0) is a harmless
    /// error on every per-call entry: no panic, no effect.
    #[test]
    fn a_stale_handle_is_a_harmless_error() {
        let _guard = crate::util::MEDIA_TEST_GUARD
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        unsafe extern "C" fn ignore(_: *const std::ffi::c_void, _: *const u8, _: usize, _: u32, _: u32, _: u64) {}
        let closed = super::media_call_open(c"stale".into());
        assert_ne!(closed, 0, "0 is never a call");
        super::media_call_close(closed);
        super::media_call_close(closed);
        for handle in [0, closed, u64::MAX] {
            assert_eq!(super::media_call_set_focus(handle, 1), 1);
            let ticket = super::media_live_start_with_profile(handle, 1, 0, c"push".into(), c"opus".into(), 48_000, 1);
            assert!(ticket.to_str().is_empty());
            assert_eq!(super::media_live_last_error(handle).to_str(), super::STALE_HANDLE);
            super::media_live_stop(handle);
            assert_eq!(super::media_live_state(handle), super::SUB_IDLE);
            assert!(super::media_live_endpoint_addr(handle).to_str().is_empty());
            assert_eq!(
                super::media_live_subscribe_with_addrs(handle, c"x".into(), c"".into()),
                1
            );
            assert_eq!(super::media_live_preconnect(handle, c"x".into(), c"".into()), 1);
            assert_eq!(super::media_live_admit(handle, c"x".into()), 1);
            super::media_live_unsubscribe(handle);
            assert_eq!(super::media_live_add_member(handle, c"x".into(), c"".into()), 1);
            assert_eq!(super::media_live_remove_member(handle, c"x".into()), 1);
            assert_eq!(super::media_live_member_levels(handle).to_str(), "{}");
            assert_eq!(super::media_live_speech_level(handle), 0.0);
            assert_eq!(super::media_live_set_audio_enabled(handle, 1), 1);
            assert_eq!(super::media_live_set_video_enabled(handle, 1), 1);
            assert!(super::media_live_summary(handle).to_str().is_empty());
            assert_eq!(super::media_live_set_audio_preference(handle, c"opus".into()), 1);
            assert!(crate::video::media_video_start(handle, c"x".into()).to_str().is_empty());
            assert_eq!(
                crate::video::media_video_last_error(handle).to_str(),
                super::STALE_HANDLE
            );
            assert_eq!(
                crate::video::media_video_set_render_cb(handle, std::ptr::null(), ignore),
                1
            );
            crate::video::media_video_clear_render_cb(handle);
            crate::video::media_video_stop(handle);
            super::media_call_close(handle);
        }
    }

    fn an_audio_catalog() -> iroh_live::media::Catalog {
        let track = |codec: &str, rate: u32, channels: u32| {
            serde_json::json!({
                "codec": codec, "container": { "kind": "legacy" },
                "sampleRate": rate, "numberOfChannels": channels,
            })
        };
        serde_json::from_value(serde_json::json!({ "audio": { "renditions": {
            "0.opus": track("opus", 48_000, 2),
            "1.liquid.pack-3": track("liquid", 24_000, 1),
            "2.pcm": track("pcm", 24_000, 1),
        }}}))
        .expect("a catalog")
    }

    /// Security invariant: a call member's catalog names any rate it likes,
    /// and the decoder sizes its buffers by it, so a track at a rate no audio
    /// has is not offered.
    #[test]
    fn audio_at_a_rate_no_call_has_is_not_opened() {
        let mut catalog = an_audio_catalog();
        let names = |catalog: &iroh_live::media::Catalog| -> Vec<String> {
            super::audio_renditions(catalog).into_iter().map(|r| r.name).collect()
        };
        assert_eq!(
            names(&catalog),
            ["0.opus", "1.liquid.pack-3", "2.pcm"],
            "all our apps send"
        );
        for (rate, channels) in [(1, 1), (u32::MAX, 1), (24_000, 0), (24_000, 255)] {
            let pcm = catalog.audio.renditions.get_mut("2.pcm").expect("it is there");
            (pcm.sample_rate, pcm.channel_count) = (rate, channels);
            assert_eq!(names(&catalog), ["0.opus", "1.liquid.pack-3"], "{rate} Hz, {channels}");
        }
    }

    /// Any catalog and any timeline a call member can publish
    /// (crates/idfon-stress).
    #[test]
    fn any_audio_offer_and_timeline() {
        let sample = an_audio_catalog();
        let text = serde_json::to_string(&sample).expect("JSON");
        let policy = crate::audio_rendition::Policy::new();
        idfon_stress::text("audio catalogs", &[&text], |text| {
            let Ok(catalog) = serde_json::from_str::<iroh_live::media::Catalog>(text) else {
                return;
            };
            let renditions = super::audio_renditions(&catalog);
            let chosen = policy.choose(&renditions, Some("liquid"), crate::audio_rendition::decodable);
            if let Some(chosen) = chosen {
                let config = &catalog.audio.renditions[&chosen.name];
                assert!(idfon_media::seam::opens_audio(config.sample_rate, config.channel_count));
                super::offer_replaced(&sample, &catalog, chosen);
            }
        });
        idfon_stress::rounds("audio cut-over", |rng| {
            let mut heard_until = Some(u128::from(rng.number()));
            for _ in 0..4 {
                let pts = rng.number() % (1 << 61);
                let frame = super::AudioFrame::new(
                    moq_net::Timestamp::from_micros(pts).expect("in range"),
                    vec![0; rng.below(2_000) * 8].into(),
                );
                if let Some(rest) = super::unheard(&mut heard_until, frame, 2) {
                    assert_eq!(rest.data.len() % 8, 0, "whole samples");
                }
            }
        });
    }
}
