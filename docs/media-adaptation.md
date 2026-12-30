# Media adaptation: measurement + network adaptation for live calls

Why: MVP focus is human↔human calls, where robustness of the audio/video streams
comes first, then quality. Two capabilities are missing:

1. **Measure and track** reliability/quality of live audio and video streams.
2. **Adapt** to changing network conditions (Wi-Fi↔cellular transitions,
   congestion): scale video down (720p→480p→360p, fullscreen→square), use Opus's
   responsive-bandwidth features, and automatically shed video when audio is
   breaking up.

Part A is the field knowledge (how modern VoIP does this); part B is our stack
reviewed against it; part C is the prioritized test/change list.

Cross-cutting requirement (B2): media configuration must be **dynamic and
demand-based** — quality *and form* reconfigured during a call from network
condition and application needs, not fixed at call start.

## A. How modern VoIP handles this

### A1. The signals everybody measures

- **Round-trip time + min RTT**: only the *difference* between current RTT and
  the idle-path minimum means "queueing". Absolute RTT is propagation + queue.
- **Loss rate and loss *bursts***: isolated loss and a 300 ms burst are the same
  average and a completely different user experience. RFC 3611 (RTCP-XR) burst/
  gap loss metrics exist exactly for this: burst/gap densities and durations.
- **Jitter** (RFC 3550 interarrival jitter) and, more useful, **arrival
  histogram percentiles** — jitter buffers size to a percentile, not a mean.
- **Goodput / throughput estimate** — what actually arrived vs what could flow.
- **Freeze/underrun events** — frames not rendered in time (video), audio
  buffer underruns (WebRTC `concealedSamples`, `jitterBufferDelay`,
  `freezeCount`, `pauseCount`, `framesDropped` in `getStats()`).
- **MOS / R-factor** (ITU-T G.107 E-model) as the summary score that folds
  latency, loss burstiness and codec together. Benchmarks for humans:
  ITU-T G.114 (one-way): 0–150 ms acceptable for most applications, 150–400 ms
  acceptable with growing impact, > 400 ms unacceptable; jitter < 30 ms;
  loss < 1 %.

### A2. Audio: Opus features for responsive bandwidth

- **Adaptive bitrate** (ABR): encoder target bitrate driven by a bandwidth
  estimate. In WebRTC this is REMB/TWCC feedback → GCC → `setParameters({maxBitrate})`.
  Speech stays intelligible down to ~6–8 kbps (narrowband), so audio can always
  be squeezed before it is dropped.
- **In-band FEC** (Opus SILK LBRR, RFC 6716): each packet carries a copy of the
  previous packet's low-bitrate encoding. On a single loss, the decoder
  reconstructs from the *next* packet (one packet delay, no retransmit). Huge
  win on Wi-Fi burst loss; costs ~20–30 % bitrate at equal quality.
- **DTX + comfort noise**: Opus goes near-silent during pauses (callers talk
  ~40–60 % of the time). Saves that fraction of bandwidth for video.
- **PLC** (packet loss concealment): every Opus decoder does it — conceal short
  gaps, never emit clicks/silence at a gap boundary.
- **RED** (RFC 2198, "opus-red" in WebRTC): wrap the last 1–2 packets as
  redundancy in the next one. Similar purpose to FEC, works across codecs.
- **Jitter buffer** (the classic NetEQ design): adaptive target delay from
  measured arrival jitter; merges buffer + PLC + time-compression/expansion
  (accelerate/decelerate playout to keep the buffer on target) + comfort noise.
  The buffer should *shrink* on good paths (latency!) and *grow* on bad ones.
- **20 ms frames** default; 40–60 ms frames when bandwidth-bound (fewer packet
  headers, more coding efficiency), at the cost of loss granularity.

### A3. Video: degrade resolution before it breaks

- **Simulcast / SVC**: the sender encodes 2–3 renditions (or one scalable
  stream); the receiver or an SFU switches rungs. WebRTC does simulcast
  (3 encodings), SVC (VP9/AV1 spatial + temporal layers), and "quality scaling"
  (encoder drops internal resolution/framerate on its own).
- **Degradation preference**: `maintain-framerate` (drop resolution first) vs
  `maintain-resolution` (drop fps first) vs balanced. FaceTime/Zoom-style
  behavior on bad links: lower resolution and fps gradually, never stall.
- **Recovery**: keyframe requests (PLI/FIR) after loss, NACK+RTX retransmission
  for reference frames only, "skip frame" instead of queueing up.
- **Shed video before audio**: when the estimate can't carry audio + minimal
  video, the policy in production systems (FaceTime, WhatsApp, Teams) is to
  drop the video stream entirely — audio is the call. Reverse when conditions
  recover (often *not* automatic — most apps wait for the user).
- **A/V sync**: lip-sync via common timestamps; video late by more than a
  frame budget is dropped, not delayed.

### A4. Congestion control

- **Delay-based first**: GCC (Google Congestion Control — the WebRTC default,
  hybrid delay + loss), SCReAM (RFC 8298, designed for video), NADA (RFC 8698).
  Delay-based controllers back off on *queue build-up* before loss appears.
- **Pacing**: send smoothed, never in bursts (bursts create loss on Wi-Fi and
  cellular uplinks even at the right average rate).
- **Priority**: under congestion, allocate to audio first, then base video
  layer, then enhancement layers. MoQ formalizes this as object priorities +
  "newest wins" delivery (drop stale objects rather than queue them).
- The controller runs at the *sender*; the receiver's contribution is
  feedback (loss, arrival times, RTT). On a one-way-saturated link the
  receiver can only see: bytes arriving (goodput), RTT inflation through the
  ACK path, and ACK loss as a proxy for path loss.

### A5. Wi-Fi ↔ cellular and cell-to-cell transitions

The core problem: an IP address change kills the 5-tuple.

- **TCP flows die**; **UDP flows die** unless the protocol handles migration.
- **WebRTC/ICE**: has no migration — recovery is an **ICE restart**
  (renegotiation + new candidate gathering + connectivity checks), seconds of
  media outage, and it needs the signaling channel to survive. Keepalives
  (STUN, 15–30 s) keep NAT bindings alive but do not help when the address
  changes.
- **QUIC** built connection migration in from day one: connection IDs decouple
  the connection from the 5-tuple; a new path is validated with
  PATH_CHALLENGE/PATH_RESPONSE and the connection continues on it.
  Multipath QUIC (draft-ietf-quic-multipath) runs both paths at once — the
  make-before-break ideal for Wi-Fi→cellular handoff.
- **Apple platform**: `NWPathMonitor`/`pathUpdateHandler` reports interface
  changes *before* traffic fails; `NWConnection.multipathServiceType`
  (`.interactive`) gives MPTCP for TCP flows. UDP apps must react themselves:
  pre-emptively rebind or migrate when `NWPathMonitor` says the interface
  changed. iOS "WiFi Assist" makes the switch *sudden and unilateral*.
- **Relay fallback**: when direct paths die mid-call, a relay path (TURN in
  WebRTC, iroh relays here) should take over without tearing the call down.
- **Cell-to-cell** (tower handoff, CGNAT rebind): usually the address survives
  but latency and loss spike for 1–3 s and MTU can change. The right response
  is congestion-control backoff + jitter-buffer growth, *not* a reconnect.
- Production apps also **duplicate critical packets** across paths during
  handoff (e.g. MPTCP DAPS — duplicate data ACK per path, RFC 8684) and
  **pre-warm** the target path (e.g. FaceTime's multipath, WhatsApp's calls).

## B. Our stack today (reviewed)

Transport is **MoQ (media over QUIC) over iroh 1.4** (moq crates via
`Frando/moq` `iroh-live-3` + `n0-computer/iroh-live` de7f43b). The media plane
is `crates/idfon-live-media` (call plumbing), `crates/iroh-c-ffi/src/media.rs`
(shell capture adapter), `src/video.rs` (video receive), and
`crates/idfon-media` (headless test harness).

### What already exists (better than expected)

- **Path-aware transport**: iroh 1.x connections expose `conn.paths()` with a
  selected path, `is_relay()` distinction and per-path stats. Path migration
  (direct↔relay, address change) is a transport capability, and
  `iroh-live/src/util.rs` folds it into `NetworkSignals` (rtt, `min_rtt`
  *per path id*, `rtt_samples`, `loss_rate`, `goodput_bps`, `delivery_bps` —
  the publisher's own capacity estimate carried on the wire —,
  `congestion_events`) with correct freshness semantics.
- **Receiver rendition adaptation**: `moq-media/src/adaptive.rs` (1661 lines)
  is a real ladder controller — sustained-hold downgrade on loss/queueing/
  goodput-ratio, emergency drop-to-lowest on loss spikes, upgrade probes with
  cooldowns, rtt-baseline-per-path so a relay fallback doesn't read as a
  permanent queue. Wired in `iroh-c-ffi/src/video.rs:232`
  (`track.enable_adaptation(subscription.signals().clone())`).
- **Opus knobs exist in moq-audio**: `encode::Options` has `bitrate`, `fec`,
  `dtx`, `frame_duration` (2.5–60 ms).
- **Audio playout**: `PacedPlayback` (crates/idfon-media/src/seam.rs) —
  50 ms prebuffer after startup/underrun, 20 ms pacing chunks, drop-oldest
  back to 50 ms above a 250 ms ceiling (anti-bloat), plus a sink-side
  ~50 ms device buffer and target-latency trimming.
- **Measurement hooks, headless**: `ListenStats` (idfon-media/src/live.rs) —
  startup_ms, arrival_jitter_ms (stddev of intervals), max_gap_ms,
  stalls_over_100ms, missing_packets (pts holes), prebuffer_ms — and the
  per-frame timing CSV in media.rs (`frame,arrival_us,...,sink_buffered_ms`).
  Bench harnesses exist (`docs/benchmarks.md`, `scripts/relay-bench.sh`,
  `scripts/voice-latency-report.sh`).

### Gaps against the goals

1. **Video has a ladder mechanism but no ladder.** Live calls publish a single
   rendition (`iroh-c-ffi/src/media.rs:399`, `vec![VideoRendition::new("video")]`,
   fixed 720x1280 RGBA pushed from the shell). The 180p/360p/720p simulcast
   ladder exists only on the *file* publish path (crates/idfon-media/src/video.rs).
   `enable_adaptation` with one rendition can only choose that one — the
   user-visible 720p→480p→360p (or fullscreen→square) degradation does not
   exist yet for calls.
2. **Opus FEC/DTX off, bitrate static.** `AudioOptions::default()` =
   `fec: false, dtx: false`; bitrate is a process-global `BITRATE` const
   (32 kbps/channel) set only manually (`media_audio_set_bitrate`). No
   feedback-driven audio ABR even though `NetworkSignals.delivery_bps` /
   `goodput_bps` are sitting right there.
3. **No persistent quality tracking.** The counters (`AUDIO_QUEUE_UNDERRUN_SAMPLES`,
   `VIDEO_FRAMES_CONSUMED`, ListenStats) go to `eprintln!` logs or headless
   harness runs. Nothing per-call is recorded (telemetry crate exists:
   `docs/observability.md`), no trend over time, no way to answer "did calls
   get better/worse this release". `Diag` (`docs/diag.md`) could carry a
   per-call quality summary.
4. **Wi-Fi→cellular breakage is reproduced but not diagnosed.** The user sees
   audio/video breakup and freeze after the transition. Candidate causes:
   (a) path switchover latency or failure in iroh on interface loss (no new
   direct candidates; relay path must take over);
   (b) media-layer stall that never recovers: MoQ on QUIC streams
   head-of-line-blocks behind the gap and the receive side re-prebuffers 50 ms
   then plays the backlog late (only partly mitigated by drop-oldest);
   (c) RTT-baseline/path switch confusing adaptation. Unknown which.
5. **No app-level network awareness.** No `NWPathMonitor` anywhere in ios/ or
   mac/ — we learn about interface changes only after media breaks. Modern
   apps pre-adapt (shrink video, grow jitter buffer) on the *notification*.
6. **No shedding policy.** Nothing turns video off automatically to rescue
   audio (the FaceTime rule), and nothing turns it back on.
7. **Jitter buffer target is fixed** (50 ms) instead of adaptive to measured
   jitter; fine on clean LAN, wrong on cellular.
8. **No burst/gap loss metric** — `arrival_jitter_ms` + `stalls_over_100ms`
   are the right shape but not tracked per call; nothing computes an R-factor/
   MOS-like summary.

## B2. Dynamic media configuration (quality and form)

Modern clients do not configure a call once; they hold a **media profile** that
both drivers below can move at any time mid-call:

- **Network condition** (N): the adaptation loop of A3/A4 — bitrate, fps,
  resolution rung, jitter-buffer target, video on/off.
- **Application need** (A): what the call *is* right now — audio call (waveform,
  no video), video call (bar → fullscreen), watch-together (receive-side video
  priority), stereo vs mono (media quality: music vs speech), agent/voice-agent
  calls (latency-first, no video), voice messages (offline, higher quality
  tolerated). The app decides the *form* it wants and the ceiling it is willing
  to pay for; the network loop picks within that.

Importantly, **the reconfiguration mechanism already exists** — this is the
same division of labor as WebRTC (`getStats`/`setParameters`/simulcast), done
at the MoQ layer (verified in the vendored `Frando/moq` `iroh-live-3` +
`n0-computer/iroh-live` de7f43b sources):

- The catalog is **dynamic mid-call**: `RemoteBroadcast` watches it
  (`Watchable<CatalogSnapshot>`); renditions can appear/change mid-session and
  the subscriber follows; the publisher can add/update tracks.
- **Video quality adaptation is done**: `VideoTrack::enable_adaptation`
  follows `NetworkSignals` with hysteresis (holds, cooldowns, probes,
  emergency drop-to-lowest), plus explicit `requested()`/`switched_to()`
  control and `enable_adaptation_with` for custom thresholds.
- **Audio is reconfigurable mid-stream**: `Producer::set_bitrate()` (Opus
  target while streaming), `fec`/`dtx`/`frame_duration` knobs.
- **Form/stream toggles** exist at our FFI (`media_live_set_audio_enabled`,
  `media_live_set_video_enabled`, `media_audio_set_bitrate`).

Do not build a new reconfiguration mechanism. The missing piece is the
**policy layer** — who moves which knob when — shaped like this:

1. **One profile state per call leg** (thin, no new apply path): video rung/
   fps/aspect (fullscreen→square→bar), audio bitrate/channels/frame duration,
   FEC/DTX, video on/off, jitter target. It *records* what the existing knobs
   were last set to and what the demand allows; the existing setters and
   `enable_adaptation` remain the only things that touch the media plane.
2. **Negotiation in the control plane**: `IDFON-LIVE/1` carries profile fields
   at invite today (codec, sample rate, stt/tts, sides); mid-call updates need
   the same envelope extended with `action=update` for wire-visible fields
   (form changes like fullscreen→square are receiver-local and need no wire
   change; stream additions/removals already exist as enable/disable).
3. **Convergence, not oscillation**: every automated change gets hysteresis
   (hold, cooldown, probe — already the adaptive.rs vocabulary) and every
   change — human or automatic — lands in the per-call quality record (C1) as
   an event with its trigger, so a bad call can be replayed.
4. **Degradation order is policy, applied by one state machine**: quality
   (bitrate/fps/rung) → form (aspect/layout) → channels (stereo→mono) →
   stream (video off) → codec mode (narrowband). Restore in reverse on
   sustained recovery. Application need sets where in this order the call is
   allowed to start and how far it may fall. Note the two adaptation loops
   must not fight: the video rendition loop (`adaptive.rs`) is autonomous
   within its rungs; the policy layer orders rung *ranges*, video on/off and
   the audio knobs.
   **The stereo step flips FEC**: stereo on = quality mode (FEC off, the
   stereo image is worth the bytes); auto stereo-off = resilience mode (FEC
   on: with mono there is no channel coupling to corrupt, and the measured
   recovery win is mono speech). So "turn off stereo" doubles as "turn on
   recovery", one step on the way down and the reverse on the way up.
   **Simulated stereo keeps the ear wide on a mono wire** (user idea,
   2026-10-28): the stereo step's middle rung transmits mono (FEC-safe,
   halves the bitrate) and the shell re-synthesizes the image at playback —
   Apple's 3D audio support (`AVAudioEnvironmentNode` listener/source
   positions, or a cheap Haas/decorrelation widener) with well-known spatial
   offsets. Receiver-local presentation, zero wire change, lives on the
   playback-bus seam like the form changes. Ladder: stereo → simulated
   stereo (mono payload + spatial render) → mono flat. **Battery is a gate,
   not an afterthought**: default to the cheap widener (a few delays and
   filters, negligible cost); the full `AVAudioEnvironmentNode` path, and
   head-tracked Spatial Audio especially, only if a battery measurement
   clears it — otherwise the rung degrades to plain mono rather than drain
   the phone. Caveats: the directionality is synthesized (not the real
   capture image), and the AEC echo reference must match the *rendered*
   output or the spatialization tails leak into the residual echo.

This subsumes the one-off adaptation items below: C4 (rendition ladder) is the
network-side rung mechanism, C7 (auto video-off) is one policy rule over the
profile, C8 (jitter target) is a profile field, C9 (NWPathMonitor) is just
another trigger.

**2026-12-02 — slide-up rung choice (`iroh-c-ffi/src/video_abr.rs`).** The
publisher offers low (240×426, 250 kbps), medium (480×854, 800 kbps), and high
(720×1280, 2 Mbps) renditions. The upstream player's automatic choice
(`moq-ext-adaptive`) starts at the best rung the delivery estimate covers and
steps down only on the estimate or loss. On a weak Wi-Fi call the estimate
read ~5 Mbps while ~650 kbps got through: the player held high, every group
arrived late and was skipped, and the picture ran at 2–9 fps. The receiver now
pins the player and moves the rung from what the frames show: it starts at
low, climbs one rung after 3 s of clean playback (frames on time, no skips,
loss < 2 %, estimate ≥ 1.25× the next rung when known), drops one rung on
lateness > 250 ms for 500 ms, a skipped group or loss ≥ 10 %, and drops to low
on lateness > 1.5 s or two skips in 6 s. A good link reaches high in about
8 s.

Voice comes first, and video loses every time. A climb onto a rung the link
cannot carry fills the bottleneck queue with video and the audio waits behind
it; on a 500 kbps relay cap, steady video on a rung that fit caused 0–8 audio
gaps over 100 ms per 45 s, and failed climbs raised that to 16–43. So a climb
is on trial while the player switches and for 6 s after: frames 100 ms late
for 200 ms end it (about 1 s after the climb), and a failed climb waits at
least 30 s before the next try (×4 after each further failure, up to 5 min).
That cut audio gaps to 8–16 per 45 s across the 500 kbps, 1.2 Mbps and bursty
links (from 16–43, 20–24 and 31–37), with none on a direct link. Each failed
climb still costs a few gaps; smaller rung steps, smaller keyframes or
transport pacing would cut that further.
`scripts/video-pair.sh --cap <bytes/s> [--burst <bytes>]` reproduces
constrained and bursty links on a local relay. (The sizes in this paragraph
are the original ladder; see the sweep below for the current one.)

The same change fixed the frame rate: the video loop slept on early frames for
the A/V clock while the player's latest-frame slot dropped the frames behind
them, so calls rendered 10–15 fps instead of 30 (since the 2026-11-18 iroh-live
port).

**2026-12-02 — ladder sizes from a VMAF sweep (`scripts/video-ladder/`).**
Three 10 s talking-head clips (two static at a desk, one handheld with hand
motion), 5 sizes × 3 frame rates × 7 caps, encoded with the app's hardware
H.264 settings, upscaled to 720×1280 and scored with VMAF (TV model; the
phone model ranks the same). The encoder spends about 70 % of the cap.

| cap | 240×426 | 360×640 | 480×854 | 720×1280 |
| --- | --- | --- | --- | --- |
| 250 kbps | 54/56/51 | 64/63/60 | 68/62/63 | 70/51/63 |
| 600 kbps | 55/62/54 | 70/76/70 | 78/82/76 | 83/83/81 |
| 2 Mbps | 55/62/54 | 70/77/70 | 80/85/81 | 92/95/92 |

(desk / handheld / desk, at 30 fps or 24 fps for the handheld clip.) 240×426
tops out near 55 whatever it is given. Halving the frame rate gained the
static clips 2–4 points but cost the handheld clip 10–20, so every rung keeps
the camera's rate. At a picture-in-picture size (360×640 shown), 480×854 at
600 kbps scores within 3–5 points of 720×1280 at 2 Mbps. The ladder is now
low 360×640 at 200 kbps, medium 720×1280 at 700 kbps, high 720×1280 at
2 Mbps. Low is 200, not 250: on a 500 kbps relay cap (`scripts/video-pair.sh
--cap 62500`, three runs each) 250 left too little headroom (23–30 fps,
47 audio stalls per 45 s against 34 for the old ladder); 200 gave 26–30 fps
and 29 stalls.

