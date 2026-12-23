//! Diagnostics envelope (`IDFON-DIAG/1`).
//!
//! The app ships diagnostic events to a monitor peer as ordinary messages.
//! The 2026-10-23 wake saga taught the shape: iroh was the only channel that
//! never failed, and remote log access was the binding constraint. Events are
//! batched (a wake burst is a storm — the 403 register loop produced hundreds
//! of lines) and bounded like the other envelopes: a report must not be able
//! to grow without limit.
//!
//! Like the artifact envelopes this rides in message text, so no
//! protocol-version bump is needed. The protocol persists nothing: the
//! monitor decides where the events land (today the daemon's message log,
//! `idfon events`; a filing agent is the follow-up).

use serde::{Deserialize, Serialize};

pub const DIAG_PREFIX: &str = "IDFON-DIAG/1\n";

/// One diagnostic event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagEvent {
    /// Unix milliseconds at the event.
    pub ts_ms: u64,
    /// Stable event name, e.g. "push.update", "register.result", "wake".
    pub kind: String,
    /// Free-form facts about the event (per-ref HTTP results, config, …).
    #[serde(default)]
    pub detail: serde_json::Value,
}

/// One batch of events from one device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagReport {
    /// The sending device: identity id or endpoint id.
    pub device: String,
    /// The app's build stamp (what the field actually runs).
    pub build: String,
    pub events: Vec<DiagEvent>,
}

pub fn decode_diag(text: &str) -> Option<DiagReport> {
    let body = text.strip_prefix(DIAG_PREFIX)?;
    serde_json::from_str(body).ok()
}
