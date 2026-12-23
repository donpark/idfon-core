//! What the caller may interrupt the agent with (F6,
//! `docs/voice-side-channel.md`, "Barge-in semantics").

const BACKCHANNEL: &[&str] = &[
    "uh-huh", "uh huh", "mm-hmm", "mm hmm", "mhm", "hm", "hmm", "yeah", "yep", "okay", "ok", "right",
];

/// Minimum characters for an utterance to count as a cancellation, not noise.
pub const MIN_UTTERANCE_CHARS: usize = 2;

/// A backchannel/filler the caller said while the agent was speaking.
pub fn is_backchannel(text: &str) -> bool {
    let normalized = text.trim().to_lowercase();
    BACKCHANNEL.contains(&normalized.as_str())
}

/// Whether a barge-in may cancel playback. Never cancels during the
/// `actions.requested → action.result` window, and never for a backchannel or
/// a sub-minimum utterance (F6).
pub fn is_cancellable(text: &str, playing: bool, in_tool_window: bool) -> bool {
    playing && !in_tool_window && text.chars().count() >= MIN_UTTERANCE_CHARS && !is_backchannel(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backchannel_and_tool_window_never_cancel() {
        assert!(!is_cancellable("uh-huh", true, false));
        assert!(!is_cancellable("hmm", true, false));
        assert!(!is_cancellable("x", true, false));
        // A real utterance cancels while playing outside the tool window.
        assert!(is_cancellable("stop that", true, false));
        // Never during tool work, and never when not playing.
        assert!(!is_cancellable("stop that", true, true));
        assert!(!is_cancellable("stop that", false, false));
    }
}