**2026-12-02 — A/V gate without a cliff.** One side of a capped call sometimes
sat at 10–15 fps on low (2 of 10 sides at 500 kbps), even with climbs off.
Every frame arrived and decoded; the A/V gate (`av.rs`) threw most away. On a
capped link audio buffers ~230–400 ms (the sink trims above 400). The gate
showed a frame due more than 250 ms out at once and held one due sooner; with
audio ~245 ms deep, jitter alternated the two, and each frame shown at once
flushed the older held ones. Now an early frame waits until it is due or for
250 ms, whichever is sooner, and a late frame shows at once (dropping late
frames would freeze the picture if video trailed audio by a steady offset).
The audio anchor now uses the end of each write: it used the start, so video
waited one audio frame (~20 ms) too long. After: 12 of 12 sides at 30 fps at
500 kbps.

**2026-12-03 — start one rung up on a direct path.** Two calls between iPhones
on the same home Wi-Fi (direct path, 7–16 ms round trip, 4–15 Mbps estimate)
each opened on low (360×640 at 200 kbps) for 5–6 s, and the person on the other
end said at once that the picture was blurry until the sender held still. In
the second call one failed climb to medium ("climb late", 7 s in) kept that
side on low for the last 48 s: the failed hold needed 30 s of clean playback,
and that link never went 30 s without a frame over 200 ms late or a 2 % loss
sample. WebRTC starts from a 300 kbps estimate but probes at 3× and 6× of it
right away, so a good link reaches good quality within a couple of seconds;
LiveKit starts at 90 % of the target bitrate. Now:
- A measured direct path (the sample has a round trip) starts on medium unless
  its delivery estimate is known and below 1.25× medium. The start is on trial
  like a climb. Relay and unmeasured paths still start low: a relay is shared
  and paid for. `NetworkSample::default()` reads as direct, hence the round
  trip test.
- A failed rung's hold (30 s, ×4 per further failure, up to 5 min) runs on wall
  time from when the rung was left, then needs the base hold of clean playback.
  A link that blips now gets its retry 30 s later instead of never.
- The `video rung` log line carries `late_ms` for drops caused by lateness, and
  a `video rung start` line names the start rung and why. The next real call
  shows whether a "climb late" was 120 ms or 900 ms.

Harness, 45 s runs, same day (audio gaps over 100 ms per side):

| link | main | this change |
| --- | --- | --- |
| direct | 0; low → medium at 3 s → high at 8 s | 0; medium from the first frame → high at 3 s |
| 500 kbps cap | 2–16, median 8 (10 sides) | 6–19, median 10 (8 sides) |
| 1.2 Mbps cap | 11, 14 | 11, 12 |
| 650 kbps, 400 KB burst | 12, 12, 60, 21 | 13, 17, 15, 13 |

Main's bad bursty run is the known stuck rung (below); it is not gone, only
absent from these two runs. The base hold stays 3 s: at 2 s the first climb on
a capped relay link came 1 s sooner and audio gaps at 500 kbps doubled (9–32,
median 15.5, 10 sides).

**2026-12-03 — audio counters that hear what the listener hears.** The same
two phone calls reported 23–36 "stalls over 100 ms" and up to 4.2 s gaps per
side, and the listener did hear the voice break up now and then. But the
counters could not say when, or how often:
- A voice encode withholds silence (DTX). The arrival fold did not know, so
  every pause between words counted as a stall, `max_gap_ms` was the longest
  listening pause, and the jitter was mostly pauses.
- `missing_frames` counted those pauses too, at ~1.5× their length: it divided
  by the first frame after a pause, which is short (~13.5 ms).
- Nothing counted the dropouts themselves: `PacedPlayback` refilled silently
  when it ran dry. (`underrun_samples` is the sender's mic padding.)
- The harness pushed a tone that never stopped, so no pause ever fired there.

Now the listen loop passes declared pauses (`Read::End`) to the arrival fold,
which leaves their quiet out of the gap, jitter and missing counts, and to
`PacedPlayback`, which records each time playout runs dry outside a pause. The
record gains `audio.pauses`, `unbridged_gaps` (moq's holes too long to
bridge), `starvations`, `starved_ms`, `longest_starved_ms` and `late_emits`
(chunks handed to the sink over a chunk late, the sign of a pacing thread
that woke late). Each starvation also logs `audio starved quiet_ms=…` under
target `quality`, so a call's log lines dropouts up against `video rung`
changes. The harness now talks in spurts (2.5 s tone, 1.5 s silence).

First harness read (45 s per side): direct, 0 starvations and 11 pauses. At
500 kbps, 9–10 starvations (405–661 ms in all) against 10–17 arrival gaps over
100 ms: the 200–400 ms buffer absorbs many gaps. On the bursty link, 3–6
starvations (423–957 ms). Every starvation in those runs fell inside a failed
climb, between the climb and its `climb late` drop about 2 s later
(`late_ms` 185–259); none came while the rung fit. The trial is meant to end
a failed climb within ~1 s. Here the audio ran dry before the trial ended.

**2026-12-03 — dry audio ends a climb.** `PacedPlayback` now bumps a per-call
counter (`MediaCall::audio_dry`) when playout runs dry outside a pause. It
does this on the pacing thread, as the dropout starts: no frame arrives while
it lasts, and a starvation is only known once it ends. Slide-up reads the
counter every 100 ms. A climb on trial, or a start above the lowest rung, is
undone at once (`audio dry`) and counts as a failed climb. Outside a trial a
dropout only restarts the climb hold: it may have nothing to do with video.

Harness, 45 s, starvations per side (main → this change):

| link | main | dry audio ends a climb |
| --- | --- | --- |
| direct | 0 | 0 |
| 500 kbps | 9, 9, 9, 10 (405–661 ms) | 0, 4, 7, 4, 5, 5 (0–380 ms) |
| 650 kbps / 400 KB burst | 3, 6 (423–957 ms) | 5, 6, 7, 8 (694–1270 ms) |

At 500 kbps a failed climb now ends ~1.1 s in, not ~2.2 s; dropouts halve. On
the bursty link nothing improved: the burst hides the cap for ~3 s, so by the
first dropout the relay already queues ~1 s of video ahead of the audio, and
dropping the rung cannot unsend it. Most dropouts left in either profile come
just after the drop, while that backlog drains. Ending a climb before the
audio runs dry needs an earlier signal, such as playout depth falling during
the trial.

The same tests found a lost wakeup in `PacedPlayback::drop`. It set `done` and
notified without the queue lock, so a drop that landed between the pacing
thread's `done` check and its `wait` blocked on `join` for good. That stalled
whatever dropped the player: a call ending, or a re-subscribe. Now `done` is
set under the lock.

**2026-12-03 — HEVC where the device encodes it.** FaceTime sends HEVC.
moq-video already encodes and decodes H.265 through VideoToolbox (`hev1`, Main
profile, QP floor 23), and every Mac and iPhone the apps run on has an HEVC
hardware encoder. The ladder sweep, rerun with `sweep.py --codec hevc` (three
clips, full frame rate, caps 120 kbps–2 Mbps), mean TV VMAF H.264 → HEVC:

| cap | 360×640 | 480×854 | 540×960 | 720×1280 |
| --- | --- | --- | --- | --- |
| 150 kbps | 51 → 54 | 51 → 56 | 49 → 56 | 46 → 49 |
| 200 kbps | 58 → 61 | 59 → 63 | 58 → 63 | 54 → 62 |
| 300 kbps | 65 → 66 | 68 → 71 | 68 → 72 | 67 → 73 |
| 700 kbps | 72 → 72 | 80 → 80 | 81 → 82 | 85 → 87 |
| 2 Mbps | 72 → 72 | 82 → 82 | 85 → 85 | 93 → 94 |

The gain is largest at low caps on larger frames, where H.264 smears detail.
At 200 kbps HEVC peaks at 480×854 or 540×960 (63); 480×854 is ahead on the
handheld clip at 150 kbps and costs fewer pixels. Both codecs spend about
70 % of the cap below 700 kbps; HEVC spends 5 % less at 2 Mbps.

Now each process asks once whether an HEVC encoder opens
(`live_video_codec`, ~5 ms). If one does, every rung is HEVC and low is
480×854 at 200 kbps; if not, the H.264 ladder stays. Bitrates are unchanged,
so the link carries the same load. Receivers need no change: the apps decode
with VideoToolbox, every moq-video pin they have shipped with decodes H.265,
and nothing else decodes call video.

Harness, 45 s, per side (H.264 is the "dry audio ends a climb" run above):

| link | H.264 starvations | HEVC starvations | H.264 gaps > 100 ms | HEVC gaps > 100 ms |
| --- | --- | --- | --- | --- |
| direct | 0, 0 | 0, 0 | 0, 0 | 0, 0 |
| 500 kbps | 0–7, median 4.5 | 2–4, median 3 | 2–7, median 5 | 1–5, median 4 |
| 650 kbps / 400 KB burst | 5–8 (694–1270 ms), 4 sides | 3–7, median 3.5 (384–1037 ms), 10 sides | 15–27 | 1–25, median 14.5 |

Frame rates match (29–30 fps on direct and at 500 kbps), and direct reaches
high at 3 s with either codec. Two of five bursty HEVC runs had one ~925 ms
arrival gap, both after a `late` drop from medium to low; earlier H.264 runs
on that profile showed the same at 840 ms. It is the backlog draining (above),
not the codec.

HEVC is patent-pooled. Pools collect on the device's codec, so an app that
encodes through the OS's own codec (VideoToolbox) is the usual covered case;
so HEVC is Apple-only, never a GPU encoder on Linux (which could be a server
we run: cloud encoding can owe royalties), never a bundled software codec, and
not for server-side transcoding or stored distribution (LL-HLS channels)
without checking first. If idfon ever has to stop sending HEVC, builds people
do not update must stop too. So HEVC is fail-closed behind a remote switch
(`idfon-core/src/switches.rs`): a build encodes it only while the TXT record
`_features.idfon.net` says `hevc=1` and that answer is under a day old. A
deleted record, `hevc=0`, or no answer yet means H.264; a failed lookup keeps
the last yes for at most a day. Each publish starts a lookup if one is due
(hourly) or the last one failed, alongside endpoint setup; until something
answers, one call waits up to 500 ms for it. The `video codec` log line gives
the codec and why (`switch on`, `switch off`, `no HEVC encoder`).

Open:
- **A rung that does not fit can stick.** On the bursty link (650 kbps,
  400 KB burst) one side of one run in two sat on medium at ~20 fps with 33
  audio gaps. The player skips frames more than 150 ms behind the live edge,
  so the frames that do arrive are fresh: lateness stays low and pts jumps
  stay under the 300 ms skip test, and slide-up never drops. A received-rate
  signal (frames per second of pts against the catalog rate) would catch it,
  but a camera that slows in low light looks the same.
- **How deep audio sits before it plays.** The per-call record now has
  `audio.playout_p50_ms`, `playout_p90_ms` and `playout_max_ms` (buffered
  audio after each write; device output latency comes on top), and
  `video-pair.sh` prints them. Harness: direct 60–100 ms, 1.2 Mbps cap
  200–300, 500 kbps cap 220–400. The capped relay delivers in bursts, so
  phones may differ: read the depth from a real call before tuning audio
  buffering (latency against dropouts) or replacing the per-frame A/V gate
  with a smoothed video delay.
- **To try: low at 150 kbps** instead of 200 (Don, 2026-12-02), for more
  audio headroom on the worst links at the cost of a softer picture there.
  Compare audio gaps first (`--cap 62500`, and `--cap 81250 --burst 400000`).

**2026-11-15 — iOS video admission: photo-first ladder tried and removed.**
At the time the receiver started at the **middle** rung and stepped from
there (since replaced by slide-up, above).

A photo-first admission gate was built on top of that and removed the same day
(commit `1f0bf9ba`, reverted): a 160×284 still rung, 1.5–10 s update cadence,
and multi-window promotion before normal capture. It made calls look frozen —
a still that updates every few seconds is indistinguishable from a hung call,
and no health threshold is worth that impression. The rule learned: capacity
pressure removes pixels or the picture, never the frame cadence. The `photo`
rangement name, the `media_video_set_photo_mode` receiver idle-hold, and the
`call_video_*` control messages are gone with it.

The health telemetry built for that gate is kept: `delivery_bps_mean`,
`video_frames_received`, `video_rendition`, `video_frame_age_ms`,
`audio_stalls_over_100ms`, and `audio_missing_frames`. It is read-only
observability for diagnosis; nothing gates video on it now.

**2026-12-06 — the verdict hears dropouts.** Three calls between two phones on
one home Wi-Fi (direct IPv6, 10 ms round trip, loss under 0.2% on the media
path) read poor on 5 of 6 legs. The verdict made a leg poor on any arrival
gap over 100 ms, and LiquidCodec frames arrive every 80 ms: ordinary jitter
made 17–27 such gaps in a 30 s video call that played out with one 163 ms
dropout. The verdict and the turn-off-video tip now read playout dropouts
(`Leg::audio_starvations`): one or two make a leg fair, three poor. The
arrival-gap counter keeps its definition, so harness numbers stay comparable.

**2026-12-13 — per minute, and only real loss.** A 4.5 min video call
between a phone on home Wi-Fi and one on cellular read poor, with the tip to
turn the video off, on the Wi-Fi phone. Its record had five dropouts (641 ms
in all, 0.24% of the call) and 3.5% loss. But a record covers the whole call,
so three dropouts made any call poor however long it ran. And the loss came
from iroh-live's link sampler, which counts every packet noq declares lost:
noq declares late or reordered packets lost and takes them back once they are
acknowledged, and 1,717 of that call's 1,827 losses were taken back (0.2%
lost). Now:

- Three dropouts make a leg poor only at two or more a minute of its window
  (`Leg::window_ms`; a leg without it, from an older peer, reads the count
  alone). A 30 s check with three is still poor. That call is fair.
- The turn-off-video tip waits for that too. One dropout, or a few in a
  long call, no longer suggests it.
- The health samples read loss off the selected path's own counts, less MTU
  probes and less the losses taken back (`PathLoss` in iroh-c-ffi health.rs),
  as the video rate has since 2026-12-04. The record's timeline, the live
  checks and the status line all read that.
- The audio rendition policy (iroh-c-ffi `audio_rendition.rs`) read the
  sampler's loss, which also counted spurious losses and was the wrong
  direction: a subscriber's own packets (its acks, and its own audio and
  video), not the audio it plays. A subscriber whose own video filled its
  uplink could swap the music it heard (a Music & Stereo call: Opus played,
  LiquidCodec on offer) to LiquidCodec for 10 s or more. Since 2026-12-14 it
  reads the incoming audio's own loss (`IncomingLoss`): the share of packets
  the decoder rebuilt or concealed over 2 s, from 20 packets up. The delivery
  estimate (< 64 kbps) stays: it is the path toward the subscriber. Liquid
  calls are unchanged; their cheapest rendition is the one they play.

The same calls counted 210–313 missing frames, and a clean loopback harness
call 133, against no lost packets. After a declared pause the decode path
hands over a short tail on the old timeline (2.75 ms in the harness) before
the resumed frame carrying the pts jump. The tail used up the pause, so every
pause counted its whole length as missing. The fold now leaves the jump out
on either of the two frames after a pause, and reports the lost media in
milliseconds (`audio.missing_ms`): the iOS card turned frames into seconds at
20 ms a frame, a quarter of LiquidCodec's.

**2026-12-14 — mic gaps, not padded samples.** A 75 s video call between
two phones on one home Wi-Fi (direct, 7–29 ms round trip, no dropouts either
way) read poor on the answering phone and told its user to turn the video
off. Its only fault was 12,392 padded mic samples: iOS halts the audio
engine within a second of every call start, and on the answering phone that
lands just as its mic starts sending, so the far side lost about 0.5 s. Any
4,800 padded samples made a leg poor (meant as 100 ms at 48 kHz; calls send
24 kHz), and any padding at all made it fair, though padding inside a frame
is no hole anyone hears. Now:

- The send pump counts mic gaps (`Leg::audio_mic_gaps`,
  `audio_mic_gap_ms`): runs of padded frames that add up to a frame (20 ms)
  or more, each once when it ends (or once it has run 1 s), and logs each as
  it ends (`mic gap`, its length in ms). A gap still running at hang-up is
  none: the shell stops the mic just before the record folds (the first call
  on this build counted a 21 ms one). Padding before the mic's first samples
  is startup, for up to 1 s; a mic that has not delivered by then is counted
  from then on.
- Mic gaps set the verdict like dropouts: one makes a leg fair; three at two
  a minute, or a second or more that is 5% of the window, make it poor.
  `audio_underrun_samples` stays, for diagnosis only.
- Mic gaps never suggest turning the video off: the audio engine makes them,
  not the network.
- The iPhone restarts a halted engine at once instead of 0.3 s later
  (idfon-ios `AudioIO.engineConfigurationChanged`), which shortens that gap.

**Continuation:** [epic #208](https://github.com/donpark/idfon-legacy/issues/208)
tracks what remains: two-phone validation of the rung ladder, rung/threshold
calibration, and a separately approved release decision. No device call or
TestFlight upload has been done for the ladder.

### B2.1 Tie-in: LL-HLS (soon to come)

The dynamic profile work is deliberately transport-neutral because LL-HLS
support is coming, and the two line up almost exactly:

- **CMAF is the shared seam.** LL-HLS is CMAF parts (≈200 ms) + partial
  segments; our video pipeline is already fMP4/CMAF end to end
  (`video-media.md`). One encode → CMAF fragments → both the MoQ broadcast and
  the HLS packager. The rendition ladder should be produced *once* at this
  seam, not once per transport.
- **Catalog ≈ master playlist.** MoQ catalog renditions and
  `EXT-X-STREAM-INF` variants / rendition groups describe the same ladder;
  the profile's quality/form vocabulary must express both (bitrate/resolution
  rungs, audio variants like stereo/mono, form = which renditions are on offer).
- **ABR placement matches.** LL-HLS players switch variants client-side
  (throughput + buffer health, e.g. BOLA), like our receiver-side
  `enable_adaptation`. The policy layer should decide *rung ranges and demand*,
  leaving the switch mechanics to whichever receiver is active.
- **Reconfig ≈ variant switch.** Mid-call `action=update` semantics should map
  onto HLS variant-switch semantics: a codec-config change is a new init
  segment / discontinuity on the HLS side, so the same quality/form transition
  must be expressible in both. Do not let call-specific fields leak into the
  profile's core; keep them in the `IDFON-LIVE` envelope around it.

Practical rule: build the profile + ladder against the CMAF/rendition model
first (C4/C10), and the LL-HLS packager consumes the same objects. The
demand model (C11) gains an HLS mode (one-to-many watch, replay) alongside
the call modes.

### B2.2 Bi-directional connection health check (user-invoked)

A push-button health check that turns the quality record into advice and
actions:

