# Media adapter seam

> Design note. Status: **slice #1 landed; in-memory render is the default on
> the iOS/mac shells** (trait seam + FFI callback; device verification
> pending). This describes the interface boundary that lets idfon keep media
> processing native-but-modular: capture, codec, and render are supplied by
> the platform shell (or a bundled fallback), while idfon owns the seam and
> the transport/session logic.

## What shipped

- `crates/idfon-media/src/seam.rs`: `AudioCapture` / `VideoCapture` /
  `VideoRender` / `AudioPlayback` traits, `AudioInput`, and bundled
  `FileAudioCapture` / `FileVideoCapture` / `DeviceAudioCapture`.
- `idfon-media` call sites route through the seam (`live.rs`, `video.rs`).
- `iroh-c-ffi` capture adapters (`ShellAudioCapture`, `ShellVideoCapture`)
  route `start_live`; the render loop hands decoded frames to the shell's
  callback (`CallbackRender`), and `media_video_start` fails without one. The
  `DiskRender` fallback that wrote `video-frame.jpg` was removed 2026-12-01
  along with its last user, the retired desktop shell.
- New FFI: `media_video_set_render_cb(call, ..)` / `media_video_clear_render_cb(call)`
  (`CallbackRender` hands decoded RGBA straight to the shell; `len == 0` = clear;
  one renderer per call), and `media_audio_set_playback_cb` (decoded
  interleaved f32 PCM to the shell; one per process, every call's legs mixed
  into it). The live subscribe path picks the shell
  playback callback when registered, else the bundled `DevicePlayback` (moq
  output device). The capture pushes (`media_audio_push_frames`,
  `media_video_push_frame`) are per device too and fan out to every focused
  call whose send switch is on (`crates/iroh-c-ffi/README.md`, "Calls").
- Audio playback is paced: `seam::PacedPlayback` is the real jitter buffer a
  shell playback adapter needs (the per-frame adapter without one crackled and
  was reverted; keep the buffer or do not bring the callback back). iOS
  registers `AudioPlaybackSink`, which renders on `AudioIO`'s playback bus —
  the VoiceProcessingIO echo reference (docs/audio-media.md). macOS keeps
  the bundled device.
- iOS/mac Swift register the callback unconditionally and render frames in
  memory. **Device-tested** (2026-10-18:
  iPhone ↔ mac video calls, live video both ways; camera-off clear and
  rotation cases not separately reported).

## Motivation

idfon already does the right thing for Apple camera capture: Swift pushes
frames over the FFI (`media_video_push_frame`) and Rust encodes/publishes.
The adapter pattern exists, it just is not named or uniformly applied. The
remaining bundled-device paths and the decoded-video path still route through
iroh-live/moq types directly.

The problem is not "native code is bad." Native is correct for QUIC, crypto,
discovery, codecs, and media devices. The problem is that the *interface* to
those native facilities currently lives in upstream crate types
(`moq_media::publish::AudioSource`, `VideoSource`) rather than in idfon. When
moq changes, every shell changes.

## Current bindings (the ledger)

| Current binding | Location | Intended adapter |
|---|---|---|
| `AudioSource::Device(… capture::Source::Microphone(None))` (default input) | `crates/iroh-c-ffi/src/media.rs` (`start_live`) | `DeviceAudioCapture` |
| `AudioSource::Frames { audio_stream(queue) }` (shell push) | `crates/iroh-c-ffi/src/media.rs` | `ShellAudioCapture` — already adapter-shaped |
| `AudioSource::Frames { AudioFile }` | `crates/idfon-media/src/live.rs` | `FileAudioCapture` (bundled, stays) |
| `VideoSource::Frames(video_stream())` (shell push) | `crates/iroh-c-ffi/src/media.rs` | `ShellVideoCapture` — already adapter-shaped |
| `VideoSource::AnnexB(stream)` | `crates/idfon-media/src/video.rs` (`annexb_source`) | `FileVideoCapture` (bundled, stays) |
| `broadcast.audio().set_with(..)` / `video().set_renditions(..)` | `media.rs`, `live.rs`, `video.rs` | behind `audio_source()` / `video_source()` |
| `moq_audio::capture::devices()` / `playback::devices()` | `crates/iroh-c-ffi/src/media.rs` | `AudioCapture::devices` / `AudioPlayback::devices` |
| `PLAYBACK_CONTROL` volume | `crates/iroh-c-ffi/src/media.rs` | `AudioPlayback::set_volume` |
| `AudioConsumer::read()` → `write_wav` | `crates/idfon-media/src/live.rs` (`record_remote`) | decode bundled; live sink becomes `AudioPlayback::play` |
| `track.recv()` → RGBA → shell render callback | `crates/iroh-c-ffi/src/video.rs` | `CallbackRender::present` (done) |
| `track.recv()` → re-encode → file | `crates/idfon-media/src/video.rs` (`record_video_track`) | stays (headless recording, not render) |

