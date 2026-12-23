//! Provider seam for the voice side-channel (epic #17, phase P1).
//!
//! The voice service turns agent text into speech and caller speech into
//! signed user turns, but it never owns content: **the service boundary is
//! text** (`docs/voice-side-channel.md`). This crate is the interchangeable
//! engine seam behind that boundary — STT, TTS, and endpointing — so the
//! cascade can swap Apple-native, model-based, and cloud providers without
//! touching the channel or any agent (`F3`/`N3`).
//!
//! Shape:
//!
//! - [`VoiceEngine`] is a stateless factory (`Send + Sync`, `&self`) so one
//!   instance can be shared per host instead of one process per holder (N3).
//! - A streaming session is a boxed [`SttSession`], [`TtsSession`], or
//!   [`Endpointer`]. Sessions hold per-call state; the engine does not.

use anyhow::Result;

#[cfg(feature = "apple-ffi")]
pub mod apple_ffi;
pub mod bargein;
#[cfg(feature = "gateway")]
pub mod cartesia;
#[cfg(feature = "gateway")]
pub mod deepgram;
pub mod echo;
#[cfg(feature = "gateway")]
pub mod elevenlabs;
#[cfg(any(feature = "gateway", feature = "apple-ffi"))]
mod endpointer;
pub mod g2p;
#[cfg(feature = "gateway")]
pub mod gateway;
#[cfg(feature = "gateway")]
mod http;
#[cfg(feature = "gateway")]
pub mod process;
#[cfg(feature = "gateway")]
pub mod providers;
pub mod stream;
pub mod turns;
pub mod wav;

pub use bargein::{is_backchannel, is_cancellable};
pub use echo::EchoSuppressor;
pub use g2p::{normalize_for_speech, number_token_to_words};
pub use stream::{ClauseBatcher, DeltaKey, EnvelopeStripper, MessageDelta, StreamingSpeaker};
pub use wav::write_pcm_wav;

/// PCM layout shared by every engine and the media plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioFormat {
    /// GPT-Live and the existing call path use 24 kHz mono s16le.
    pub const PCM_24K_MONO: Self = Self {
        sample_rate: 24_000,
        channels: 1,
    };
    /// Caller recordings and the media plane use 48 kHz mono.
    pub const PCM_48K_MONO: Self = Self {
        sample_rate: 48_000,
        channels: 1,
    };

    pub fn bytes_per_sample(&self) -> usize {
        2
    }

    pub fn frame_bytes(&self) -> usize {
        self.bytes_per_sample() * self.channels as usize
    }
}

/// One STT result. `Partial` is replaceable and never enters agent context;
/// only `Final` is acted on (F2/F7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEvent {
    Partial(String),
    Final(String),
}

/// endpointing transition (F3). Exactly one endpointer is authoritative per
/// topology; the non-authoritative one may only feed barge-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointEvent {
    SpeechStarted,
    SpeechEnded,
}

/// A run of interleaved s16 samples ready for playback or wrapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmChunk {
    pub format: AudioFormat,
    pub samples: Vec<i16>,
}

impl PcmChunk {
    pub fn silence(format: AudioFormat, samples: usize) -> Self {
        Self {
            format,
            samples: vec![0; samples],
        }
    }
}

/// Streaming speech-to-text for one listening session.
pub trait SttSession: Send {
    /// Feed interleaved s16 PCM in the session's format; return any events the
    /// provider produced (zero or more partials, at most one final per turn).
    fn push(&mut self, pcm: &[i16]) -> Result<Vec<TranscriptEvent>>;
    /// End the current utterance **without ending the session**, returning any
    /// buffered final text. Used when an authoritative endpointer (not the
    /// provider's own VAD) closes a turn. Defaults to [`finish`] for providers
    /// that cannot separate the two.
    fn flush(&mut self) -> Result<Option<String>> {
        self.finish()
    }
    /// Flush provider state at end of call; returns a trailing final if any.
    fn finish(&mut self) -> Result<Option<String>>;
}

/// Streaming text-to-speech for one speaking turn.
///
/// The caller feeds agent **deltas** (F11); the session batches them to
/// clause/sentence boundaries and returns PCM as it becomes available.
pub trait TtsSession: Send {
    fn push_text(&mut self, delta: &str) -> Result<Vec<PcmChunk>>;
    /// Flush any buffered text; returns the remaining audio.
    fn finish(&mut self) -> Result<Vec<PcmChunk>>;
}

/// End-of-turn detector for one listening session (F3).
pub trait Endpointer: Send {
    /// Feed the same PCM the STT session sees; report a transition if any.
    fn push(&mut self, pcm: &[i16]) -> Result<Option<EndpointEvent>>;
    fn reset(&mut self);
}

/// A callback for audio produced asynchronously by a streaming TTS provider.
/// The backend forwards each chunk straight to the return leg, so speech can
/// start before the reply finishes synthesizing.
pub type AudioSink = std::sync::Arc<dyn Fn(PcmChunk) + Send + Sync>;

/// The provider seam: a stateless, shareable factory for the three sessions.
///
/// One engine per host (N3); sessions are cheap per-call values. Implementors
/// choose the provider family (Apple-native, model-based, cloud); the seam
/// deliberately exposes no provider-specific types.
pub trait VoiceEngine: Send + Sync {
    /// Stable provider id for logs and the model registry.
    fn name(&self) -> &str;
    fn stt(&self, format: AudioFormat) -> Result<Box<dyn SttSession>>;
    /// `voice` is the provider's own name for a voice.
    fn tts(&self, voice: &str, format: AudioFormat) -> Result<Box<dyn TtsSession>>;
    fn endpointer(&self, format: AudioFormat) -> Result<Box<dyn Endpointer>>;

    /// Like [`tts`](Self::tts), but the returned session may push audio to
    /// `sink` as a provider streams it, returning nothing from `push_text`.
    /// Default: ignore the sink (batch providers return chunks as before).
    fn tts_with_sink(&self, voice: &str, format: AudioFormat, _sink: AudioSink) -> Result<Box<dyn TtsSession>> {
        self.tts(voice, format)
    }
}