- **Bi-directional**: the probe runs on both legs (each side measures its
  own downlink via `NetworkSignals`; results merge into one verdict),
  because a call is two broadcasts and either direction can be the sick
  one. A passive mode (read both ends' current records) plus a short active
  probe (a few seconds of paced traffic) covers in-call and pre-call use.
- **Entry points**: an in-call button ("check connection"), a contact-screen
  check before dialing, and optionally a connection-health agent that runs
  it conversationally and narrates the result (the `agents/bench` pattern;
  tips can ride the outbox tools like any agent output).
- **Output**: verdict + tips + **action buttons** that map 1:1 to policy
  degradations: Turn off video, Turn off stereo (mono halves the audio
  bitrate), Lower video quality. (Relay only was dropped 2026-12-19: round
  trips cannot say where a queue sits, and it most often sits at an end's
  own Wi-Fi or radio, which a relayed path crosses too.) Each button calls the same
  profile/policy seam as the automatic rules (B2.4), so a health check
  teaches the user what the auto-policy would do anyway, and every automatic
  change can be shown with its reverse button.
- **Tips are rules first**: thresholds over the quality record (loss or
  dropouts on the far leg while it gets our video → suggest our video off;
  stereo + weak link → mono; jitter → the jitter-buffer note). A leg measures
  its own downlink, and our camera only crosses the far one, so the local
  leg never asks to turn our video off (2026-12-19: a call to a phone on
  cellular with its camera off did, and turning it off changed nothing).
  RTT queueing makes a leg fair and suggests nothing. An agent layer can narrate the
  same rules in words; it should not invent new remedies.
- **Seam: tracing is shared, presentation is per app.** The shared layer
  owns the pure health-check tracing feature only: the probe, the merge of
  both ends' records, and a structured result plus progress events. Each
  shell owns how it runs and renders that (iOS: a sheet with check progress
  and action buttons; mac its own). The result schema
  and progress events are the contract; the two sides improve
  independently and incrementally.

This is the on-demand consumer of the C1 capture controls (#42): the health
check is what makes the record actionable in the field.

## C. Prioritized: what to test and change

### Field report (user device, 2026-10-28) — the ladder validated by hand

Wi-Fi calls are very good. During the Wi-Fi→cellular transition audio breaks
up (crackling, skipping) and video freezes sporadically. Turning off video
**helps** but audio still crackles. Turning off stereo (with video off)
**stabilizes the audio**.

Read against the stack: the handover gap is one problem (C2), but "audio
still crackles with video off" says the *settling* cellular leg is the
second one: the path lands in a capacity/loss regime where 72–96 kbps
stereo audio alone does not fit. The user's manual sequence (video off →
stereo off) is the B2.4 ladder executing by hand, and each step worked in
the predicted order — video off frees the most bytes (helps), mono halves
the audio bitrate (stabilizes). Crackling is the silence-hole path: a lost
frame becomes a zeroed gap with click edges; the conceal fill (PLC/LBRR,
shipped in the fork branch) converts those to soft dropouts. What this
changes: the transition fix is not only gap-taming (C2) but post-handover
adaptation — audio ABR (C5), the jitter buffer (C8), and the redundancy
mode (D7.1) are what make the cellular leg stable without user action.

Measure first — everything below needs the same instrumentation to prove out.

1. **Per-call quality record** (measure). Emit a per-call JSON summary at
   hangup: ListenStats-style audio metrics + NetworkSignals timeline (rtt,
   min_rtt, loss_rate, goodput, path_type direct/relay, path switches) +
   video freeze/rendition-switch events → telemetry + `Diag`. Foundation for
   every other item and for "are we improving".
   **Landed 2026-10-28 (the measure slice)**: `idfon_media::health::CallRecord`
   — a 500 ms NetworkSignals timeline (rtt, min_rtt, loss, goodput,
   direct/relay), selected-path switches, and a decode-side arrival fold
   (frames, startup, arrival jitter, max gap, stalls > 100 ms, missing
   frames, capture underruns) plus a video-seen flag. It accumulates across
   re-subscribes, folds at `media_live_stop(call)` (for the call health
   follows: the newest one; per-call health is a follow-up), is kept by
   call handle and read-and-clear as JSON via `media_health_call_report(call)`
   (or `media_health_last_report`, the call that stopped or closed last, never
   an earlier call's unread record), and both shells ship it to `Diag` ("call"
   event) at hangup. Since 2026-12-04 it also carries `tags`: `PQC` when
   the connection's key exchange was post-quantum, the received video codec
   (`HEVC`/`H.264`) on a video call, the received audio codec
   (`Liquid`/`Opus`), and `Stereo`; the health cards draw them as badges.
   Not built yet: the capture controls below and video
   freeze/rendition-switch events.
   **Capture controls** (required, not an afterthought): the record is
   switchable at three levels — a global on/off default, a per-identity
   override (per user/contact opt, the privacy-relevant axis), and an
   on-demand per-call switch for live diagnosis and validation (flip it on a
   running call, e.g. through `Diag`/IDFON-DIAG/1, read the growing record
   live, leave it on or off afterwards). The on-demand path is what makes
   field reports actionable without a rebuild. Default state and retention
   are policy decisions to settle with the user.
2. **Reproduce + diagnose the Wi-Fi→cellular breakage** (test then fix).
   Under link conditioning / real device transition, capture the quality
   record + iroh path events. Decide between (a) transport switchover,
   (b) MoQ/receive-buffer stall, (c) adaptation confusion. Fix the root cause
   once in the shared media plane. This is the top robustness item.
   **Diagnosed 2026-11-04, on real transitions** (two drives, WALM 2 HD over
   the radio-world station): verdict (a), and only partly. The transport does
   its job — the connection survives, relay→direct migration happens without a
   new session — but two failure modes remained on the *listen leg*:
   - **A dying path costs a teardown.** Wi-Fi off killed the subscription, not
     the interface: 6 s hole across watchdog + re-dial on a cold endpoint, later
     4.2 s, later 3.3 s as each layer improved. Recovery is a rebuild; the
     hole's floor is therefore "time to dial again", not "time to migrate".
   - **A live-but-blackholed path costs 2 s.** Cell handovers raise no
     NWPathMonitor event; frames just stop. iroh keeps the path and audio
     resumes on its own, but the app must decide how long to wait.
   **What the listen leg now does** (`crates/iroh-c-ffi/src/media.rs`):
   - the endpoint is kept for the whole subscription, not per attempt — a
     retry dials from a warm endpoint instead of bootstrapping one;
   - **every** failed attempt is transient and retried with backoff ≤ 1 s
     while the call is up (an earlier version gave up on dial/setup errors and
     left the leg silent, once for 4.5 min);
   - a watcher on `Connection::path_events()` ends the attempt immediately when
     the **selected** path closes (open candidates and the losing relay are
     ignored), so a real switch no longer waits for silence;
   - the silence window is path-aware: 500 ms right after an interface change
     or foreground kick, 2 s on a relay path, **4 s on a direct path** — a
     direct path going quiet is usually a cell handover that resumes by itself,
     and rebuilding on top of it costs another second. Trade: a genuinely dead
     direct path takes ~5 s instead of ~3 s unless its close event lands first.
   - the shell sees it: `media_live_state(call)` (idle/connecting/playing/
     reconnecting/failed) drives the call bar's status line; a far side
     in a declared pause (a silent talker) reads as playing,
     `media_live_summary(call)` says direct or relay, and `PathSwitch` records the
     selected path's local + remote address so a record tells Wi-Fi from
     cellular after the fact.
   Still open: live tickets carry no addresses (`iroh-live` serializes the
   endpoint id only), so every subscribe resolves the publisher through
   pkarr/DNS — that is what failed with "No addressing information available"
   while interfaces flapped (see the tracking issue), and it is why first dials
   can take 10–20 s. Fix: merge the contact's stored `endpoint-addr` into the
   subscribe by id.
   **DRED as blackhole fill — experiment knobs, off by default.** The encoder
   does not publish its DRED cover in the catalog, so a subscriber cannot tell
   a DRED stream from a PLC-only one; widening the window blind would turn
   every hole into that much PLC buzz. Both ends therefore take an explicit
   operator setting: `IDFON_DRED_MS` on the holder's Opus publish (80–1000 ms,
   affordable only above ~48 kbps — libopus drops DRED below that) and
   `-concealms <ms>` on the listening app (sets `IDFON_CONCEAL_MS`, the
   decoder's fill window, 120–1000 ms, default 120). Pair them to measure
   whether a 1 s DRED cover actually halves a 2 s cell-handover hole; neither
   changes behaviour unless set.
3. **Turn on Opus FEC + DTX for calls** (change, cheap). Two flags in
   `AudioOptions` at the call sites (idfon-live-media/src/lib.rs:554,
   iroh-c-ffi/src/media.rs:374). Verify loss resilience on an induced-loss
   harness (item 6). Expected: big robustness win for near-zero cost.
4. **Live-video rendition ladder** (change). Publish 2–3 renditions from the
   live capture path (downscale in Rust from the pushed RGBA — no camera
   changes needed) so `enable_adaptation` has rungs to pick; verify the
   720p→480p→360p degradation shows up under induced congestion.
5. **Audio ABR from NetworkSignals** (change, after 1–3). Drive the Opus
   bitrate with `delivery_bps`/`goodput_bps` headroom (clamp 8–64 kbps).
   Audio never breaks first.
   **Landed 2026-10-28**: `crates/iroh-c-ffi/src/abr.rs` drives the encoder's
   `BitrateControl` from `Session::send_bandwidth()` through the house rate
   policy (`moq_video::encode::rate`), clamped to 8–64 kbps per channel and
   never above configured — a caller who configured more (music via
   `media_audio_set_bitrate`) made that choice, so ABR stands down outside
   the band. The FEC-flip track rebuild re-attaches the same control
   (`media_audio_set_fec`).
   **Codec and channels change in place (2026-12-22).** `media_live_switch_audio`
   replaces what a live call's mic sends (LiquidCodec, Opus mono, Opus stereo
   for music) on the same broadcast: video, ticket, audience and mute stay, and
   nobody is invited again. The loss-protection mode goes with it, so a switch
   costs one gap, not two. A listener treats the replaced offer as a routine
   refresh (no "Reconnecting…", no backoff) and from then on follows the
   publisher's order, not the invite's codec. `media_live_set_audio_alternate`
   says whether a second codec rides along: on by default, off for music and
   for one voice quality throughout. The playback mixer's output is as wide as
   its widest member; it used to keep the first member's channel count, which
   folded stereo music to mono. Test `a_live_call_switches_its_audio_in_place`:
   the longest silence at the listener was 80-172 ms per switch.
6. **Loss/jitter/transition test harness** (test). Repeatable netem/link-
   conditioner profiles (clean, 1 % loss, bursty Wi-Fi, 300 kbps uplink,
   1 s blackhole = handover) run against the headless `ListenStats` path so
   every change here is regression-tested. Real-path counterpart: the
   talk-radio walk soak in `docs/live-radio.md` (netem is repeatable, walking
   is real — run both).
7. **Auto video-off policy** (change, after 4). Sustained audio degradation
   (stall rate / loss above thresholds) → drop the video track and tell the
   UI ("video paused to protect audio"); restore on sustained recovery.
8. **Adaptive jitter buffer** (change). PacedPlayback prebuffer target from
   recent arrival-jitter percentile (clamp ~30–150 ms) instead of fixed 50 ms.
   **Landed 2026-10-30**: `seam::ArrivalJitter` records each write's
   wall-clock spacing against its media spacing; that deviation sets the
   prebuffer target, recomputed per write and applied at the next (re)prebuffer
   and at the overflow trim.
   **Retuned 2026-11-04** (WALM 2 HD run: 16 arrival gaps >100 ms, max 353 ms,
   38 frames written into an empty sink, all heard as crackles): the target is
   now the **worst** deviation over ~10 s (p95 over 2.5 s cannot see a sparse
   burst), clamped **60–200 ms** (default 80 ms), with the overflow trim at
   400 ms, the decoder's `max_age` raised 50→250 ms (a later group used to be
   discarded on arrival, which no buffer can repair) and the sink trim cap
   raised 80→400 ms (it undid the buffer a burst had just earned).
   **Latency tune 2026-11-14**: the initial target is now **60 ms**, the tested
   floor. The startup decode gate shares this target instead of stacking a
   second hold; observed jitter still grows the target up to 200 ms.