The FFI push entry points (`media_audio_push_samples`,
`media_video_push_frame`) already are the platform capture adapter. The trait
just gives them a name and routes the device/playback/render paths through
the same shape.

## Proposed seam (owned by idfon)

```rust
use moq_audio::{Format, Frame as AudioFrame};
use moq_video::Frame as VideoFrame;
use n0_future::boxed::BoxStream;

#[derive(Clone, Copy)]
pub struct AudioInput { pub format: Format, pub sample_rate: u32, pub channels: u8 }

/// Capture: shell (or bundled fallback) produces frames the publisher ingests.
pub trait AudioCapture: Send + Sync {
    fn input(&self) -> AudioInput;
    fn frames(&self) -> BoxStream<AudioFrame>;
}
pub trait VideoCapture: Send + Sync {
    fn frames(&self) -> BoxStream<VideoFrame>;
}

/// Render/playback: shell consumes decoded frames.
pub trait AudioPlayback: Send + Sync {
    fn input(&self) -> AudioInput;
    fn play(&self, frame: AudioFrame);
    fn set_volume(&self, volume: f32);
}
pub trait VideoRender: Send + Sync {
    fn present(&self, frame: VideoFrame);
}

/// The only place that knows moq's source enum.
pub fn audio_source(c: &dyn AudioCapture) -> moq_media::publish::AudioSource { /* … */ }
```

Rule: `moq_media::publish::{AudioSource, VideoSource}` appear in exactly one
adapter function. idfon code references the traits.

## What stays bundled

- **Opus** encode/decode. No public Opus encoder in AVFoundation/AudioToolbox.
  Either keep libopus bundled or negotiate a platform codec (AAC) per peer.
  This is the one real fork in the road.
- **Container mux/import** (`moq_mux`). Format parsing; no platform equivalent.
- **File sources** (`AudioFile`/symphonia, `VideoSource::AnnexB`). CLI/headless
  paths, not devices.

## Platform facts that constrain the render seam

- Swift shells can render in memory (`CGImage`/`CVPixelBuffer` from raw RGBA,
  `AVSampleBufferDisplayLayer`), but need an FFI callback or a memory-slot
  export to receive frames without disk.
- iOS/mac capture already owns the device, and the receive/render side now
  runs in memory through the render callback.

## Migration order

1. ~~Establish the seam, no behavior change.~~ **Done** (`seam.rs`, adapters,
   routing). Verified with seam unit tests.
2. ~~Swift render adapter.~~ **Done**: iOS/mac register the callback and
   render in memory; the file polling and its `video-frame.jpg` fallback are
   deleted.
3. **Device I/O adapter.** Capture routes through `DeviceAudioCapture`; live
   subscribe plays through the shell playback callback (iOS: `AudioPlaybackSink`
   on the AEC-reference bus) or the bundled `DevicePlayback` (moq output device,
   own thread) when no callback is set. Shell playback is paced through
   `seam::PacedPlayback`'s jitter buffer — the per-frame adapter that crackled
   is not to come back without one. **Device-tested** (2026-10-18: live call
   audio/video, `.voiceChat` mode; call volume normal at unity gain — audio
   and video calls both verified on device).
4. **Codec adapter.** Only if a platform needs it; gated by capability
   negotiation. Opus stays bundled unless the codec fork is taken.

## Verification

- One `FakeRender` that counts `present()` calls: feed N decoded frames,
  assert N presentations. Fails if the render path drops frames or reverts
  to polling.
- The seam must not change wire behavior: existing live-call E2E
  (mac↔iOS) remains the acceptance test per stage.