9. **NWPathMonitor on ios/mac** (change). On interface change: announce it
   (quality record tag "transition"), proactively grow the jitter buffer and
   step video down one rung before the breakage hits.
   **Probe half + watchdog landed 2026-11-04** (both shells:
   `ios/Idfon/PathMonitor.swift`, `mac/Sources/Idfon/PathMonitor.swift`):
   every status/interface/expensive/constrained change goes to `Diag` and the
   pullable app log, and calls `media_live_path_changed()` so the subscribe
   watchdog drops from 2 s to 500 ms for a 15 s grace window. The Mac's
   `NSApplication.didBecomeActive` plays the foreground kick's role (no
   background suspension, but sleep/wake freezes the retry), and its call bar
   carries the same state/path line. The listen leg
   also reports `media_live_state(call)` (idle/connecting/playing/reconnecting/
   failed) for the call bar, and `media_live_reconnect()` lets a foreground
   return cut every call's retry backoff. Path-close events drive the rebuild and the
   watchdog is path-aware (see item 2's 2026-11-04 block). Pre-grow/pre-step
   stay open (profile layer).
10. **Media profile + policy layer** (change, per B2 — mostly wiring). Thin
    per-call profile state over the *existing* knobs (FFI setters,
    `Producer::set_bitrate`, `enable_adaptation`/`requested`);
    `IDFON-LIVE/1 action=update` for wire-visible fields; the B2.4 state
    machine. Items 3/4/7/8 then become profile fields + policy rules instead
    of separate features. Audio-side ABR (item 5) is the one knob with no
    existing driver — `set_bitrate` exists, the feedback loop does not.
11. **Demand model** (change, after 10). The app side declares the call mode
    (audio / video / watch / agent / stereo) as the profile's initial state and
    allowed degradation range; the policy state machine of B2.4 runs over it.
    `stereo-calls.md`'s stereo toggle is the first "form" input already in the
    UI.
12. **Continuous video rate for 1:1 calls** (change). The rung sets the
    picture size; the bitrate inside the rung follows the viewer's link in
    small steps, like FaceTime's single stream. A retune takes effect on the
    next frame with no keyframe; a rung switch starts with one, and on a
    500 kbps link that burst ran the audio dry 0.2–1.5 s after every climb.
    **Landed 2026-12-03**: `crates/iroh-c-ffi/src/video_rate.rs` drives the
    publisher's `set_video_bitrate` (our iroh-live fork) from the queue the
    call builds on the path (smoothed round trip minus the path's minimum)
    and from loss. A queue of 30 ms or more drops the rate 15%, and a queue
    of 100 ms or more drops it 40%. A clear path (under 10 ms) climbs 8%/s,
    or 2%/s near the rate the link last pushed back at. The rate never
    goes above twice what the encoding rung actually sends, so an idle rung
    opens near what the path has carried. With several viewers, every rung
    keeps its configured rate. Delivery estimates cannot steer it. On the
    loopback harness cwnd/rtt read 100 Mbps–1 Tbps; on real bottlenecks
    (item 15) it reads 2–8× the link. BBR3's estimate reads 1–2× the link
    when the link is the limit and only what was sent when the call is
    application-limited, so it cannot show spare room either. (An earlier
    note here said BBR3 read 100 Mbps on a 500 kbps link; that was a ×8
    unit error in the scratch sampler plus the loopback topology.)
    Measured with `scripts/video-pair.sh` (45 s runs; 2 baseline and 3 new
    runs per link). Audio starved per run, on average:

    | Link | Before | After |
    | --- | --- | --- |
    | direct | 0 ms | 0 ms |
    | `--cap 62500` | 606 ms | 488 ms |
    | `--cap 150000` | 565 ms | 213 ms |
    | `--cap 81250 --burst 400000` | 1694 ms | 630 ms |

    On the capped links the call climbed to the 720p rung and held it (the
    bursty link stepped down once). Before, it sat on the lowest rung, with
    a failed climb every 30 s. The bursty link is the
    weak spot: it shows no queue until its bucket runs dry, so the rate
    climbs unseen and then drops 40% at a time.
    **Correction (2026-12-03):** the table adds up both sides of the call,
    and two to three runs cannot rank policies. Per side, over more runs,
    `--cap 62500` is a wash (about 250 ms off, 257 ms on); `--cap 150000`
    (283 → 107 ms) and the bursty link (847 → 315 ms) still rest on 2–3
    runs each. Item 13's simulator puts per-call variance at 55–100% of the
    mean.
    **Since 2026-12-04** the queue comes from the viewer, with the round
    trip as the fallback (item 18).
13. **Model simulator** (tool, 2026-12-03). `crates/idfon-adapt` holds the
    controllers free of I/O: `video_rung` (SlideUp) and `video_rate`
    (RateControl), which iroh-c-ffi drives. Its `sim` feature runs the same
    controllers over a modelled call in simulated time: a token-bucket and
    drop-tail bottleneck, a transport that sends everything at once (on the
    loopback harness nothing below QUIC limits the send, so the congestion
    controller never holds media back), a VideoToolbox
    encoder that sends 72% of its target (60% after a retune, as read off
    the sent meter on the harness's synthetic camera; item 16 has real
    footage),
    the player's switch behaviour, and PacedPlayback behind the audio
    decoder. 64 calls of 45 s take about half a second:
    `cargo run -p idfon-adapt --features sim --example sim -- harness 64`
    (the harness links), `links 32` (real round trips and loss), `trace
    <link> <on|off> [seed]` (50 ms rows around each dropout).
    Calibrated against `scripts/video-pair.sh`, audio starved per side per
    45 s (sim over 16 seeds; harness over 2–5 runs):

    | Link | Rate | Sim | Harness |
    | --- | --- | --- | --- |
    | direct | either | 0 ms | 0 ms |
    | `--cap 62500` | off / on | 186 / 190 ms | ~250 / ~257 ms |
    | `--cap 150000` | off / on | 112 / 95 ms | ~283 / ~107 ms |
    | bursty | off / on | 559 / 333 ms | ~847 / ~315 ms |

    Rung shares match the harness. What it found:
    - **The harness can't rank policies by itself.** Over 64 seeds,
      `--cap 62500` with the rate off starves 174 ms per call on average,
      with a standard deviation of 127 ms and a range of 28–889 ms. That is
      why the harness runs disagreed.
    - **Lost audio waits 250 ms.** A call's audio decoder waits for a missing
      frame until the newest frame is 250 ms past it (`decode.delay.max` in
      media.rs; moq-mux's `Delay::max`), and only then rebuilds it from the
      next frame's redundancy. A retransmit comes about a round trip late,
      but playout holds only 60–200 ms. So on any path whose round trip is
      longer than the prebuffer, every lost audio packet runs playout dry.
      Each dry spell also ends SlideUp's climb, so video sinks with it.
      Giving the frame up 40 ms before playout would run dry
      (`DecodeWait::Target`) changes, over 32 seeds of 60 s with the rate
      off:

      | Link | Today (250 ms) | Target − 40 ms |
      | --- | --- | --- |
      | 20 Mbps, 40 ms, 0.5% loss | 77 ms, 6.5 dropouts; 52% on 720p high | 0 ms; 95% on high |
      | 5 Mbps relayed, 180 ms, 0.5% loss | 485 ms, 6.5 dropouts | 15 ms, 0.8 dropouts |
      | 8 Mbps, 90 ms, 2% loss | 289 ms, 10 dropouts; 20% on high | 25 ms, 1.5 dropouts; 89% on high |
      | 1.5 Mbps, 300 ms, 5% loss | 2225 ms, 24 dropouts | 114 ms, 6 dropouts |

      **The lab only half agreed (item 15).** Giving up inside the target
      helps where a retransmit cannot land within 250 ms, and doubled the
      dropouts where it can. Calls now give up early only on round trips
      above about 180 ms (`DecodeWait` in media.rs).
    - **A congestion window changes nothing on links the stream fits.** With
      two round trips of window, the queue stays under one round trip, so
      the window never binds. It acts only during overload.
    - **SlideUp never climbs on 500–800 kbps links once delivery is known:**
      its fit test asks for 1.25× the next rung. That is by design; the
      slide-down policy (next) covers those links.
14. **Slide-down, tried in the simulator** (2026-12-03; not in calls).
    `idfon-adapt/src/slide_down.rs` (`SlideDown`) is the 1:1 policy:
    - It starts on the top rung (720p) and leaves congestion to the
      publisher's rate.
    - It drops to the lowest rung only on severe trouble, three audio dry
      spells in 10 s, or 5 s of the stream arriving thinner than the lowest
      rung's rate.
    - It climbs back after 10 s clean with the lowest rung running full.
      Each failed climb doubles that hold, up to 60 s.

    `RateControl` takes a `Tuning` (the defaults are what calls run), so the
    simulator can vary it. `sim policies` and `sim tune` compare policies
    and tunings over the harness links and the real-RTT links, with the
    delivery estimate far above the link, as calls read it. Two new metrics:
    *frozen* is the sum of every gap between shown frames past 100 ms, and
    *sharp* is time on 720p at 300 kbps or more. Over 32 seeds, assuming
    item 13's audio fix in every arm:

    | Arm | Audio starved | Frozen | Sharp |
    | --- | --- | --- | --- |
    | Today (SlideUp, rate as merged) | 2283 ms/min | 2326 ms/min | 73% |
    | SlideDown, rate as merged | 2495 | 2052 | 79% |
    | SlideDown, tuned rate (below) | 1278 | 930 | 77% |
    | SlideUp, tuned rate | 1092 | 1090 | 69% |
    | SlideDown, tuned + latest RTT | 1025 | 780 | 73% |
    | SlideUp, tuned + latest RTT | 789 | 921 | 66% |

    "Tuned" means: start at 300 kbps, cut to at most 0.85× what the rung
    sent, act on a 20 ms queue, and allow cuts every 400 ms. What it found:
    - **The rate controller matters more than the rung policy.** With the
      rate as merged, SlideDown starves as much as SlideUp, because both
      climb into the queue. Today, SlideUp's fit test never blocks a climb:
      the estimate it reads is bogus. Tuning the rate cuts audio dropouts
      44–65% and freezes 55–65% under either policy.
    - **SlideDown against SlideUp, same tuning:** about 15% more audio
      starvation, 15% fewer freezes, and 8 points more sharp time. It also
      switches less. It is not a clear win; decide once the rate
      controller is fixed.
    - **A 15% cut leaves the queue it found.** The encoder sends about 60%
      of its target (70% on real footage, item 16). Measured from the target, a cut can leave the stream
      above the link, and a 100 ms queue then drains at a few tens of kbps.
      Cutting from what the rung sent helps; cutting from the
      acknowledged rate (GCC-style) did no better.
    - **The latest round trip finds a queue sooner** than the smoothed
      one, for 20% fewer dropouts again. noq keeps it, but `PathStats`
      leaves it out, so using it needs our noq fork and the iroh-live
      sampler.
    - **An absolute queue threshold fails on jittery links.** There the
      path's minimum round trip is a rare best case, so the round trip
      sits a steady 20–25 ms above it with nothing queued. A 20 ms
      threshold reads that as congestion; slow-3g fell from 259 to about
      90 kbps. A 30 ms threshold reacts late everywhere else. Scaling it by
      the round-trip variation did not help, because that variation was
      only 4–5 ms. The signal has to be the delay's trend, not its level,
      as GCC uses.
    - **Starting at 300 kbps** spares narrow links but takes about 25 s to
      reach 2 Mbps at 8%/s: about 30% less video over a 60 s direct call. A
      faster climb before the first push-back (25%/s) gives that back but
      costs narrow links their audio again.
    - **A WebRTC-style pacer** (video at 2.5× its target, audio unpaced)
      smooths single large frames. It helps SlideUp on 1.2 Mbps (227 → 16
      ms/min), but it does not stop a rate that is too high.

    Next: a delay-trend signal for `RateControl`, designed and checked in
    the simulator, then the harness and patchbay; then the rung policy.
15. **Patchbay lab** (tool, 2026-12-03). `scripts/patchbay/video-call.sh`
    runs the real call (`examples/video_pair.rs`, OpenH264) in a Linux VM,
    between two shaped uplinks, with our own relay inside the lab. What it
    settled:
    - **Delivery estimates.** BBR3's estimate reads 1–2× the link where the
      link is the limit, and about what was sent where the call is
      application-limited (0.09–0.98× of fat links). The "1.1 Gbps on a
      500 kbps link" was a ×8 unit error plus the loopback harness, which
      has no 500 kbps link to measure. The estimate calls use (cwnd over
      the round trip) reads 2–8× the link. Neither shows spare room. Swapping
      in BBR's estimate would block SlideUp's climbs on fast links (the fit
      test asks for 1.25× the next rung of an estimate that only follows
      what was sent) and could mark an audio-only call constrained
      (< 64 kbps). Not changed; the iroh-live branch that did it
      (`fix/bbr-estimate`, 21909e51) is dropped.
    - **The smoothed round trip lags the queue.** Playout ran dry while
      srtt − min was still under 1 ms (p50). The path's srtt trails the
      real queue by 150–270 ms, the session srtt (sampled every 200 ms) by
      250–535 ms; deeper buffers and the relay add more. So the "dropouts
      with no visible queue" had a queue (80+ ms) that srtt had not shown
      yet. The rate controller needs a faster signal (item 14).
    - **OpenH264 keyframes barely shrink with the target:** 1.6–3.2 KB on
      low, 15.5 KB on medium even at 170 kbps, 20–25 KB at 400–750 kbps,
      20–31 KB on high. After a retune it sends about 1.0× its target. A
      climb to medium puts 20 KB on the wire at once, 390 ms of a 500 kbps
      link against a ~100 ms buffer, so climbs fail there (96–98% of the
      call on low at 500 kbps). Item 13's VideoToolbox figures (60% of target,
      small keyframes) came from the macOS harness's synthetic camera; item
      16 checks them on real footage.
    - **netem's jitter reorders packets,** and QUIC declares 2–9× the loss
      the link made; the rate then sits at its 100 kbps floor. The
      `--jitter-ms 0` cells are the better model of those links.
    - **Relay-only calls on lossy links** get 0.5–2.1 s gaps: the relay
      leg is TCP, so one loss holds everything behind it.
    - **Wi-Fi to LTE in mid-speech** leaves the audio dry 0.47–0.64 s. The
      old path closes 306–434 ms after the switch, the relay path takes
      over, and the new direct path 684–719 ms after it. A switch inside a
      pause hides the outage. A pause declared just before the switch may
      go out on the dead path (inferred from send counts), and the receiver
      then counts the silence as starvation (confirmed and fixed: item 20).
    - **Both sides NATed (`--nat`) never went direct** (12 calls) until
      the lab relay served QUIC address discovery: its `--dev` mode serves
      plain HTTP, and idfon-core skips address discovery for `http://`
      relays, so neither side learned its public address. With `--tls`
      (HTTPS and address discovery on a lab CA, trusted through
      `IDFON_RELAY_CA_FILE`; `--nat` now implies it) both sides are direct
      by the first 0.5 s sample, and back on a direct path within 0.5 s of
      a Wi-Fi to LTE switch. **A relay cap does not slow the punch**
      (2026-12-04, `--relay-cap`): fresh calls and handovers punched as
      fast with our live cap (128 KiB/s, 2 MiB burst) and with 64 KiB/s
      and a 3 KB burst as with none, since the punch finishes before video
      queues behind it. The cap binds only on calls that never go direct.
    - **Until 2026-12-04 each lab call held two connections.** Both
      sides subscribed at once, so both dialed, and each connection ran its
      own handshake, hole-punch probes and answers (the answers padded to
      1200 B) and MTU probes:
      about 50 KB from each side before its first media packet on a 500
      kbps link, 0.8 s of it. On phones the second side subscribes over the
      session the first one dialed, 0.17–0.54 s after admitting it (four
      calls, 2026-12-03), so the lab doubled what a call starts with.
      `video_pair`'s `b` now subscribes 300 ms after `a` dials. A/Bs run
      before then compared arms under the same doubled setup, so their
      rankings stand, but their start costs (items 17–19, lab and macOS
      harness alike: both run `video_pair`) are overstated. Item 20
      measured 15 s into calls and is unaffected.
    - **A phone offers 12–13 addresses to hole-punch; a lab side offers
      one** (2026-12-04; `--extra-addrs N` gives each side N more IPv4
      addresses, on a dummy interface, that nothing routes to). noq probes
      every address the peer offers: a 35 B PATH_CHALLENGE (77 B on the
      wire) at 0, 33, 66, 133, 266 ms…, up to 9 times over 4 s (base
      `initial_rtt`/10). The probes bypass congestion control, and a round
      runs until each address answers or runs out of tries. With 10 dead
      extras, each side sent about 50 more packets (about 4 KB) in its
      first 0.3 s, while the direct path was being validated. One
      connection per call, 4 calls × 2 sides per arm:

      | Cell | First audio, median (max) | Starved 0–6 s | Direct path selected |
      | --- | --- | --- | --- |
      | 500 kbps | 371 (588) → 534 (833) ms | 1 → 52 ms | 348–374 → 438–524 ms |
      | 500 kbps, 300 ms buffer | 378 (587) → 710 (1084) | 90 → 171 | 311–349 → 415–464 |
      | 1.2 Mbps | 291 (469) → 290 (465) | 4 → 3 | 322–330 → 322–327 |
      | Wi-Fi | 170 (334) → 174 (338) | 0 → 0 | |

      On 500 kbps, every call with extras started later, on both sides. In
      a traced call, `b`'s 40 ms queue filled up and dropped the reply that
      validates the direct path. noq resent the challenge only after 1 s,
      so the call stayed on the relay until 1.3 s. In two of the four
      deep-buffer calls with extras, `a`'s handshake took 264 and 302 ms
      (about 90 ms in the other 30 calls; cause not traced). `b`'s 300 ms
      stagger then came first, so `b` dialed too and the call held two
      connections. Those two calls hold the 1084 ms maximum and most of
      the starvation rise. Starvation at about 4.9 s and 20.8 s, in both
      arms, comes from OpenH264's periodic keyframes.

      We did not change noq. A fix there (time the early retries to the
      RTT, or stop probing a round's other addresses after the first
      answer) would cost every call: slower punches, or fewer second
      direct paths. Only uplinks at 500 kbps or below would gain. Use
      `--extra-addrs 10` to measure call start on thin cells.
    - **Open:** a 22 s call start after two 8 s dial timeouts (slow-3g;
      netem's burst loss counts packets, so at handshake rates one burst
      can span seconds). The 4–15 fps on high after the switch was the
      lab's own jitter (item 20). The relayed call whose redial hung 39 s
      is fixed (below).

    `sim patchbay` mirrors the `--jitter-ms 0` cells: OpenH264 sizes with a
    keyframe floor per rung, the delivery estimate at 3× the link, and
    netem's Gilbert-Elliott burst loss. Audio starved per side per 50 s
    call, rate on, 250 ms decoder wait (sim: 16 seeds; lab: 2 runs × 2
    sides), with time on low / medium / high:

    | Cell | Sim | Lab |
    | --- | --- | --- |
    | 500 kbps, 40 ms | 342 ms, 3.4×; 98/1/0% | 200 ms, 3.5×; 96/4/0% |
    | 500 kbps, 400 ms buffer | 661 ms, 2.4×; 92/6/0% | 730 ms, 3.3×; 98/2/0% |
    | 1.2 Mbps, 60 ms | 161 ms, 5.3×; 25/58/16% | 110 ms, 5×; 45/54/1% |
    | 1.2 Mbps, 400 ms buffer | 485 ms, 9.4×; 7/21/72% | 76 ms, 1×; 99/1/0% |
    | weak-4g (8 Mbps, 90 ms, 2%) | 385 ms, 5.5×; 21/33/46% | 172 ms, 4×; 36/27/37% |
    | slow-3g (3 Mbps, 200 ms, 3%) | 838 ms, 5.8×; 39/48/11% | 1199 ms, 8×; 85/15/0% |
    | cellular (1.5 Mbps, 300 ms, 5%) | 968 ms, 8.6×; 89/7/2% | 2536 ms, 10.5×; 96/4/0% |

    The capped cells match. The lossy ones starve 1.4–2.6× more in the
    lab, in longer spells (about 240 ms against 110 ms), and climb less.
    Likely causes the model leaves out: lost acknowledgements on the lossy
    reverse path, and BBR3 cutting its window after loss. On 1.2 Mbps with
    a 400 ms buffer the lab's first climb arrived 153 ms late, just past
    SlideUp's limit, and the doubled hold kept it on low; the sim's climbs
    land in time. A two-round-trip window (`window:2`) removes most capped-
    link starvation (6 ms at 500 kbps), so the lab's BBR does not hold
    bursts back that much; the lab fits the unlimited model.

    **The audio decoder's wait, checked on the real code** (2026-12-03;
    `--jitter-ms 0`, audio dry per side per 50 s call):
    - Giving up 40 ms inside playout's target on every path, as item 13's
      simulator suggested, halved the dry time at 300 ms
      (congested-cellular) but doubled it at 90 ms (weak-4g: 119 to 295 ms
      per side over 6 sides). Logging showed why: with the 250 ms wait, each
      loss held the packets behind it back until the retransmit came. Those
      late arrivals kept playout's target near its 200 ms ceiling, deep
      enough for the link's ~200 ms outages (a long loss burst takes every
      packet). Giving up early removed them, so the target decayed to
      60–100 ms between outages and the next one ran playout dry. The
      simulator misses this, probably because it detects losses after a
      burst too soon. In QUIC, a run that loses everything is found only by
      a probe timeout.
    - So the decoder now waits the full 250 ms while a retransmit can land
      in it (about 1.125 × RTT + 25 ms, plus 20 ms slack; round trips up to
      ~180 ms), and gives up inside the target beyond that, with 30 ms of
      hysteresis. Pooled over all runs where it applied: congested-cellular
      2553 → 1903 ms (−25%, 10 sides each), slow-3g 775 → 832 ms (+7%, 12
      sides; within noise). Shorter round trips are unchanged. Two arms
      running identical code differed by 12%, so treat smaller gaps as
      noise.

    **A call could stay silent until hangup** (fixed, idfon-core #78). On a
    lossy relayed link, a dial handed back a session whose close had been
    lost; the subscribe then waited for an announce that never came, and
    nothing redialed. One baseline call in three never played audio. Setup
    now gets 8 s, then retries like a stall.
16. **Encoders on real footage** (2026-12-04). Items 13–15 measured the
    encoders on synthetic pictures. A bench fed VideoToolbox (M4) and
    OpenH264 Xiph's 720p talking head (`Johnny`, turned to portrait; as
    shot, and with a hand-held sway added): each rung at its configured
    rate, steps from 2 Mbps down to 250 kbps and back, and an 8%/s climb
    from 300 kbps.
    - **VideoToolbox sends 0.68–0.70 of its target** on every rung, in both
      codecs, at every rate from 200 kbps to 2 Mbps, before and after a
      retune. moq-video's backend notes it aims about 30% under its
      `DataRateLimits`; the content does not change that.
    - **A retune lands within the second**, up or down. The harness's "0.6
      after a retune" (item 13) was the 2 s sent meter lagging a climbing
      target.
    - **Keyframes hold about five frames of the target** (the backend's
      5-frame limit window), every 2 s. HEVC: 4.5–6 KB on low, 14–15 KB on
      medium (about 8× a delta frame), 27 KB on high (5×). H.264: 4.5–7,
      17–20 and 36–42 KB (9–11×). The first after a step down can run 50%
      over. The harness's gradient made 1–7 KB keyframes, 1–2× a delta
      frame.
    - **OpenH264 sends 1.0× its target** on real footage too, with keyframes
      of 4.2, 15.4 and 34.5 KB, so item 15's lab figures stand.

    **Real keyframes did not hurt the harness's audio.** `scripts/video-
    pair.sh --content <file>` plays the clip into the real call. Audio
    starved per side per 45 s, the clip against the gradient, interleaved:
    `--cap 62500` 321 against 854 ms (6 sides each), `--cap 150000` 563
    against 582 ms (6), and `--cap 62500 --burst 3000`, so the relay's
    bucket cannot swallow a keyframe, 154 against 227 ms (8). Playout
    depth was the same (p50 89–122 ms against 91–143). The clip gave
    slightly more frequent short dropouts at the default burst (33 against
    23 over 6 sides), shorter ones.

    **The simulator does not agree.** With these sizes
    (`EncoderModel::videotoolbox`, `enc:vt`) it starves the harness links
    2–3× more (cap500 190 → 402 ms, cap1200 95 → 275 ms), and most of that
    comes from the retuned rung sending 0.7 rather than 0.6 of its target,
    not from the keyframes (at the old keyframe ratio, cap500 is already
    334 ms). So the simulator is pessimistic somewhere, and its harness
    calibration leaned on the low 0.6. On the realistic links it also
    starves a 500 kbps link on the lowest rung (258 ms per 60 s call
    against 8), in 12–30 ms spells every 4 s, about 140 ms into a talk
    spurt, just after playout has prebuffered; starting the spurts at a
    random point did not remove them. `videotoolbox()` stays out of every
    default until the simulator matches the harness with it.

    Pacing video at 1.5× its target cleared those simulated keyframe cells,
    but the simulator overstates them, so pacing goes to the lab, with a
    delay-trend signal for `RateControl`, rather than being designed here.

17. **Two-way calls: one side's video floors** (2026-12-04). The harness
    with LiquidCodec (`--audio liquid`: a stand-in with its packet size,
    80 ms framing and 120 ms playout floor) against Opus, real footage,
    `--cap 62500 --burst 3000`, 4 calls each:
    - **Liquid starved 52 ms over 8 sides, Opus 1,532 ms** (about 190 ms
      per side per 45 s). Arrival gaps were the same; Liquid's deeper
      playout (p50 210–230 ms against 80–110) absorbs them, at about
      0.1 s more delay.
    - **In every call, with either codec, one side's video went to the
      100 kbps floor** while the other climbed to 400–540 kbps on the same
      500 kbps link. The floored side read a 40–60 ms queue, the climbing
      side 6–28 ms, at the same moments. On Liquid calls the climber
      reached the high rung, and the floored side's view of it fell to
      11–15 fps.

    Traced (noq logging each packet sent and received, both sides on one
    clock), the queue is real and sits in the **climbing** side's uplink:
    its packets waited 35–75 ms (p50) and up to 140 ms, while the floored
    side's waited under 1 ms. Two faults put each side's reading in the
    wrong place:
    - **The relay delivers in 100 ms batches.** iroh-relay's rate limit
      refills its bucket every 100 ms (`Bucket`, refill period 100 ms), so
      a saturated client's packets reach the peer in batches of one
      period's bytes. The peer acks each batch at once, and QUIC takes one
      round-trip sample per ack, from the largest packet acked: the newest
      in the batch, which waited least. So the climber's samples (one per
      100 ms) read 0.3–67 ms where its packets waited up to 140, its
      smoothed round trip stayed under the 30 ms overuse line, and it kept
      climbing. Our relay limits this way in open mode (1 Mbit/s each,
      `pnpm edge open`), so relayed calls over that rate do the same.
    - **A round trip carries the other side's uplink queue.** The floored
      side's packets go out on an idle uplink, but the acks for them ride
      back on the climber's queued uplink. Its round trip reads the
      climber's whole queue, and it backs off for traffic that is not
      its own. This one holds on any link, relay or direct: in a two-way
      call each side's round trip includes the other's uplink.

    A round-trip queue signal cannot tell the two directions apart. The
    next `RateControl` reads the forward path alone: the receiver measures
    how late each frame arrives against the sender's timestamp (a trend,
    so clock offset cancels) and reports it back, and the sender acts on
    the queue its own stream builds. The 11–15 fps on high matches the
    climber's standing queue (frames arriving 35–140 ms late in 100 ms
    batches); to be checked once the climber sees its queue.
18. **The viewer's forward delay steers the rate** (2026-12-04). Item 17's
    fix. Each end measures every video frame it receives from a peer:
    arrival less the sender's timestamp, less the smallest such value in
    the last 30 s, so the clock offset cancels
    (`crates/idfon-adapt/src/forward_delay.rs`). The smallest of those waits
    over 500 ms is the standing queue on the path from that peer. Each end
    publishes, five times a second, one entry per sender on a latest-value
    track `rx` in its call broadcast; the sender reads its own entry and
    `RateControl` acts on it in place of srtt − min_rtt
    (`crates/iroh-c-ffi/src/forward.rs`). The round trip stays as the
    fallback: a report older than 1 s, a peer without the track, a video
    pause.

    Two readings misled the first build, both found in the lab on cap1200
    (no network queue) and both holding the rate at the 100 kbps floor:
    - **Decoded audio frames are late.** They read 300–390 ms where video
      frames on the same path read 5–10 ms: the audio decoder holds later
      frames while it waits for a missing one, and its playout delay moves.
      Only video frames are measured.
    - **Keyframes are not a queue.** A median over 200 ms read OpenH264's
      keyframes (15–25 KB every 2 s; 130 ms to send at 1.2 Mbps) as a
      queue each time, and backing off does not shrink them. A standing
      queue delays every frame; a keyframe delays the few behind it, so the
      smallest wait over 500 ms tells them apart.

    A third came from a phone call (2026-12-15): **a new capture source is
    not a queue.** The sender's timestamps are capture times, and the camera
    stamps a frame about 58 ms earlier against its push than the screen
    does. The pts mapping was set once per call, so back on the camera after
    a screen share every frame read 58 ms over the screen's baseline; the
    sender cut video 520k → 100k, and the viewer dropped to the low rung,
    until the 30 s baseline let go. Now `media_video_push_frame` takes a
    `source` (the apps give a new one per capture session) and
    `VideoPtsClock` maps each source on its own, at its fastest push:
    capture spacing stays, and every source sits the same way against the
    push.

    A fourth, found in a code audit (2026-12-20): **a new path is not a
    queue.** The baseline was the fastest delivery of the last 30 s on any
    path, so after a direct-to-relay handover the relay's detour read as
    standing queue until it let go, and the sender cut its video toward the
    floor. Now each frame names the path it came over (the player's path
    generation, which counts changes of the serving link and of its
    selected path) and a new path starts the baseline over, as
    `RateControl` does with its own path counter. A fresh baseline starts
    at whatever the new path delivers, queue included, and a path that
    flaps on a congested link would restart it at the congested delivery
    every time, reading "no queue". So for 3 s and 30 frames after a path
    change the viewer's report says it is settling, and the sender holds
    its rate: no climb, no queue drop, only a loss drop (the record counts
    `held_settling`).

    Lab A/B (`scripts/patchbay/video-call.sh`, real footage, arms
    interleaved; audio starved per side per 45 s, mean, and the mean video
    target over the last 30 s):

    | Link (audio) | Sides | Starved, round trip → viewer | Target |
    | --- | --- | --- | --- |
    | cap500-rtt40 (Opus) | 4 | 306 → 126 ms | 334 → 352k |
    | cap500-rtt40 (Liquid) | 4 | 170 → 62 ms | 298 → 372k |
    | cap500-rtt40 relayed (Opus) | 4 | 388 → 365 ms | 184 → 288k |
    | cap500-rtt40 relayed (Liquid) | 4 | 194 → 106 ms | 306 → 372k |
    | cap1200-rtt60 (Opus) | 8 | 139 → 81 ms | 732 → 622k |
    | cap500, 300 ms buffer (Opus) | 6 | 460 → 395 ms | 263 → 333k |
    | cap500, 300 ms buffer (Liquid) | 6 | 344 → 117 ms | 289 → 304k |
    | weak-4g (Opus) | 16 | 203 → 259 ms | 820 → 465k |
    | weak-4g (Liquid) | 8 | 202 → 243 ms | 791 → 678k |
    | congested-cellular (Opus) | 8 | 1718 → 1882 ms | 254 → 178k |

    - **Capped links gain**: less starvation on every cap500 and cap1200
      cell, at a similar or higher target. That includes a 300 ms tbf
      buffer, which queues rather than drops like a bloated cellular
      uplink.
    - **Loss-dominated links are even.** weak-4g is an 8 Mbit link with 2%
      burst loss, so its dropouts come from loss, not from the video rate.
      Its per-side spread (17–638 ms) dwarfs the gap: the first eight Opus
      sides each read 186 → 283 ms (medians), the next eight 249 → 219.
      The viewer signal climbs less there. A third arm, the same build
      reading the round trip, also climbed less (539k against 749k over
      the same four rounds, the ranges overlapping), so the signal is not
      clearly the cause, and frame rates matched (28.1 against 28.5 fps).
    - **The harness's relay cap** (`--cap 62500 --burst 3000`, against
      item 17's runs): one side no longer floors (both sides 240–414k,
      where one sat at 100–135k), but audio starved more: Opus 192 → 321
      ms per side, Liquid 6 → 44. The floored side used to leave its
      uplink nearly idle; now both uplinks carry video, and each takes the
      same damage the climber's did (166–461 ms against 197–386). That
      link is the relay's limiter: a 3 KB burst that queues every
      keyframe behind it, harsher than our relay (128 KiB/s with a 2 MiB
      burst). Most calls go direct, so the lab's direct links rank the
      change; keyframes on a capped relay are the next item.
19. **SlideDown for 1:1 calls, on the publisher's rate** (2026-12-04). The
    first picture decides it: in the lab, 30 of 32 SlideUp starts opened
    the lowest rung, because a call starts on the relay and punches through
    about 0.5 s later, and SlideUp starts low on a relay path. In a call's
    first 5 s SlideUp showed 720p 0–49% of the time, SlideDown 80–100%.
    With continuous rate the rung mostly sets the picture size (medium and
    high are both 720p), so the rung should follow the rate, and what still
    costs is each switch (a keyframe) and the seconds before anything is
    measured. What the lab found on the way:
    - **OpenH264 sent a new rung's first keyframe at the rung's configured
      rate** (2 Mbps on high), because a rate set before the first frame
      waited for it. Fixed in our moq fork (47e405cf5): the first frame is
      coded once to build the encoder, dropped, and coded again at the
      rate (1.1 KB instead of 6.0 KB at an eighth of the rate). Opening the
      encoder at the rate instead declares a lower level in the SPS, which
      moves the rendition to a new track. VideoToolbox already honored it.
    - **SlideDown's rules on what arrives looped on a 500 kbps link.** It
      climbed back when 120 kbps arrived on the lowest rung and dropped
      when under 240 kbps arrived on top: the lines overlap, and the
      climb's keyframe knocked the rate to 105–160 kbps, so every climb
      ended in a "thin" drop 10 s later. An encoder sends under its target
      (VideoToolbox about 70%) and the lowest rung caps what arrives, so
      no line on what arrives can work. Now each end puts the rate it
      sends at on the call's report track (`sending_bps`,
      `crate::forward`), and SlideDown drops when that rate stays under the
      lowest rung's for 5 s and climbs back when it clears it by 25% for
      3 s. On the lowest rung the rate is held to twice what that rung
      sends, so 1.4× is the most it can show there.
    - **The lab overstates the top rung's keyframes at low rates.** OpenH264
      keeps 720p keyframes at 20–31 KB at 300–400 kbps; VideoToolbox holds
      a keyframe to about five frames of the target (item 16). On a 500 kbps
      link with a 40 ms buffer that is the difference between a dropout and
      none, so keyframe tuning from the lab needs a VideoToolbox check.
    - **A call starts where the last one settled** with that contact on that
      kind of network: the rung their video held 10 s, and a fifth under the
      rate ours went out at over the last minute, less its last 5 s
      (`media_video_settled_start`, `media_video_set_start`; the apps keep
      it opaque for up to 30 days). It carries its logic version
      (`START_VERSION` in `iroh-c-ffi/src/video.rs`, bumped whenever what a
      start means changes); core ignores a start without it or with another,
      so the call starts fresh and its own settled start replaces it. A first call starts at 450 kbps
      (`video_rate::FIRST_START_BPS`), not the medium rung's 700: SlideDown
      opens 720p at that rate, and 700 flooded a 500 kbps link's first
      seconds. At the 8%/s climb a fast link reaches 700 kbps in about 6 s.
      Since 2026-12-13 a 1:1 call always opens 720p, at 450 kbps to 1 Mbps,
      whatever the last one kept (item 27).

    Results (two connections per call, so the start costs are overstated:
    item 15). Lab (direct links, OpenH264, camera footage): audio starved
    per side, SlideUp → SlideDown with a 700 kbps start → with 450, and the
    share of the first 5 s on 720p. SlideUp and the 700 start were
    interleaved in one run, the 700 and 450 starts in another; sides pooled:

    | Link (audio) | Sides | Starved, ms | 720p, first 5 s |
    | --- | --- | --- | --- |
    | wifi (Opus) | 6/10/6 | 7 → 13 → 8 | 11 → 100 → 100% |
    | cap1200-rtt60 (Opus) | 6/10/6 | 38 → 102 → 59 | 34 → 100 → 100% |
    | weak-4g (Opus) | 6/10/6 | 257 → 224 → 312 | 24 → 100 → 100% |
    | cap500-rtt40 (Opus) | 6/10/6 | 258 → 555 → 481 | 0 → 85 → 100% |
    | cap500-rtt40 (Liquid) | 6/10/6 | 88 → 229 → 88 | 5 → 92 → 100% |
    | cap500, 300 ms buffer (Opus) | 6/10/6 | 535 → 636 → 568 | 10 → 74 → 95% |
    | cap500, 300 ms buffer (Liquid) | 6/10/6 | 12 → 490 → 274 | 22 → 86 → 96% |

    VideoToolbox, on the Mac harness's relay cap (`--burst 3000`), same
    order; the 450 start ran later, with the 700 start repeated beside it:

    | Link (audio) | Sides | Starved, ms | 720p, first 5 s |
    | --- | --- | --- | --- |
    | 500 kbps (Opus) | 8/14/6 | 388 → 566 → 219 | 22 → 80 → 92% |
    | 500 kbps (Liquid) | 8/14/6 | 60 → 242 → 118 | 36 → 69 → 92% |
    | 1.2 Mbps (Opus) | 8/12/4 | 345 → 298 → 136 | 22 → 97 → 100% |
    | 1.2 Mbps (Liquid) | 8/12/4 | 32 → 103 → 103 | 37 → 100 → 100% |

    - **The 700 kbps start cost most of SlideDown's audio.** On 500 kbps
      links, nearly all its extra starvation with Liquid in the lab, and
      with both codecs on VideoToolbox, fell in a call's first 8 s (192 and
      442 ms per side in the lab, 176 and 320 on VideoToolbox, against
      SlideUp's 2–81). The 450 start took that to 35–62 ms on
      VideoToolbox. weak-4g reads worse with it, but its dropouts are the
      link's 200 ms outages 20–40 s into the call, after both starts have
      met.
    - **What is left in the lab is OpenH264's 720p keyframe.** On cap500
      Opus, SlideDown at about 300 kbps drops on audio dry spells every
      few seconds where SlideUp, capped at 200 kbps on the lowest rung,
      has none after the start: a 20–31 KB keyframe is 0.3–0.5 s of a
      500 kbps link. VideoToolbox's run of the same link shows no such
      cost (switch and later dropouts 64 and 89 ms per side against
      SlideUp's 119 and 210).
    - **A repeat call starts lower still**: on a link that settled at 300
      kbps, at 240.

    Group calls keep SlideUp: with several viewers every rung keeps its
    configured rate.

20. **Handovers: a dead path's packets go out again at once** (2026-12-04).
    Lab, Wi-Fi to LTE on side `a` 15 s into the call (`--switch-at 15
    --tls`), 4 calls per arm and codec, interleaved; audio starved per side
    from 0.5 s before the switch to 3 s after:

    | Audio | Sides | Starved, before → after | Longest |
    | --- | --- | --- | --- |
    | Opus | 8 | 1322 → 396 ms | 1998 → 420 ms |
    | Liquid | 8 | 402 → 286 ms | 517 → 308 ms |

    - **What held the audio.** The switch kills `a`'s Wi-Fi path. noq
      abandons it about 0.3 s later (`UnusableAfterNetworkChange`), the
      peer about 0.45 s. It declared the packets still in flight there lost
      only when it discarded the path, 3 PTO after the peer's PATH_ABANDON
      came back: 0.35 s after the abandon in most calls, 1.8 s in one
      traced call. Their stream data waited until then. When the talker's
      pause marker was among them (declared 0.2 s after the switch, before
      the abandon), the listener heard no pause and counted the silence up
      to the next talk spurt as starvation: the ~1.9 s spells on 5 of 8
      Opus sides. Each counts toward SlideDown's audio-dry drop and deepens
      playout.
    - **Fix, in our noq fork (5d4a68b).** A path's in-flight packets are
      declared lost when it is abandoned, by us or by the peer, so their
      frames go out on the open paths at once; a packet that did arrive
      costs a duplicate. noq-proto tests
      `network_change_resends_in_flight_data_on_abandon` and
      `remote_abandon_resends_in_flight_data`.
    - **Then most of what was left (~0.3 s) was netwatch's debounce.**
      Every network message moved its 250 ms wait later. In the lab
      replug, the old addresses went at 3 ms and the new address and
      default route came at 62–72 ms, so iroh heard of the change at 312
      ms. Our netwatch fork (donpark/net-tools `idfon-0.20`, on 0.20.3)
      also reads the interfaces 100 ms after a burst's first message, and
      publishes only a changed state. Same calls, 4 per arm and codec:

      | | iroh hears (`a`) | Direct again | Starved −0.5…3 s, per side | Longest |
      | --- | --- | --- | --- | --- |
      | Opus | 312 → 105 ms | 362 → 162 ms | 387 → 180 ms | 422 → 200 ms |
      | Liquid | 312 → 104 | 372 → 158 | 269 → 56 | 305 → 110 |

      Every call still saw one network change: the trailing read changed
      nothing. A burst longer than 100 ms (joining Wi-Fi, cellular waking
      up) shows iroh a partial state first, so it rebinds, checks the
      relay and probes twice. The lab does not cover that. On a phone,
      Wi-Fi usually fades for seconds before the interface goes, so this
      cuts only the last step.
    - **The 4–15 fps after a switch was the lab.** The runner's `lte`
      condition kept netem's 10 ms jitter under `--jitter-ms 0`. netem
      reorders packets, QUIC called 15–29% of them lost on a 40 Mbit link
      with 0.3% loss, the rate sank to 146–343 kbps and SlideDown dropped
      to the lowest rung at 15–25 fps. With `--jitter-ms` applied after the
      switch too (the runner now does), loss stays at 0–3%, the rate at
      650–790 kbps, and the video at 27–30 fps on 720p (4 calls; audio
      starved 269 ms per side with Liquid, 196 with Opus). A path that
      really reorders would fool the rate's loss rule the same way.

21. **Loss counted once, on the call's path** (2026-12-04). A real call
    between two phones on one home Wi-Fi: one side's face broke up on the
    other's screen when it moved. That video was 720p at 184–500 kbps all
    call.
    - **Why so low.** The rate dropped 15% each time it read a loss rate of
      10% or more, and it read the link sampler's 2 s window every 200 ms
      tick, so one Wi-Fi burst of under half a second dropped it three
      times, 450 to 276 kbps (39%), twice in the call, while the viewer
      saw no queue. Each drop also marked the rate the link "pushed back"
      at, so the climb after it ran at the 2%/s near that mark: 184 to
      241 kbps in 12 s. The loss itself was read on the whole connection,
      with PLPMTUD probes (lost by design) and packets QUIC declared lost
      and then saw acked.
    - **The rule now** (WebRTC's): loss is counted over 2 s spans that do
      not overlap, at least 20 packets each, so each lost packet counts
      once. A span that lost 10% or more drops the rate by half the share
      lost (20% lost: 10% drop). A drop on loss alone marks no push-back,
      so the climb after it runs at the full 8%/s. The counts come from the
      selected path, less its MTU probes and less its spurious losses (our
      noq fork counts them: `PathStats::spurious_lost_packets`, 8095857f),
      and a new path starts a new span. Not an EWMA: an average over
      overlapping time still counts one burst on several ticks. Spans of 1 s
      crossed 10% half again as often as the old 2 s window on weak-4g.
    - **The lab's burst loss was not a fade.** netem's bursty loss is
      counted in packets. A QUIC sender that hears nothing sends a probe or
      two per probe timeout, each twice the last, so a run of lost packets
      lasts as long as the sender takes to send that many. With the
      `wifi` preset and bursts of 50 (the first try at modelling the call),
      a burst held a side's audio back 3–38 s, and the video stopped for
      the rest of the call on 24 of 40 sides, with either rule; with
      slow-3g's runs of 10, a burst at the handshake kept one call's video
      from ever starting (every 8 s dial timed out). It also explains how noisy
      audio was on those cells (weak-4g starvation 17–638 ms per side,
      item 15): a side sending fewer packets waits longer for each burst
      to end, so the comparison measures the model as much as the build.
      The runner's `<cell>-fades` conditions instead cut all of a side's
      packets for 150–450 ms every 4–12 s (`tc qdisc change` on the netem
      root), with no netem loss or jitter, and `--fade-seed N` gives two
      builds the same fades.
    - **Results.** Paired calls (same cell, fade seed and side; arms
      alternating), main 00e7a27 against this change, 16 sides per cell:

      | Cell | Audio starved, per side | Video rate | fps | Loss drops |
      | --- | --- | --- | --- | --- |
      | wifi-fades | 728 → 768 ms | 503 → 613 kbps | 26.1 → 26.6 | 9.6 → 1.8 |
      | slow-3g-fades | 972 → 983 | 369 → 822 | 25.8 → 28.2 | 12.2 → 3.3 |
      | weak-4g-fades | 764 → 807 | 353 → 966 | 25.8 → 28.5 | 13.2 → 3.6 |
      | All 48 | 821 → 853 (+31, 95% CI −13 to +76) | 408 → 800 | 25.9 → 27.8 | 11.7 → 2.9 |

      The audio cost of a fade is the fade: starvation began ~250 ms into
      it (the 220 ms buffer) and ended ~230 ms after it, the same in both
      builds, and did not grow with the video rate at the fade. Two
      unpaired campaigns first read +19–44% audio for this change; an
      accidental A/A run (main against main, 8 sides per cell) differed by
      up to 25%, so unpaired fade cells cannot resolve that. On the
      netem-loss cells with `--jitter-ms 0` (12 sides): weak-4g 406 → 190
      ms starved, 781 → 979 kbps; congested-cellular 1921 → 1518 ms, 273 →
      390 kbps; with weak-4g's 15 ms jitter on (reordering), main sat at
      167 kbps (11.8 loss drops per side) and this change at 949.
    - **Two addresses per side** (`--dual-stack`, as two phones on one home
      network have): paths opened and closed only in the first 5–6 s, no
      network change came, and main dropped on loss once in 6 sides. Path
      churn did not cut the call's rate; core #92 is not implicated.
    - **On the phones**, logs now note each change of the path the media
      rides (`video rate: media path`: path id, `relay`/`ipv4`/`ipv6`, open
      paths; never an address, while iroh's own path events would log the
      peer's IP), and the call record has a `packets` block (connection and
      selected-path sent/lost, spurious, MTU probes, open paths), so the
      next real call shows whether a burst was Wi-Fi loss, reordering or a
      path change.
    - **Open: fast Wi-Fi reads a queue.** On the `wifi` cells (200 Mbit,
      15 ms buffer) the viewer's forward delay read 37–275 ms, which no
      path queue there can hold, and cut the rate to 330–470 kbps on one
      side of most calls in both builds. It counts from the camera's
      timestamp, so the sender's encode and scheduling delay in the lab VM
      reads as queue. Traced in item 22: BBR3's pacing, not the encoder.

22. **CUBIC, not BBR3, for every endpoint** (2026-12-04). Item 21's queue
    on fast Wi-Fi came from the sender's congestion controller.
    - **Why.** iroh-live sets BBR3 for media. BBR3 paces to the delivery
      rate it measures, and a call sends below the link (app-limited), so
      its estimate sinks to what the call sends. At each queue episode on
      the 200 Mbit `wifi` cell it paced the sender at 290–700 kbps: a
      keyframe waited 200–550 ms to leave, the viewer read that as queue,
      and the rate fell. With only audio to send, the estimate sinks
      further: after a fade on `lte-fades` BBR3 audio-only calls had 35
      short dropouts (0–95 ms) 0.6–8 s after the fade had ended; CUBIC
      none. CUBIC is iroh's own default and paces from its window, so a
      burst leaves at once.
    - **Results.** Paired patchbay calls (same cell, fade seed and side;
      arm order rotating), 16 sides per cell, BBR3 → CUBIC:

      | Cell | Audio starved, per side | Video rate | fps |
      | --- | --- | --- | --- |
      | wifi | 0 → 0 ms | 638 → 1558 kbps | 27.6 → 29.4 |
      | wifi-fades | 683 → 671 | 1101 → 1405 | 28.5 → 29.2 |
      | lte-fades | 732 → 734 | 419 → 1007 | 27.3 → 28.8 |
      | deep buffer (1.2 Mbit, 300 ms FIFO, fades) | 799 → 832 | 435 → 542 | 26.7 → 27.5 |
      | weak-4g-fades | 773 → 855 (+82, 95% CI +38 to +123) | 1113 → 1169 | 29.0 → 28.8 |
      | slow-3g-fades | 978 → 986 | 793 → 681 | 28.7 → 28.0 |
      | All 96 | 661 → 680 (+19, CI −11 to +48) | 750 → 1060 | 28.0 → 28.6 |
      | Wi-Fi → LTE handover (24) | 60 → 42 | 770 → 1250 | 28.3 → 29.5 |

      An earlier campaign of the same design (64 calls) agreed on video,
      and read weak-4g-fades audio +2 ms. Audio-only calls (`--no-camera`,
      20 sides per cell): CUBIC starved less on every cell, lte-fades
      −279 ms per side (CI −353 to −208, 20 of 20 sides), deep buffer
      −107, wifi-fades −37, slow-3g-fades −22. On the relay-capped harness
      (`scripts/video-pair.sh --cap 150000`, 6 sides each) the two did not
      differ.
    - **The cost.** With video on 90–120 ms round trips, a fade's audio gap
      lasts ~20–30 ms longer with CUBIC (weak-4g-fades 240 → 265 ms per
      fade). On the fade's loss CUBIC cuts its window (to two packets after
      a whole lost outage) and grows it back one round trip at a time; BBR3
      sets its window from its model on the next ack. CUBIC with its window
      held at its initial window was tried: audio −10 ms per side against
      CUBIC (CI −36 to +15), video the same, so it was not kept.
    - **Messages and blobs** ride the identity endpoint, and so CUBIC, too.
      A transfer during a call fills a deep buffer, and the call's audio
      waits behind it; BBR3 held that queue lower. Accepted
      (2026-12-04); not measured.
    - **Open: video lengthens audio gaps.** The same fades with and without
      the camera: video adds 200–270 ms of audio starvation per call (both
      sides) on wifi-fades and the deep buffer, and none on slow-3g-fades.
      Audio already outranks video in moq (priority 80 against 60), so the
      cause is elsewhere.
    - **The lab.** These ran on DigitalOcean c-4 droplets (Ubuntu 24.04,
      the runner's netem and tbf), calibrated against the local VM. The
      first BBR3/CUBIC campaign was void: a self-deadlock in the health
      record (fixed before core #98 merged) hung every live report, and
      the runner exited 0 with empty results. It now fails a run whose side
      hangs and names the side (core #99).

23. **Liquid's frame time in the call record** (2026-12-10). A video call
    between two phones on one home Wi-Fi starved both ways at once (10 and
    16 starvations, up to 1.8 s, arrival jitter 115–186 ms against 14–24 in
    the day's other calls) while the path read 9 ms and under 1% loss. The
    record times a frame's arrival after decode, so it couldn't tell a slow
    Liquid decode (a model run through the shell's callbacks, on a phone
    3 minutes into 720p HEVC) from bursty delivery.
    - The record now has a `liquid` block: per direction (`encode`,
      `decode` with recovery), frames, mean and max ms, and frames over 20
      ms and over 80 ms (slower than real time). Absent when the call ran
      no Liquid.
    - A frame over 80 ms also logs `liquid frame slower than real time`
      (at most every 5 s), next to `audio starved`.
    - The iPhone app logs its thermal state at call start, end and each
      change, for the same reading.

24. **A delay that stands, and checks against iroh** (2026-12-12). A phone
    on cellular (in a car, on Bluetooth hands-free) sent video at 326 → 394
    kbps over 30 s and then held, soft and freezing in the stalls, while
    the other direction reached 2 Mbps. Its rate started at 0.8 of what
    the day before's cellular call settled at (that call took 76 s to get
    from 382 back to 452 kbps). No drops, the sent cap not reached, and the
    viewer's report read 10–30 ms on about 95% of ticks (3 clear ticks of
    55), a level that didn't move as the video went from 205 to 262 kbps:
    the hold band of item 18, with nothing in it that was the call's own
    queue. The lab's cellular cells run `--jitter-ms 0`, so the lab never
    showed it, and the log had only the rate's changes.
    - **The record says why the rate held.** The per-call record has a
      `video_rate` block, one count a tick (`idfon_adapt::video_rate::RateStats`):
      `climbed`, `held_queue`, `held_drop`, `no_video`, `capped`,
      `dropped_queue`, `dropped_loss` (they add up to `ticks`), the queue
      readings by band (<10, 10–20, 20–30, 30–100, ≥100 ms), and
      `viewer_readings` (ticks steered by the viewer's report, not the
      round trip). The driver adds each tick's counts for the call health
      follows, so a restarted driver or a new viewer adds to it.
    - **A queue floor, tried and left off.** The climb threshold rose by
      the queue's floor: the 25th percentile of the last 10 s of readings,
      per source, started over on a new path, at most 20 ms; drops
      unchanged. Simulator (64 seeds, the new wander cells, floor off → on):
      `lte-wander` 1129 → 1634 kbps (held 76% → 15% of ticks),
      `cell-wander` 631 → 1113 kbps; `cap1200-wander` audio starved 101 →
      154 ms a call (4.0 → 5.0 starvations, longest 79 → 189 ms), video
      389 → 460 kbps. Every other cell within 1%, the harness identical.
      Lab, paired, 3 seeds × 2 sides: on `lte-wander` 2 of 6 sides reached
      1.2 Mbps within 40 s without the floor, 6 of 6 with it, audio clean;
      on `cap1200-wander` audio starved 2125 → 2995 ms (+41%; per seed 790
      → 1203, 814 → 771, 521 → 1021). The delay's hold had kept the rate
      off that link's queue; on plain `cap1200` the same rule starves 203
      ms a call at 544 kbps (simulator). Climbing slower over the floor (4%
      or 2% a second), no floor near the last push-back, or floor climbs
      capped at 1–1.5× what the rung sent didn't take that cost away
      (136–157 ms), or took the cellular gain with it. Left off
      (2026-12-12): voice first, and a phone's cellular uplink may well be
      capped. `Tuning::floor_share` keeps it for the simulator (`floor:on`);
      the next cellular calls' records say which case phones meet.
    - **The simulator** now models the viewer's report (the 500 ms minimum
      over a 30 s baseline that calls steer by; `report:off` for the round
      trip alone), so its numbers from before 2026-12-12 don't compare. The
      wander (`LinkModel::wander`) stands at 60–100% of its size, held
      0.3–1.5 s, with one step in ten a 100–200 ms dip to none, which sets
      the viewer's baseline; it stays under the 30 ms overuse threshold, as
      the phone's readings did.
    - **The lab** has `-wander` cells (`lte-wander`, `cap1200-rtt60-wander`;
      `--wander-seed N`): the uplink delay stands at 16–26 ms with the same
      dips. They give 40–85% of readings at 10 ms or more, short of the
      phone's 95%, and without the floor the climb holds as on the phone.
    - **The checks.** `scripts/patchbay/video-call.sh check OUT --arm
      base=/opt/pb/video_pair_base --arm new=/opt/pb/video_pair_new --seeds
      N` (`build-arm NAME REV` builds an arm) runs every cell, arms
      interleaved on the same seeds, and holds each run to contracts the
      heuristics rely on, judged on what the lab did, over real iroh
      connections: the record's counts, the viewer's report on 80% of
      ticks, the encoder sending 0.3–1.3× its retuned target, the uplink
      draining after a queue drop, the floor's climbs kept out of links
      with no standing delay, the climb on `wifi`, and audio no worse than
      the base build on any cell (25% and 150 ms). The base arm's own
      results are shown, never failing; the climb on `lte-wander` is shown
      as a known gap. It exits 1 on a broken contract.
      (`video-call-check.py` lists them.) The landed build (floor off)
      against main, 2 seeds: every contract held, audio no more than 13%
      worse on any cell (cap1200; cap500 22% better), the same known gap on both arms; no false failure in 28 calls.
    - **Recorded 5G links.** `scripts/patchbay/video-call.sh cell-setup`
      builds CellReplay (NSDI '25; GPL-3.0, so in the VM only, never in
      this repo) and its T-Mobile and Verizon 5G phone traces, recorded
      under a light load and a saturating one. `--cell tmobile/driving
      [--cell-start MS]` runs side a's call inside its `mm-cellular` shell,
      which replays that phone's uplink and downlink: the delay a call's
      packets meet, the grant bursts, and the capacity beyond them.
      `check --cells cell --seeds N` (N ≤ 6) runs all six traces, every arm
      on the same stretch of trace per seed, with no lab loss or jitter on
      top, and shows side a's and b's video apart. Two fixes are applied to
      CellReplay at build time: iptables refuses a setuid caller, and a
      start between two trace lines wrapped an unsigned subtraction, so the
      shell held every packet for about 2^31 ms. Floor off against on, 3
      seeds × 6 traces (2026-12-12): every side of both arms climbed to the
      top rung's 2 Mbps within the call, and no difference in video was the
      floor's (three side-a calls ended lower: 334 off and 495 on, one
      `verizon/walking` stretch; 1445 on both, one `verizon/crowded`; 755,
      the off call below). The checker's paired video p50 is flat here
      (every call climbs the same 24 steps); peaks and holds tell. The
      viewer's report read 10 ms or more on a median of 2–3% of ticks
      (at most 22% off, 27% on), against the phone's 95%. The floor cut
      held ticks from 4.0% to 0.8% of the call, and queue drops were 13
      against 11 (most on one `verizon/walking` stretch, in both arms).
      Audio starved 720 ms off and 446 ms on over 18 calls (one off call
      took 299 ms of it). So these 5G phones' links don't stand a delay
      the way the car call's did, and they neither need the floor nor pay
      for it. The floor stays off; the deciding evidence is still a real
      cellular call's `video_rate` record.
    - **Open.** The checks caught the viewer's report missing on 77% of
      one side's ticks in one `cap500` call (the sender steered by the
      round trip, and both directions starved more); the report path is
      untouched here, so it's older. Not checked: that a queue drop stood
      on the tbf. On `cap500` most of the queue sits in the sender's QUIC
      window, which the tbf backlog doesn't show.
25. **The camera off holds the rate** (2026-12-13). A real call from a
    phone on cellular to one on home Wi-Fi: her camera was off for the
    first 94 s and his went off for 14 s while he shared a screenshot from
    another app (iOS stops the camera in the background). In both gaps the
    controller kept dropping its target on round-trip spikes (the cellular
    link stalled to 175–630 ms every 20–30 s), though the path carried none
    of that side's video and the round trip, read in place of the viewer's
    report, carries the other side's queue: hers went 177 → 100 kbps, his
    1.7 Mbps → 100 kbps. Each camera came back on at the floor, a smeared
    720p picture, and climbed 1–2% a second. The module docs already said
    the target holds with the camera off; the drop branch ran before that
    check. The settled rate kept for the next call also counted the
    camera-off ticks, so her next cellular call would have started at the
    floor.
    - **Now:** `Link::idle` (no video frame out for `VIDEO_IDLE`, 1 s, and
      no rung's encoder reporting a rate; the driver reads the publisher's
      sent frame counts) holds the target: no drop, no climb, counted as
      `no_video`. A rung that has just started (frames out, no rate yet)
      still drops on a queue, since its keyframe may be what queued. The
      settled rate counts only ticks with video going out. The driver logs
      `video rate: no video going out: holding` and `video going out`.
    - **The lab** (`--camera-off FROM:TO` on side a; `0:30` the call
      starting with it off, `15:30` a gap; 3 cells × 2 seeds, arms paired):
      where the base build dropped in the gap (`cap1200` seed 1), the
      camera came back at 325 and 370 kbps against 450 and 570 held, and b
      received 519 → 785 and 412 → 577 kbps over the 15 s after. On the
      other calls the base build didn't drop in the gap (the lab's spikes
      are rarer than that phone's) and the arms matched. Audio after the
      camera came back: 3210 → 2578 ms starved over all 12 pairs (both
      sides, 15 s each); whole calls 7785 → 7032 ms. The cost named in the
      module docs (a camera that returns to a worse link opens above it)
      didn't show here.
    - **The checks** (`check`, 3 seeds, base = the same tree without the
      fix): every contract held on every cell; paired audio within limits
      everywhere (`cap500` 4033 → 2598 ms, `cap1200` 3035 → 2773,
      `wifi-fades` 3487 → 4009, `wifi` 5 → 18); video p50 within the lab's
      A/A noise. Only a call's first second (before the first frame) and
      camera gaps differ.
26. **Why a cellular uplink's delay stands: evidence first** (2026-12-13).
    The open question from items 24 and 25: is the 10–30 ms that a phone's
    cellular uplink reads at any rate a queue its own video builds, or a
    delay the radio adds whatever is sent? Published measurements point at
    the uplink's grant wait: a phone with nothing buffered asks the cell
    for airtime before it sends, 18–24 ms on LTE with a 5 ms request
    period (arXiv 2211.08298), about 5–11 ms on 5G (GBR-CC, SIGCOMM '26;
    Athena, HotNets '24). At 150–400 kbps a frame is about one packet, so each
    frame would meet that wait. A level statistic can't tell such a floor
    from a queue (item 24's floor), so the next step is to see the frames.
    - **The record keeps every frame's wait.** The per-call record has a
      `frame_waits` block on the viewer's side
      (`idfon_adapt::forward_delay::FrameWaits`): each incoming video
      frame's wait beyond the 30 s baseline, in 2 ms bins to 40 ms, then
      40–60, 60–100 and ≥100 ms, split by the rate the sender said it sent
      at (`<150k`, `150-250k`, `250-400k`, `400-700k`, `>=700k`,
      `unknown`). The phone that watches a cellular sender's video holds
      the answer: a tight band above 10 ms with few frames near 0 at every
      rate is a delay that stands; a spread from 0 to the grant time is the
      grant wait; a band that moves with the rate is a queue.
    - **The lab can add a grant wait.** `--grant MIN:MAX` puts netem's
      `slot` (no delay of its own) on the WAN egress of side a's router: a
      packet that finds the link idle waits MIN–MAX ms for a send slot, and
      everything that queued meanwhile goes out in it, so a frame that
      arrives while an audio packet waits rides its slot.
    - **What the lab says** (one call each, 60 s, on `wifi` without jitter
      or loss unless named; a's video as b received it): on the clear link
      frames spread 0–14 ms (27% under 4 ms at ≥700 kbps) and the queue
      read under 10 ms on every tick. With `--grant 18:24` (LTE) the frames
      moved up (47% at 20–30 ms, 1–3% under 4 ms), but the 500 ms minimum
      still found a frame that rode audio's slot on 75–77% of ticks: held
      23–25% of ticks, the rate at the same 905 kbps p50 as the clear link.
      `--grant 30:40` held less (3–7%: a longer wait lets more frames ride
      along), `--grant 5:11` (5G) 3%. `lte-wander` (a delay on every
      packet) held 77% and kept the rate at 659 kbps p50, near the phones.
      On `cap1200-rtt60` the grant wait held 83 ticks against 6 and left
      the rate and audio as they were (666 against 676 kbps; b starved 375
      against 663 ms, within the lab's noise). So a grant wait as modeled
      doesn't stand a delay under the minimum the rate steers by; a delay
      on every packet does. Either the phones' uplinks schedule unlike this
      model (no riding on audio's grant), or the delay is something else.
      The records of the next cellular calls (`frame_waits` on the viewing
      phone, `video_rate` on the sending one) decide, and with them what a
      fix must tell apart (one idea: cut the rate briefly and see whether
      the delay falls with it).
27. **Every 1:1 call starts sharp** (2026-12-13). A call from a phone on
    cellular started blurry, sharpened too slowly and went soft again with
    movement. The last call with that contact had kept the lowest rung and
    the 100 kbps floor (a camera-off bug, since fixed), so this one opened
    480p at 100 kbps, climbed to 280 kbps in a minute, and kept that for the
    next: the memory recorded a failure, not the link. Three changes:
    - **What a call keeps no longer lowers the next.** A 1:1 viewer always
      opens the top rung (720p; `SlideDown::new` takes no hint), and the
      rate starts a fifth under the kept one but between 450 kbps and 1 Mbps
      (`video_rate::start_from`, `START_CEILING_BPS`). The ceiling because
      the memory is per network kind: a call kept on one Wi-Fi may start a
      call from another, or to a viewer on cellular (LiveKit caps its seed
      at 1 Mbps for the same reason). Nothing goes above 720p; a larger rung
      would go out on Wi-Fi only, or on the user's choice.
    - **The sent cap no longer pins a rung under the start.** VideoToolbox
      sends about half its target at 100–300 kbps, so twice what it sent
      was the target itself: that call's 118 climb ticks should have
      compounded to 6.6× and moved the rate 2.8×. On a rung configured at
      450 kbps or more the cap now stops at 450 kbps (`SENT_CAP_FLOOR`);
      the lowest rung keeps the plain cap, or a climb back to 720p would
      open at 450 kbps whatever the link carried meanwhile. The record's
      `video_rate.climb_capped` counts climbs the cap still cuts short, so
      the next phone call says whether it holds the rate above 450 kbps.
    - **Thin drops fast when the link pushes hard.** A rate under the
      lowest rung's from within 10 s of the start (it fell from 450 kbps
      or more: the start guessed wrong), or under 60% of it, drops to 480p
      after 1.5 s, not 5 (`THIN_FOR_HARD`).

    Lab (OpenH264, camera footage; both sides start from a kept low call,
    `--start low:125000`; 2 seeds × 2 sides; `cap250-rtt60`, a link half
    the start's rate, is new; the first four rows ran before the floor and
    the fast drop, which never act in the lab, see below): share of the
    first 10 s on 720p, the rate at 10 s, audio starved in the first 15 s
    and over the calls:

    | Link | 720p, first 10 s | Rate at 10 s | Starved, first 15 s | Starved, calls |
    | --- | --- | --- | --- | --- |
    | wifi | 0 → 91% | 159 → 713k | 8 → 0 ms | 40 → 126 ms |
    | lte-wander | 0 → 90% | 151 → 670k | 0 → 0 ms | 0 → 0 ms |
    | cap1200-rtt60 | 0 → 88% | 156 → 634k | 0 → 429 ms | 1366 → 1368 ms |
    | cap500-rtt40 | 0 → 35% | 136 → 221k | 0 → 2104 ms | 887 → 3021 ms |
    | cap250-rtt60 | 0 → 16% | 111 → 108k | 1511 → 2662 ms | 3147 → 3824 ms |

    The sharp start costs audio on a capped link in its first seconds, as
    a first call already did (item 19): there the kept low start was
    right. OpenH264 overstates that cost: it sends its whole target and
    its 720p keyframes are larger than VideoToolbox's (item 19), which
    sends 50–70% of a 450 kbps start. The check suite against the base
    build (first calls, 3 seeds) passed every contract but two audio
    lines, `cap250` (6065 → 8581 ms) and `cap1200-wander` (2087 → 2629
    ms). Neither is the change: on `cap250` neither build's cap pulled the
    rate down or dropped a thin stream, so both decided alike, and over
    the whole suite no rate change put the target over twice what was
    sent; `cap500` moved the other way (4420 → 3635 ms). In the lab the
    floor and the fast thin drop never acted (OpenH264 sends its target;
    audio running dry dropped 720p first on every capped run), so the
    phones decide them. The simulator agrees with VideoToolbox's model
    (`harness 64 enc:vt`, `links 32`: unchanged); with its synthetic
    camera the floor cost `cap1200` 216 → 294 ms and `bursty` 641 → 941
    ms, a climb the cap had stalled reaching the link sooner. On
    `cap250` the viewer's report also went missing for whole calls on both
    builds (item 28).
28. **The viewer's report reaches its sender on a saturated link**
    (2026-12-13). On `cap250-rtt60` one side in five to ten read no report
    from the viewer for a whole call (`video_rate.viewer_readings` 0, every
    incoming frame in the `unknown` rate band of `frame_waits`), with no
    error: its rate steered by the round trip, which carries the other
    side's queue too. Three causes, fixed in `crate::forward`: the report
    track (`rx`) wrote every change of the call into the one group its
    first value opened (moq-json's deltas), so a reader whose subscribe
    arrived after it opened waited for a next group that never came; it
    went at moq's default priority 0, written and read, under video's 60;
    and the reader ended at its first error. Now each update is a group of
    its own (about 8 kbps), at priority 70 on both ends (after audio's 80),
    and a failed or ended track opens again, backing off from 0.5 to 8 s.
    Lab, paired against the base build: on `cap250` (5 seeds) the sides
    with the viewer's report on 80% of ticks or more (the check suite's
    contract) went 9/10 → 10/10 (one base side at 0%), on 90% or more 4/10
    → 10/10; over all cells the mean went 90 → 97% of ticks; `cap250`
    audio starved 12.5 → 8.3 s; `cap500`, `cap1200`, `wifi` and `lte-wander` (2 seeds) passed every
    contract and audio line. Raising the priority alone, or only opening
    the track again, left one side in five without reports.
29. **The climb returns after a still picture or a camera flip**
    (2026-12-13). On a real call from a phone on cellular that otherwise
    ran 720p at 2 Mbps both ways, three camera flips in 4 s took the
    phone's target from 2 Mbps to 846 kbps within 2.4 s, with the viewer's
    queue at 0–9 ms; the back camera then saw a nearly black picture
    (230–350 kbps sent at a full 30 fps) and took it on to 461 kbps, and the
    climb took 50 s to get back to 2 Mbps. Still moments earlier in the call
    cut it to 1.3–1.5 Mbps the same way. Twice what the rung sent
    (`SENT_CAP`) capped the target: a flip rebuilds the capture session and
    loses frames (the three lost about 1 s in 6 s), and a still or dark
    picture sends a fraction of the target. The cap came down with it, and
    nothing but the 8%-a-second climb, held by the uplink's standing delay
    on 43% of the ticks, brought it back. Two changes:

    - **A gap in the camera's frames is not sending little.** A tick with
      no new camera frame (counted as the app pushes them, not as they go
      out: a backed-up path or a rung's encoder starting stalls those, 2-3
      times a side per call on the lab's 500 kbps link) clears the sent
      average, and none is read for the next second
      (the encoder's own rate covers its last second); the rung then
      encodes `SENT_SPAN` again before its rate caps the target, about 3 s
      in all, during which the target holds (a queue still drops it). The
      quality log says `video rate: frame gap`.
    - **The climb returns.** A climb returns at once to the highest target
      the rung sent enough for since the last drop, on the same rung and
      path, if it did so within 30 s (`CARRIED_SPAN`;
      `video_rate.returned` counts the ticks). The cap still bounds it, so
      the target follows what the encoder sends back up, at most doubling
      with each `SENT_SPAN`, instead of 8% a second.

    Tried first and dropped: holding the target over the cap, at the rate
    the rung last sent enough for, for up to 30 s (libwebrtc's estimate
    likewise does not fall while its encoder sends less than it allows).
    The simulator liked it (harness direct with stills 464 → 948 kbps), but
    in the lab with `--still 15:5` (new: side a's picture stands still 5 s
    of every 15) the capped cells failed their audio line: `cap1200`
    starved 1459 → 2513 ms (limit 1824) and `cap500` 2341 → 4593 ms (limit
    2926), worse on the side with no stills too. When the picture moved
    again the encoder sent the held rate at once into a link that could
    not carry it. The return keeps the cap: the encoder never sends more
    than twice what it just sent.

    Simulator (`still:on`, new: the picture stands still 5 s of every 15,
    sending a quarter of a moving one's frames; `enc:vt`, rate on), video
    received and audio starved, before → after:

    | Link | Video, still:on | Starved, still:on | Moving picture |
    | --- | --- | --- | --- |
    | harness direct | 464 → 625 kbps | 0 → 0 ms | unchanged |
    | harness cap1200 | 303 → 357 kbps | 0 → 7 ms | unchanged |
    | harness cap500 | 261 → 256 kbps | 410 → 434 ms | unchanged |
    | wifi-0.5% | 322 → 380 kbps | 96 → 86 ms | 699 → 675 kbps, 90 → 94 ms |
    | cell-wander | 347 → 379 kbps | 3 → 7 ms | unchanged |
    | weak-4g | 184 → 210 kbps | 289 → 293 ms | 382 → 377 kbps, 296 → 302 ms |
    | 500k-40ms | 97 → 108 kbps | 72 → 151 ms | unchanged |
    | far-relay-0.5% | 200 → 237 kbps | 507 → 510 ms | 458 → 462 kbps |

    Lab, paired against main (audio starved summed over 3 seeds and both
    sides; video rate p50), `--still 15:5`: `cap1200` 2013 → 2129 ms (limit
    2516), 542 → 624 kbps; `cap500` 3862 → 3979 ms (limit 4828), 187 → 192
    kbps; `lte-wander` 0 → 0 ms, 649 → 671 kbps; `wifi` 94 → 18 ms, 855 →
    921 kbps. With `--gaps 10:500` (new: side a's camera stops 500 ms
    every 10 s, as a flip does): `cap1200` 2708 → 2322 ms, `cap500` 6039 → 4535 ms,
    `lte-wander` 0 → 0 ms, `wifi` 116 → 13 ms, 905 → 934 kbps; 48 frame
    gaps read on side a, none on side b, and sent-cap ticks fell 19 → 4.
    The full `check` suite (moving pictures, no gaps) passed 6 of 8 cells;
    `cap250` (4101 → 5725 ms, limit 5126) and `wifi-fades` (3624 → 4616
    ms, limit 4530) went over, but the new code never acted in any suite
    cell (no return, no frame gap, the same drop reasons per seed), so that
    is the lab's noise; an earlier clean 6-seed `wifi-fades` pair passed
    (9106 → 8364 ms).

30. **After a stall: the lowest rung climbs back, playout catches up**
    (2026-12-17). A real call with one phone at the edge of home Wi-Fi had
    two-way stalls of ~2 s. The audio gaps matched the network's, but what
    followed did not heal:

    - One viewer dropped to the lowest rung 8 s in (three short audio
      dropouts at the start) and watched 360p for 76 of 84 s. On the lowest
      rung the publisher's rate was capped at twice what that rung sent
      (item 29), and VideoToolbox sends 55-70% of its 200 kbps, so the cap
      sat around SlideDown's 250 kbps climb threshold. 4 of 7 drops to the
      lowest rung on real calls since 12-13 lasted until hang-up. The cap
      now never goes under 1.375 × the rung's rate (`LOW_CAP_FLOOR`: the
      climb's `ROOM` plus a margin for the rate's hysteresis), so only the
      link's push-back keeps a viewer on the lowest rung, as SlideDown's
      docs assumed. Simulator, `policies 32` (SlideDown rows), before → after:
      audio starved unchanged within 3% on every link with both encoder
      models; 720p share unchanged except `cell-wander` with `enc:vt`
      (79 → 91%). The model's VideoToolbox sends 70%, over the 62.5% where
      the old cap bound, so the simulator shows little; the unit test feeds
      55%. Not changed: in that call half the publisher's ticks were held
      by a viewer queue of 10-30 ms (`held_queue`), the case the queue
      floor (`floor_share`, off) is for.
    - Playout's queue shrank only above 400 ms, so after a stall's burst it
      stood at 200-400 ms until the talker paused (that listener's p90 went
      from 230 to 400 ms). `CatchUp` (`seam.rs`) now skips quiet 20 ms
      chunks, spliced over 5 ms, while the queue's low point over each
      second stands over the target; the record counts them as
      `caught_up_ms`.
    - The listen leg's retry waited by the call's attempt count, which never
      went back down and counted the 30 s refreshes of a silent talker:
      from the fourth attempt on, every outage waited a full second more.
      It now waits by failures in a row.

31. **LiquidCodec rebuilds lost packets at once, from three copies; dropouts
    fade** (2026-12-20). A call from a phone on T-Mobile cellular had three
    short dropouts (134, 115 and 83 ms) on a clean link (one direct path, RTT
    44-87 ms, loss 0.1-0.2%). Nothing was lost for good: recovered,
    concealed and missing were all 0, so every dropout was a packet that came
    late by resend.

    - Each LiquidCodec packet carried a copy of the frame before it, but the
      decoder waited for the resend as for Opus (`DecodeWait`, 250 ms on a
      short round trip). The skip counts that wait in newest-packet starts,
      so with 80 ms packets a lost one held playout until the fifth packet
      after it, about 400 ms, past a ~210 ms queue, while the copy had
      already arrived. LiquidCodec now waits for nothing
      (`LIQUID_DECODE_WAIT`). Every Liquid packet was already its own group
      (`AUDIO_GROUP_SPAN` 20 ms), so grouping played no part. Lab,
      `--audio liquid --no-camera`, 4 seeds, both sides, before → after,
      starved ms per side (paired 90% CI): random 1% loss −32 [−46, −19];
      random 3% −118 [−149, −85] (dropouts 37 → 3); `slow-3g` −624 [−846,
      −401]; `lte-fades` −188 [−279, −111]; `congested-cellular` −404
      [−1036, +214]; `weak-4g` +76 [−268, +485] (one 1.6 s outage); the
      T-Mobile CellReplay traces 0 → 0. The random-loss cells sit on
      `cap1200-rtt60` with no burst, the closest to that call.
    - Moving on at once concealed the frames before the last after an
      outage (`lte-fades`: 7 → 71 concealed), and playout played them as
      repeated codes. Packets now carry copies of the three frames before
      them (`PacketCopies.calls`; 68 bytes, 6.8 kbps from 3.4), so a run of
      up to three lost packets is rebuilt exactly; moq `7879780488` counts
      those as rebuilt. A build before this one reads only the first copy,
      and reads the new packets as before. On Core ML, three packets lost in
      a row decode within 10⁻³ of the lossless decode
      (`testCallbacksRoundTripAndRecover`). Lab, one copy → three:
      `lte-fades` concealed 71 → 22 with starved ms unchanged (+12 [−20,
      +50]); `slow-3g` −430 [−782, −104]; random 3% −15 [−29, −1].
      `lte-loss3` read +506 and `weak-4g` +401, but the three-copy runs drew
      2.3× the loss (netem's bursts are a per-packet chain, the same packet
      count in both arms) and one 2.2 s outage. Reruns (rounds 3–5, with an
      A/A pair of identical builds) showed these unseeded cells cannot see
      such differences: the identical builds differed by +214 ms per side on
      `weak-4g`, a "significant" paired interval, as each run draws its own
      loss. Starvation follows the arrival gap alone (an n-frame hole starves
      about n×80 − 60 ms in both arms), and on the seeded `lte-fades` the two
      arms' dropouts match seed by seed within 5 ms: the copies come in the
      packet that ends the gap, so they cannot change its length. Most of
      `lte-loss3`'s pooled difference is a burst at a spurt's end, where the
      lost end-of-speech marker books the 1.5 s pause as starvation. Compare
      arms on seeded cells.
    - A dropout started and ended with a step: the app's player went from
      the last sample straight to silence and back, which clicks. Playout
      now runs the last 5 ms on, mirrored and fading to silence, when it
      runs dry, and fades the first 5 ms back in (`EDGE_FADE`,
      `a_dropout_fades_out_and_back_in`).
    - The LiquidCodec decoder's first sample was NaN (0 / 0 where no window
      covers it). moq-audio trims those 480 priming samples, so no call
      played it; it is silence now.
    - Still counted, not heard: `unbridged_gaps` rose by about one per two
      calls with no wait, with no dropout beside them (a group skipped
      before the first frame or at a pause edge counts as one).

32. **Playout pacing after a short take: tried, rejected (2026-12-20).**
    Opus trims its 6.5 ms pre-skip from a stream's first frame, so its
    queue runs off the 20 ms chunk grid. When the queue runs down to less
    than a chunk, the drain plays what is left and waits a whole chunk
    before the next tick: a 6.5 ms hole even if the next packet arrives
    in time (most of the lab's `starvations` of 10 ms or less on clean Opus
    links). The change we tried timed the next tick by what was played.
    It passed a unit test that fails on main. In the lab it was worse
    (Opus, 4 seeds per cell, 8 sides): lte-fades +123 ms starved per side,
    90% CI [+49, +200]; clean, rand1 and rand3 were also higher, but their
    CIs include zero. Likely cause: the earlier tick often finds the queue
    still empty, and an empty queue makes the drain prebuffer again (a
    full target), where the old wait would have let the packet land.
    A fix must keep the wait when the queue is empty and play on early
    only when audio is already queued. The 5 ms fade (item 31) already
    softens the hole, so this is left for now.

33. **The mic's send pump keeps pace when it wakes late (2026-12-20).**
    A call on one home Wi-Fi: Don heard his wife's audio as choppy, while
    she heard him fine. Her audio reached his phone whole (missing 0,
    concealed 0, one 83 ms starvation), and the transport and playout
    numbers were better in her direction than in his. So the cuts were made
    before sending, where no counter looked.
    - The send pump (`audio_stream`) reads 20 ms of mic audio a tick, on a
      tokio interval with `MissedTickBehavior::Delay`. Past 5 ms late,
      `Delay` moves every later tick by the lateness. The pump then reads
      less than capture pushes, for good, and the mic queue
      (`Capture::push_audio`) trims the backlog above twice the largest
      capture push (2048-frame taps: about 85 ms). Each trim is a cut in
      the waveform. Timestamps stayed continuous, so no receiver could see
      it.
    - Why her side: her phone was the busier one. Her LiquidCodec encodes
      ran over 20 ms 25 times (8 over 80 ms) against his 4 (1), and a busy
      phone wakes the pump late more often. Opus has no neural encode or
      decode, so a phone sending it is less busy.
    - The trims were counted (`overflow_samples`) but only printed to
      stderr, which a phone does not keep.
    - Fix: `Burst`, so a late wake reads the frames it missed and the
      schedule holds. Timestamps come from the schedule, so a catch-up
      keeps 20 ms spacing. A pump more than 200 ms behind (`PUMP_RESYNC`:
      a suspended app) starts its schedule again instead of sending the
      time as padding. Tests (paused time): with a wake 15 ms late every
      tenth frame, the old pump trimmed 707 ms in 10 s and the new one
      trims nothing and pads nothing
      (`a_late_send_pump_catches_up_instead_of_trimming_speech`,
      `a_send_pump_asleep_past_its_queue_starts_its_schedule_again`).
    - LiquidCodec's encode and decode are Core ML passes (5 to 150 ms on
      an iPhone) that ran straight on the shared async workers, holding a
      worker and the tasks queued behind it (the packet sends the encode
      had just woken). They now hand the worker's tasks off first
      (`block_in_place`; a plain call where that would panic,
      `a_codec_call_runs_on_any_runtime`). No main-thread work is on the
      audio path: the callbacks take no lock and hop to no queue, and her
      mic delivered without a gap (0 padded samples).
    - The evidence on which phone ran late is mixed: her slow frames over
      80 ms all fell in one 5 s window about 9 s into the call (the log line
      is limited to one per 5 s and she had one), and the playback thread
      woke more than a chunk late 9 times on Don's phone and 0 on hers. The
      pump fault is real; that it cut her audio is not shown.
    - Visible from now on, in the call record's local leg and the daemon
      log: `audio_mic_trims` and `audio_mic_trim_ms` (cuts),
      `audio_pump_late_wakes` and `audio_pump_late_ms` (wake-ups more than
      5 ms late: what the old pump would have trimmed), and `audio queue
      gaps` (`quality`). Next call between them: late wake-ups on her phone
      in the hundreds of ms say the old pump cut her audio; few late
      wake-ups with her audio still choppy say the cause is elsewhere.

34. **A download beside a call: ours waits (2026-12-22).** A 4:52 test call
    on Wi-Fi: one side's picture was poor from the start and took about three
    minutes to get good. The LiquidCodec pack (150 MB) came in on the
    viewer's phone during the first half minute, at some 30 Mbit/s. The round
    trip went from 10 to 260-450 ms, both videos fell to 100 kbps, and the
    audio ran dry about a dozen times, once in the 30 s after it.
    - The download is an HTTPS connection of its own, so no priority inside
      the call's QUIC connection reaches it. The two meet in the router's
      queue, before the phone, and a TCP download fills whatever is there.
    - Lab (patchbay, Wi-Fi, 30 Mbit/s into b, a download from 0 to 40 s;
      `--downlink 30:300 --download 0:40`; the 300 ms rows with a download
      are six calls, the others one each):

      | Router's queue | Download | Round trip | a's video | b's audio dry |
      |---|---|---|---|---|
      | 300 ms | none | 8 ms | 2 Mbps at 23 s | 0 |
      | 300 ms | 0-40 s | 241-287 ms | 100 kbps from 6 s on | 3-6 times |
      | 30 ms | 0-40 s | 38 ms | 2 Mbps at 27 s | 0 |

      So the download does it, and only where the router queues deeply. A
      phone can't tell which kind it is behind.
    - **Ours waits.** `LiquidPackFetch.hold` pauses the pack's files while any
      call is on (idfon-home `docs/liquidcodec.md`).
    - **Others' can't be held** (a system update, another person's download
      on the same Wi-Fi). After one the climb from 100 kbps to 2 Mbps takes
      45 s in the lab: 3 s until the path reads clear, then 8% a second.
    - **Tried and left out: a quick climb back** (40% a second to where the
      call started, or to what the path had just carried). Every version had
      to guess whose queue it had been, and guessed wrong somewhere:
      - after any deep drop, to 85% of what the path carried for the 10 s
        before it: the simulator's audio starved 11% more behind a 500 kbps
        limit and 32% more behind a bursty one, which lets a burst of any
        rate through;
      - after a queue that stood 3 s with the video on its floor: 2 Mbps was
        back in 30 s, not 45, but at 150 kbps, where our own queue takes that
        long to drain, it fired in every simulated call and audio starved
        9-14% more;
      - only if the queue also stood 12 s and then went at once: no misfire
        in 640 simulated calls on ten links of 120-300 kbps, and none of
        three lab calls with the download fired either. The viewer's delay is
        read against its least in the last 30 s, so a download that long
        becomes the baseline, and its end reads as a small step.
      The climb is slow because it feels its way: it never measures how much
      room there is. A measured probe would serve every call's start as well
      (23 s to 2 Mbps on a clear link), and needs no guess about the queue.
    - **How others do it** (read 2026-12-22):
      - Zoom, Meet and Teams each took more than 25 s to recover their
        uplink after 30 s at 250 kbps, in a [2021 study](https://arxiv.org/pdf/2105.13478).
        Its authors suspect Zoom probes with redundant (FEC) packets.
      - WebRTC [probes](https://webrtchacks.com/probing-webrtc-bandwidth-probing-why-and-how-in-gcc/)
        at 3 and 6 times the start rate, then doubles while the measured rate
        keeps up. Its probe after a large drop is mostly an experiment. A
        Jitsi fork that probes at twice the estimate, and only while nothing
        reads congested, [reports](https://github.com/enna-systems/jitsi-videobridge/pull/2)
        9 s instead of 33 s after 30 s at 300 kbps.
      - [FBRA](https://arxiv.org/pdf/1310.1582) probes with FEC, so a probe
        that overshoots helps repair what it broke.
      - [SQP](https://arxiv.org/pdf/2207.11857) (Google's AR streaming) needs
        no extra bytes: it sends each video frame as a short paced burst and
        reads the room from how far apart its packets arrive. A rate limiter
        that lets bursts through still fools it, until the delay rises.
      - [Vidaptive](https://arxiv.org/pdf/2309.16869) found WebRTC's occasional
        padding made no difference, and pads all the time instead.
      - Its WebRTC baseline took 18 s from 500 kbps to 2 Mbps. Ours takes
        about as long from 450 kbps, so half of our 45 s is the way up from
        100 kbps: how far the rate falls matters as much as how fast it climbs.
      - Routers that mark packets as a queue forms (ECN, L4S) keep it short:
        35.5% less delay at the 95th percentile in [one lab study](https://arxiv.org/html/2607.23767v1),
        for 42% less throughput. A mark says the queue is over a threshold,
        [not how much room is left](https://arxiv.org/html/2612.09183), and the
        slow router has to do the marking.
35. **A 1:1 call says when it is poor and when the picture is on its way back
    (2026-12-22).** A climb from the bottom takes the better part of a minute
    (item 34), and a real call's picture had been written off before it was
    back. So the call says so: `media_call_quality(call)` is 0 nothing, 1
    "Poor connection", 2 "Video improving…"; `idfon_adapt::call_quality`
    judges, one state per call, and each change logs a `call quality` line.
    - **What it judges.** Only what this side receives: the rate the other
      side says it sends its video at (`Forward::sending_from`, exact, five
      times a second) and audio that ran dry (`starvations`, which leave out
      any spell with a declared pause behind it, so a quiet far side never
      counts).
    - **Poor picture:** under 250 kbps for 5 s. A healthy call's rate falls
      too, with a still picture, but never under 275 kbps for that
      (`LOW_CAP_FLOOR`); at 300 kbps a good 90-minute call read as poor 17
      times.
    - **Poor audio:** 300 ms or more lost within 15 s, in at least two
      dropouts of 40 ms or more. Counting dropouts instead would have marked
      good calls: half of the 663 logged ones lasted 17 ms or less.
    - **Improving:** only after poor, while the rate keeps making new highs,
      until 90% of the top rung or 15 s without one (climbs on real calls
      paused about that long).
    - **Checked on real calls:** 67 logged views of calls (2026-12-03 to -22),
      each viewer's own dropouts with the other side's rate, replayed through
      it. 43 say nothing at all; the 90-minute call says "Poor connection"
      for 10 s on one side and 35 s on the other, for audio that broke up; the
      call that started this says it at 26 s and is done at 173 s, as its rate
      reaches 2 Mbps. Check: `call_quality`'s tests, and the lab's
      `--downlink 30:300 --download 0:40`, whose log should read `Poor`,
      `Improving`, `Fine`.

36. **Holes inside words: the sink had nothing in reserve (2026-12-23).** One
    side of a clean call (no loss, no starvations) sounded wrong at first and
    fine later. The logs could not say why, but the search found this, which
    no counter showed. `PacedPlayback` gave the shell each 20 ms chunk when it
    was due, the moment the one before it ended. The shells schedule it on an
    `AVAudioPlayerNode`, which renders in pulls of 5-21 ms: whenever a pull
    came before the chunk, the word got a hole. Each hole put the player a
    little further behind, so most came early in a word, and every pause
    started that over. A voice encode pauses after most sentences; music
    never does.
    - Measured with `PacedPlayback` itself into a real, muted
      `AVAudioEngine` on a Mac (two runs of 29 words of 0.7 to 1.3 s; a tap on
      what the player put out):

      | Device pull | Words with a hole, before | After | End fade late, before | After |
      |---|---|---|---|---|
      | 5.3 ms | 56 of 58 | 0 | 0 | 0 |
      | 10.0 ms | 37 of 58 | 0 | 1 | 0 |
      | 10.7 ms | 56 of 58 | 0 | 1 | 3 of 58 |
      | 21.3 ms | 56 of 58 | 0 | 0 | 16 of 58 |

    - Fix: a full chunk goes 20 ms before it is due (`HAND_AHEAD`), so the
      first two after a pause go together and one stays in reserve. That
      comes out of the prebuffer. On its own it made the 5 ms fade that ends
      a dropout (item 31) come after the player had run out, a click again,
      in 18 (10.0 ms) to 51 (21.3 ms) of 58 words: the holes had been hiding
      that. So 10 ms of silence goes first (`SINK_LEAD`), the only delay
      added. After a dropout that refills at once only the missing part goes,
      or music, which never pauses, would gather delay.
    - Left: the late fades in the table. They matter only when a dropout cuts
      a sound off; at a pause the audio is already quiet. A longer lead would
      end them at 21 ms pulls, for that much more delay on every word.
    - `late_emits` stays the pacing thread's own lateness. A shell that wants
      the holes has to count them at its player; the core cannot see them.
    - Not shown: that this is what was heard on that call, or how an iPhone's
      own audio unit compares with the Mac's.
    - Check: `a_sink_has_a_chunk_in_reserve_from_the_first_one`,
      `a_quick_refill_adds_no_second_lead`, `a_dropout_fades_out_and_back_in`.

37. **A busy phone read as a slow network** (2026-12-26). On a real call
    between an Android tablet and an iPhone on one Wi-Fi network, the picture
    on the tablet turned coarse as soon as the tablet's own camera came on.
    The iPhone's rate fell from 1.46 Mbps to 169 kbps and needed about 90 s
    to come back. The round trip stood at 8-13 ms all the while and nothing
    was lost, but the tablet reported a queue of 24-40 ms. Two causes, both
    ends of the same mistake: a frame's wait counted the phones' own time.

    - A frame was timed when its decoder gave it back. It is now timed when
      its data landed (`FrameTiming::arrived`).
    - A frame's wait counts from the camera, so it still holds what its
      encoder took. On a direct path a queue is now held to what the round
      trip has grown by over the least seen on that path
      (`forward::RoundTrip`), where the report is made and again where it is
      read: a packet and the answer to it pass both directions' queues, so
      neither is longer. A relay path has no such limit; its rate limiter
      hides a queue from the round trip.
    - A queue of 100 ms or more always counts in full. On a link with little
      buffer CUBIC keeps the window small and the video waits in its sender's
      own streams, which the round trip does not show (found in review, by
      Fable 5.2). With every queue limited, a link that dropped to 500 kbps
      with 20 ms of buffer read as 63-73 ms for 5 s while the picture ran
      hundreds of ms late, and the rate took 6 s to come under 400 kbps; now
      2.6-2.8 s, as without the limit.

    Two Android emulators (software codecs) on a clear link, 60 s calls: the
    rate each side sent fell to the 100 kbps floor and both watched the lowest
    rung; now 1.0-1.4 Mbps and 720p, also with four busy loops beside one of
    them. The first change alone was not enough there: in each of three
    calls at least one side still went to the floor.

    A link that does fill, 500 kbps from mid-call on: the first cut came
    after 0.8-2.0 s (0.9-1.0 s without the limit) and the voice starved about
    1 s on average, as without it, also with a viewer who is muted, camera
    off, and so sends little to time the round trip by. On 500 kbps from the
    start the emulators starved more, 1.4 → 2.0 s a minute over both sides:
    the rate used to sit at the floor, and now the picture climbs back and
    pays for a software encoder's 720p keyframe (item 19). VideoToolbox, on
    the Mac harness's relay cap of 500 kbps, 6 sides each: 375 → 414 ms a
    side (single sides 221-593), 720p for 20 → 43% of the frames.

    Tried and dropped: a higher priority for the threads that carry packets
    and voice on Android. The mic's pump woke late as often as before
    (300-500 times a minute on the emulators).
38. **An Android picture waited for the next one** (2026-12-26). On a real
    call the viewer dropped to the lowest rung for 10 s ("repeated skips") when
    the Android side changed cameras twice in 4 s, on a link with a round trip
    of 6-21 ms and nothing lost. moq-video's MediaCodec encoder and decoder
    looked for their output only when the next frame went in. So every picture
    was 33 ms late on each side, and the last one before a camera change came
    out after it: a jump in the timeline of 0.8 s received within 33 ms, which
    is what a skipped group looks like. Both now wait up to 20 ms for what
    they were just given (moq fork `c767ecfd4`).

    On a Galaxy Tab S6 Lite at 720p, median and 90th percentile: encoder 8 and
    9-12 ms, decoder 6 and 6-11 ms. Two camera changes 4 s apart in a call
    between two peers there: 360p after them in 2 of 2 runs before, 720p
    throughout in 2 of 2 now, and the same on an emulator.

    Left as it is: a codec that needs more than 20 ms, on a loaded phone, still
    keeps the last picture before a camera change. Collecting between frames
    would cover it, at the price of a change to both forks' loops. And
    `SlideDown` still times a frame when its decoder gives it back, unlike the
    forward report (item 37): a phone that decodes too slowly should get a
    smaller picture.

39. **A weak link sent the voice back and forth between two codecs**
    (2026-12-28). A call can offer Opus with LiquidCodec beside it. The
    listener moves to the cheap one when the link is constrained, and went
    back after 10 good seconds. On a link with room for LiquidCodec but not
    for Opus, those seconds are good because of the switch: it went back,
    lost words, and left again, for as long as the call lasted. Now each
    return that fails within 60 s doubles the wait before the next, up to
    80 s; a link that held longer starts at 10 s again (`Policy`,
    `a_return_that_fails_again_soon_waits_longer_for_the_next`). Voice only
    through a relay capped at 64 kbps each way, 3 minutes, two calls each:

    | per side | codec changes | dropouts | total |
    | --- | --- | --- | --- |
    | 10 s every time | 18-21 | 52-59 | 12.7-21.6 s |
    | doubling | 7 | 18-33 | 5.4-7.2 s |

    Left as it is: most of the rest falls in the first seconds of a weak
    spell, before the switch. LiquidCodec from the start had no dropouts at
    40, 64 or 96 kbps; Opus from the start had about 0.4 s in 45 s at 96 kbps,
    where nothing asks for the switch, and none at 1.2 Mbps.

40. **After a dropout the voice is late: two fixes measured, neither taken**
    (2026-12-29). When the link comes back, what it held back lands at once:
    Opus calls run 140-250 ms later than before the dropout for 2-4 s, until
    `CatchUp` (item 30) has skipped enough quiet audio. Lab: voice only, real
    speech, one-minute calls, both ends averaged, change against today's build
    with a 90% CI by call.

    **moq #14866** (upstream, 2026-12-28) stops concealing the first 100 ms of
    a loss longer than the decoder waits for, and lets the subscription's wait
    fall by the codec's warm-up once it has played that far. For Opus the
    second part takes 80 ms off every `DecodeWait`, whose values were tuned
    with those 80 ms on top.

    | link | pairs of calls | silence, ms a minute | delay, ms |
    | --- | --- | --- | --- |
    | dropouts (`-fades`, `--outage` 0.5-1.5 s) | 32 | −182 [−299, −54] | −3 [−6, +1] |
    | the same again, two of them relayed | 16 | −343 [−574, −144] | −3 [−9, +3] |
    | `congested-cellular` | 8 | −1887 [−2669, −1120] | −61 [−87, −37] |
    | `slow-3g` | 10 | −322 [−1113, +337] | +6 [−30, +37] |
    | `weak-4g` | 20 | +443 [+1, +925] | −1 [−13, +11] |

    (The lossy links without jitter; four pairs each of `congested-cellular`
    and `weak-4g` with their own.)

    It doesn't cure the lateness, and on `weak-4g` a few calls had silences of
    a second or more (the median call didn't change): the link that got worse
    the last time the wait was cut (`DecodeWait`'s Regression Zone). Giving
    Opus the 80 ms back on every link was worse on the dropouts, +210
    [+18, +462], and `weak-4g` was no better with it (+809 [+9, +1697], 8
    pairs), so the shorter wait may not be the cause. The fix comes with the
    next moq update; settle this then.

    **`CatchUp` sooner** (a 100 ms window for 3 s after a dropout longer than
    the target) on top of that: −13 ms of delay on the dropouts, +34 ms on
    `congested-cellular`, nothing on the others, no less silence. Not worth a
    change there. Starting on
    the newest audio instead, and dropping the rest, lost about 330 ms of
    speech a minute.

    LiquidCodec: no difference found. Not tried on phones.

    Two traps for the next comparison:

    - **Start order counts.** Of the calls the runner starts together, the
      first had less silence, also against the same code (LiquidCodec, 8 of 8
      pairs, 127 ms). Rotate the order.
    - **Netem's loss isn't seeded**, so two builds never lose the same packets.
      Four `weak-4g` calls each said nothing; use 15 or more. `--fade-seed` and
      `--outage` do repeat.

Not doing now (deliberately): SVC/temporal layers (simulcast rungs suffice),
opus-RED (FEC first), MPTCP/multipath QUIC (transport work, revisit after 2),
MOS scoring beyond a simple E-model R-factor approximation.

## D. Use the stack; own the delta

Strategy: adopt the MoQ stack for everything it provides — do not rebuild it —
and investigate the areas that matter to human↔human calls but not to a
live-streaming project, where nothing is addressed or nothing is modern yet.

### Already modern upstream (use as-is, verified in sources)

- ~~**BBR3** congestion control for media publishers (deliberately replacing
  iroh's CUBIC default — `iroh-live/src/util.rs`).~~ Not kept: BBR3 paces an
  app-limited call far below the link; every idfon endpoint uses CUBIC
  (item 22).
- **Capacity estimate on the wire** (`delivery_bps` / PROBE) plus
  `NetworkSignals` with honest freshness semantics (per-path `min_rtt`,
  `rtt_samples`, goodput vs estimate as lower/upper bounds).
- **Receiver rendition adaptation** with hysteresis, probes, emergency drops
  (`adaptive.rs`) — the video ABR loop is done.
- **Delivery model**: single-frame groups over unreliable QUIC datagrams (no
  head-of-line blocking; loss is dropped, not retransmitted) + reliable streams
  for larger groups, with skip-stalled-group semantics on the consumer side.
- **Dynamic catalog**, mid-stream `set_bitrate`, Opus `fec`/`dtx`/frame-duration
  knobs.
- **Per-frame timeline instrumentation** (`moq-media/src/stats.rs`: receive /
  decode / playout-release wall times, audio and video playout lag, EMA + ring
  buffers for a debug overlay).

### The delta — ours to investigate/build (ordered)

1. **Conversational latency budgets end-to-end** (investigate; feeds C1).
   Their world targets streaming latency; ours is ITU-T G.114 conversational:
   < 150 ms one-way glass-to-glass, audible-gap < 200 ms. Nothing measures the
   full chain (capture → encode → wire → decode → playout) as one budget.
   Combine their `stats.rs` Timeline with our `ListenStats` and instrument both
   app ends; decide where the budget is currently spent.
2. **Handover gap length, not handover existence** (investigate; sharpens C2).
   iroh path selection + relay fallback exists; the call-relevant number is the
   gap duration across Wi-Fi↔cellular. Sub-questions: how fast the selected
   path switches when the interface dies (make-before-break or not); whether
   the receive side skips to live after the gap (the audio consumer "skips what
   it already has" — verify video); how long BBR3 takes to re-find the rate
   after a multi-second blackout (post-idle startup undershoot is a known BBR
   behavior). Blackhole profile in the C6 harness answers all three.
3. **A/V sync lock** (build; new). `stats.rs` tracks audio and video playout
   lag *separately*; nothing locks them to one another at render. Lip-sync
   tolerance is roughly: audio may lead video ≤ 45 ms, video may lead ≤ 125 ms
   (ITU-R BT.1359-1). Ours to implement at playout (video slaved to the audio
   clock) and to measure in the quality record.
4. **Audio adaptation loop** (build; C5 + C3). `adaptive.rs` is video-only;
   the bitrate knob has a driver now (C5 landed 2026-10-28); `fec`/`dtx` are
   policy-only flips. The policy layer (B2) supplies the rest — no new
   mechanism.
5. **Quality persistence and summary** (build; C1). `stats.rs` is a live
   overlay (EMA + sparklines); the per-call record folds and logs at hangup
   (C1 landed) and both shells now file it per thread — one JSON per peer
   beside the chat, shown in that thread by `/health-check` (iOS and mac,
   2026-11-04). Nothing computes an R-factor/MOS-style score or trends across
   releases yet; that is ours.

   **Verification of the card.** `ios/Checks/HealthCardCheck` runs on the host
   (Mac Catalyst, no simulator): decode, the one-line summary, the rendered
   picture, and which record a post reads (`live` mid-call, `stored` after
   hangup). `crates/idfon-media`'s `record_json_shape_is_the_shell_contract`
   pins the JSON field names the shells decode, and `crates/iroh-c-ffi`'s
   `live_call_serves_a_health_record_midcall_and_at_hangup` calls between two
   in-process endpoints (publish → subscribe, the entry the shells use) and
   asserts the live read, the folded report, and the read-and-clear hand-off.
   On device, `-healthcheck <peer-ref> [delaySeconds]` posts the card through
   the same path a typed `/health-check` reaches and logs
   `idfon-auto: healthcheck <live|stored>: <summary> peer=<id>`;
   `-hangup <seconds>` ends a running call so the stored-file leg can run
   without taps. The mac app takes `-healthcheck <peer-ref>` too. A picture
   row shows a thumbnail (mac: full size on hover); tap/Show shares the file.
6. **Own-edge relay quality** (investigate; new). They run on n0's public
   relays; we run `idfon-edge`. Verify how iroh selects relay paths, whether
   our edge is preferred/usable mid-call, and how direct→relay fallback reads
   in stats (their per-path `min_rtt` already avoids the "relay reads as a
   permanent queue" trap — confirm it fires in our topology).
7. **Redundancy level check before adding any** (investigate). In-band Opus
   FEC is available; modern WebRTC favors opus-red (RFC 2198) on top; on the
   datagram path there is no NACK/RTX. Decide by measurement on the C6 loss
   profiles — do not stack redundancy mechanisms speculatively.
8. **Upstream drift** (housekeeping, low). Frando/moq `iroh-live-3` branch +
   pinned `iroh-live` rev are moving targets; decide pin-vs-patch-vs-upstream-
   contribute before delta work accumulates private patches.

### Session findings (2026-10-28) — items D3, D6, D7, D8 investigated

**D3 A/V sync — implemented.** New `crates/iroh-c-ffi/src/av.rs`: a sync clock
anchored at every audio `playback.write` (media pts → wall time `now +
buffered()`, trim-adjusted), and a gate in `video_loop` before
`render.present`: early frames wait for the audio clock, frames > 250 ms late
are dropped, a > 250 ms-future anchor (audio stall) presents immediately.
(Changed 2026-12-02: waits are capped at 250 ms and late frames show; see
"A/V gate without a cliff".)
No audio leg = old behavior. 5 unit tests cover the decision table. Skipped:
the asymmetric BT.1359 bias (aligned is inside both tolerances); periodic
re-anchor drift correction (anchors update every 20 ms anyway).

**D6 Own-edge relay — verified, gap found.** The call media plane cannot use
our relay today: `Endpoint::bind(presets::N0)` is hard-coded at the three
iroh-c-ffi media/video sites (media.rs:1329/1532/1568) and inside iroh-live's
`Live::from_env` itself; only the daemon transport honors
`IDFON_RELAY_URLS` (idfon-core/src/transport.rs) and the FFI
`EndpointConfig.relay_mode` is just `Disabled | Default` — there is no
surface on iOS/macOS to point calls at idfon-edge. All calls fall back to n0's
rate-limited public relays. Fix = extend the FFI relay config with a custom
relay map + app config surface, and thread it into the media endpoints.
Direct→relay fallback in stats is handled correctly upstream (per-path
`min_rtt` resets on path change — verified in their tests).

**D7 Redundancy — measured 2026-10-28 (Phonon speech, codec-level harness).**
Mechanism check first: DTX works end-to-end as-is (encoder `dtx: true`;
decode preserves activity through loss) — **enabled on both call sites
2026-10-28** (C3's DTX half shipped; FEC half gated on decode-side recovery).
**In-band Opus FEC buys nothing today**: at a hole the decode consumer
flushes the held tail and decodes the *next* packet normally; nothing calls
`opus_decode(..., decode_fec=1)` for the lost frame, and there is no PLC
either — a hole becomes silence at playout.

Measured (`scripts/opus-loss-fixture.sh` renders 16 s Phonon speech at 24 kHz
mono; `tests/opus_redundancy.rs` encodes 32 kbps/20 ms and injects frame
loss; segSNR vs clean decode, clamped [-10, 45]; hole_ms = active reference
audio replaced by silence):

| profile | none (today) | plc | fec + LBRR recovery | red (sim. RFC 2198) |
| --- | --- | --- | --- | --- |
| 2% random | 39.0 dB / 240 ms holes | 36.7 / 0 | 43.1 / 0 | 45.0 / 0 |
| 5% random | 35.2 / 440 ms holes | 30.3 / 0 | 41.6 / 0 | 45.0 / 0 |
| 10% random | 29.8 / 780 ms holes | 21.6 / 0 | 38.0 / 0 | 41.2 / 0 |
| burst 3% | 43.8 / 60 ms | 43.3 / 0 | 44.1 / 0 | 43.3 / 0 |
| blackhole 240 ms/3 s | 38.2 / 740 ms | 36.5 / 120 ms | 38.7 / 100 ms | 37.2 / 100 ms |

Wire cost measured: **fec = 1.0×** (LBRR is paid from inside the bitrate
budget), red = 2.0×.

**Decision: PLC + in-band FEC recovery, no red.** PLC is mandatory and free
(0 holes at random loss; its segSNR reads low because a concealment frame is
a plausible-but-wrong waveform — continuity is the perceptual win, and codec
PLC is what every real receiver runs). FEC recovery is the redundancy level
to add: same wire cost as today, quality near the red tier at ≤5% loss. Red
is rejected: 2× the bytes for +3–4 dB over FEC. Nothing reaches into
multi-frame blackholes beyond PLC's decay to silence (~100 ms residual) —
that is the handover-gap work (C2/C9), not redundancy.

Spec for the decode-side work (#39): at a detected hole, first try
`opus_decode(next_packet, decode_fec=1)` to recover the lost frame (needs
encoder FEC on — C3's other half), else `opus_decode(NULL)` PLC, in
moq-audio's consumer; contribute upstream to moq main per D8. **Filed as
moq-dev/moq#7130 (draft, 2026-10-28)**; the same change rides our pins on
donpark/moq branch `loss-recovery-0.0.23` (based on Frando `iroh-live-3`)
until that merges. Encoder side (#24): enable FEC with a **modest bitrate
bump (~32→36–40 kbps/channel)** —
LBRR is paid from inside the budget at fixed bitrate, so flat-rate FEC trades
a little primary quality for recovery (hidden behind the clean-pass SNR
clamp in the table above).

Verified against libopus source and docs (2026-10-28): `decide_fec` refuses
LBRR unless `useInBandFEC && packetLossPercentage > 0` and the rate clears a
per-bandwidth threshold (confirming the half-wired-knob finding), and never
codes it on CELT-only frames (SILK/hybrid only). Two knobs worth knowing:
a loss hint above 5% makes the encoder *narrow bandwidth* to fit LBRR when
the rate is short (our 10% hint is aggressive on starved links), and the
decoder-side contract (`opus.h`): for PLC/FEC recovery `frame_size` must be
exactly the missing duration "otherwise the decoder will not be in the
optimal state to decode the next incoming packet" (what `conceal_len` gives
us), and a packet without FEC data "is decoded as if it were lost" (one
call covers both).

**Stereo + FEC couples the channels (measured 2026-10-28).** With FEC on,
`decide_fec`'s own comment delivers the mechanism: above a 5% loss hint it
"decreases the bandwidth until it can enable FEC", and narrowed-band stereo
coding falls into coupled/intensity stereo, which leaks the channels into
each other (the stereo roundtrip test's 5:1 separation fails intermittently,
more under load; 6/6 clean with FEC off). The 48 kbps/ch floor hid the
common case but not every frame. Policy: **FEC is a mono-voice feature**
(flip it with the stereo step, see B2.4); stereo keeps the image.

### D7.1 The redundancy option space (DRED and beyond)

With libopus 1.5/1.6 there are now four redundancy mechanisms, and the
stereo step no longer has to mean "no recovery" (user framing, 2026-10-28):

| mechanism | stereo-safe | wire cost | needs | recovers |
| --- | --- | --- | --- | --- |
| in-band FEC (LBRR) | **no** (couples channels) | ~0 (steals the budget) | any libopus; **shipped** (mono resilience mode) | 1 frame |
| **DRED** (deep redundancy) | **yes** (additive payload; the primary is coded normally) | rate-controlled, ~0.3×(bitrate−20 kbps) at loss hint 10 | libopus **1.5+**; **shipped** (1.6.1, stereo quality mode) | up to **1 s** |
| transport-layer FEC (parity over the datagram groups) | yes (codec-independent, covers video too) | 10–30% parity | nothing (codec-independent) | one parity block |
| duplication / RFC 2198 red | yes | 2× audio | nothing | 1 frame |

Verified facts (opus-codec.org 1.5 demo, `opus_defines.h`, `opus.h`):
DRED is set with `OPUS_SET_DRED_DURATION` (max 10-ms redundant frames),
decodes through its own `opus_dred_*` state, **composes with LBRR**
("quality approaches that of the no-loss case"), older decoders ignore the
payload, and it is **not yet standardized** (1.5 and 1.6 payloads may
differ: both ends must pin the same libopus generation). Deep PLC is free
on top (decoder-only).

Design shape: one **redundancy mode** in the media profile (B2),
`off | inband | dred | transport`, chosen by the ladder and the call mode
(C11), same seam as the FEC flip. Shipped 2026-10-30 first as the two-flag
approximation of that mode split (`Settings::fec` + `Settings::dred`,
flipped together by the stereo step), then the same day as the full knob
`media_audio_set_redundancy(mode)`. No app called that knob and it was removed
2026-11-30: `media_audio_set_fec` is the one entry, the ladder's stereo step
(`on` → `inband`, `off` → auto). Since 2026-12-20 the mode lasts while a
call is open: the last call's close sets it back to auto, so a shell that
sets it only on a re-publish no longer builds the next call on it. The auto split gives the audio of
any **video call** to DRED (user ruling 2026-10-30): video is the shed
rung, its audio must survive it.

- mono voice: `inband` (shipped, the measured win).
- stereo/quality calls: `dred` — **shipped**: the stereo step keeps
  recovery without touching the image, and the 1 s span covers handover
  blackholes that no frame-level mechanism reaches. Stereo rates (≥ 96 kbps)
  afford DRED's chunk budget; mono resilience rates do not (see below).
- `transport` as the codec-independent floor — **shipped 2026-10-30**, since
  removed with the old fork (the recovering decoder covers bursts with DRED).
  As it was, on the audio track: `moq_audio::parity` puts one XOR parity block per window
  of encoded packets on a `{track}.parity` sidecar (window 4, ~25% wire),
  so a receiver that misses one packet of a block rebuilds it exactly —
  codec-independent, and the one redundancy that spans holes longer than
  the codec's cover. Blocks close a window of packets past the loss (the
  "parity block latency"); the consumer waits on the sidecar for it, a cost
  holes alone pay. Video wiring is deliberately out (user ruling 2026-10-30):
  video sheds first, so it needs no DRED equivalent and the parity spend
  belongs to audio.
- `off` for recorders and anything that must show holes as sent (shipped:
  the recording path sets neither flag).

**Codec-version caveat (updated 2026-10-30).** The build now runs libopus
**1.6.1** (`opusic-sys`, vendored C): the fork's moq-audio codec backends
and `recover` moved off the 1.3.1 `unsafe-libopus` transpile (branch map in
`moq-fork.md`). DRED is wired end to end: `Settings::dred` embeds up to
`DRED_COVER` (120 ms), `Decoder::recover(next, frames_to_next)` rebuilds
each lost frame in `opus_demo` order (LBRR at the boundary frame, DRED at
the frame's offset, then concealment), family 0 decoding through the plain
Opus decoder so recovery keeps prediction continuity. Measured
(2026-10-30, stepped tones): DRED beats concealment 1.1–1.8×, the margin
thinning with depth (older latents are quantized coarser); the DRED chunk
budget is rate-controlled (`compute_dred_bitrate`) and the codec **drops
DRED entirely below ~2 chunks affordable** (~48 kbps at loss hint 10) —
exactly why the mode split above gives DRED to stereo rates and LBRR to
mono resilience. Both ends must pin the same libopus generation (DRED
payloads are not standardized). Still open: a device CPU measurement of
the DRED encoder before shipping it on iPhone, and the upstream moq PR for
the loss-recovery/parity stack (board task; branch map in `moq-fork.md`). The blackhole row above is likewise no longer a
1.3.1 result: on 1.6.1, DRED is the remedy for handover blackholes and
deep PLC upgrades the PLC tier for free.

**D8 Upstream drift — updated 2026-10-30.** The 2026-10-28 "stay pinned to
Frando" decision was superseded by upstream's history rewrite: moq-dev/moq
now carries two living, unrelated lines — `release` (our lineage; the
crates.io releases are cut from it, and iroh-live builds against those)
and a re-rooted `main`. We moved to `donpark/moq@loss-recovery-release`
(= `origin/release` + our loss-recovery/FEC/BitrateControl/codec patches)
and iroh-live `dd80d44e` (`main`, #73 "build against the released moq crates").
Branch map, the git-source unification rules, and the update procedure live
in `moq-fork.md`. Decision stands: keep the git pins (reproducible builds);
route delta work upstream so it survives the consolidation; review pins
monthly and before any media-plane feature work.

## Rebuild scope

Changes here touch `crates/idfon-media`, `crates/idfon-live-media`,
`crates/iroh-c-ffi` → Rust workspace + `libiroh_c_ffi.dylib` + both apps
(`docs/build.md`). Test harness work (items 1, 6) is headless-Rust-only.
The A/V sync gate (2026-10-28) touched `crates/iroh-c-ffi` only → rebuild the
dylib + both apps.
