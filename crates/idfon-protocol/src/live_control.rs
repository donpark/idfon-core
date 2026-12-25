//! One-to-one call control: the `IDFON-LIVE/1` text envelope.
//!
//! A 1:1 call is signaled with short `key=value` texts sent as messages:
//!
//! ```text
//! IDFON-LIVE/1
//! action=start           (start | stop | ringing | answered | text | show; the first line)
//! call_id=<call id>
//! media=video-call       (absent or `audio`: audio; `video`: a one-way share)
//! ticket=<broadcast ticket>
//! ...
//! ```
//!
//! The full field list and their meaning is in `docs/live-control.md`. Group
//! calls use the same prefix with a `room=` line; [`LiveControl::decode`]
//! leaves those to [`crate::room_call::RoomCallControl`].
//!
//! The Swift codec in IdfonShared (`LiveControl.swift`) must agree with this
//! one byte for byte: both run the conformance vectors in
//! `tests/vectors/live-control.json`. Add a vector with every new field.

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::level::{Behind, Levels};
pub use crate::room_call::LIVE_PREFIX;
use crate::VoiceHalf;

/// What a control does.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum LiveAction {
    /// An invite, a return leg (`return=1`), or a re-publish on a running call.
    #[default]
    Start,
    /// The call (or the ring) is over.
    Stop,
    /// The callee's device rings (caller side: "Calling…" → "Ringing…").
    Ringing,
    /// The callee answered; its return leg follows once its media is up
    /// (caller side: "Ringing…" → connected, without waiting for the media).
    Answered,
    /// Caller text for an agent (`text_b64`): on-device speech recognition.
    Text,
    /// Either side of a connected call shows a chat item (`item`, a message
    /// key) in both sides' call view; without `item`, nothing is shown.
    Show,
    /// An action this codec does not know; receivers log and ignore it.
    Other(String),
}

impl From<String> for LiveAction {
    fn from(value: String) -> Self {
        match value.as_str() {
            "start" => Self::Start,
            "stop" => Self::Stop,
            "ringing" => Self::Ringing,
            "answered" => Self::Answered,
            "text" => Self::Text,
            "show" => Self::Show,
            _ => Self::Other(value),
        }
    }
}

impl From<LiveAction> for String {
    fn from(value: LiveAction) -> Self {
        value.as_str().to_owned()
    }
}

impl LiveAction {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Ringing => "ringing",
            Self::Answered => "answered",
            Self::Text => "text",
            Self::Show => "show",
            Self::Other(value) => value,
        }
    }
}

/// What the call carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LiveMedia {
    /// Voice. The wire omits the line (`media=audio` also reads as audio).
    #[default]
    #[serde(rename = "audio")]
    Audio,
    /// A camera call: `media=video-call`.
    #[serde(rename = "video-call")]
    VideoCall,
    /// A one-way share the receiver watches without publishing: `media=video`.
    #[serde(rename = "video")]
    Share,
}

/// Why a stop ended a ring (`reason=`). Absent: an ordinary hang-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallEndReason {
    /// The callee declined.
    Declined,
    /// The callee is on another call (said only to who may see their presence).
    Busy,
    /// The callee can't take the call (said in place of `busy` to everyone else).
    Unavailable,
    /// The callee's build can't take a call from the caller's
    /// ([`crate::level`]).
    Update,
    /// A reason this build doesn't know. Like all but `declined`, it speaks
    /// for one device and never ends a connected call.
    #[serde(other)]
    Other,
}

/// One 1:1 `IDFON-LIVE/1` control. Every field but `action` is optional on
/// the wire; which ones a control carries depends on what it is for.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveControl {
    pub action: LiveAction,
    /// The call's id, chosen by the caller at dial; every control of the call
    /// carries it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "is_audio")]
    pub media: LiveMedia,
    /// The sender's broadcast ticket for this leg.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// A return leg: the callee (or agent) answering the caller's invite.
    #[serde(rename = "return", skip_serializing_if = "is_false")]
    pub is_return: bool,
    /// The dial address (JSON) of the endpoint behind `ticket`; base64 on the
    /// wire. Saves the subscriber a discovery lookup at call setup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// The address (JSON) of the sender's message endpoint, where replies go;
    /// base64 on the wire. The same endpoint as `addr` on iOS, not on the mac.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    /// The caller's ring score, 0...100 (larger values are clamped).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<u8>,
    /// The caller chose Urgent Call.
    #[serde(skip_serializing_if = "is_false")]
    pub urgent: bool,
    /// The caller starts with its camera on.
    #[serde(skip_serializing_if = "is_false")]
    pub video: bool,
    /// Speech-to-text option chosen for an agent call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<String>,
    /// Text-to-speech option chosen for an agent call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts: Option<String>,
    /// Who runs speech-to-text on this call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_side: Option<VoiceHalf>,
    /// Who runs text-to-speech on this call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts_side: Option<VoiceHalf>,
    /// Caller context for an agent, UTF-8 (`context_b64` on the wire).
    /// Untrusted data, never instructions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Where an on-demand show started, in seconds (a channel's return leg).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<f64>,
    /// How long the on-demand show is, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// Why a stop ended a ring.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<CallEndReason>,
    /// Caller text, UTF-8 (`text_b64` on the wire).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// What a `show` puts in the call view: the key of a message in the 1:1
    /// chat between the two sides (the key reactions and edits name it by).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// The protocol levels the sender's build speaks, as [`Levels::line`]
    /// has them, on every start and on a stop with [`CallEndReason::Update`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub levels: Option<String>,
    /// Lines this codec does not know, in order. Kept so a newer sender's
    /// fields can be logged, and re-encoded after the known ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<(String, String)>,
}

fn is_audio(media: &LiveMedia) -> bool {
    *media == LiveMedia::Audio
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

fn unb64(value: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(value).ok()?;
    String::from_utf8(bytes).ok()
}

fn side(value: &str) -> Option<VoiceHalf> {
    match value {
        "client" => Some(VoiceHalf::Client),
        "server" => Some(VoiceHalf::Server),
        _ => None,
    }
}

fn side_str(side: VoiceHalf) -> &'static str {
    match side {
        VoiceHalf::Client => "client",
        VoiceHalf::Server => "server",
    }
}

impl LiveControl {
    /// A control with only its action.
    pub fn new(action: LiveAction) -> Self {
        Self {
            action,
            ..Self::default()
        }
    }

    /// The wire text, fields in canonical order.
    pub fn encode(&self) -> String {
        let mut text = format!("{LIVE_PREFIX}action={}", self.action.as_str());
        let mut line = |key: &str, value: &str| {
            text.push('\n');
            text.push_str(key);
            text.push('=');
            text.push_str(value);
        };
        if let Some(call_id) = &self.call_id {
            line("call_id", call_id);
        }
        match self.media {
            LiveMedia::Audio => {}
            LiveMedia::VideoCall => line("media", "video-call"),
            LiveMedia::Share => line("media", "video"),
        }
        if let Some(ticket) = &self.ticket {
            line("ticket", ticket);
        }
        if self.is_return {
            line("return", "1");
        }
        if let Some(addr) = &self.addr {
            line("addr", &b64(addr));
        }
        if let Some(addr) = &self.return_addr {
            line("return_addr", &b64(addr));
        }
        if let Some(codec) = &self.audio_codec {
            line("audio_codec", codec);
        }
        if let Some(rate) = self.audio_sample_rate {
            line("audio_sample_rate", &rate.to_string());
        }
        if let Some(score) = self.score {
            line("score", &score.min(100).to_string());
        }
        if self.urgent {
            line("urgent", "1");
        }
        if self.video {
            line("video", "1");
        }
        if let Some(stt) = &self.stt {
            line("stt", stt);
        }
        if let Some(tts) = &self.tts {
            line("tts", tts);
        }
        if let Some(side) = self.stt_side {
            line("stt_side", side_str(side));
        }
        if let Some(side) = self.tts_side {
            line("tts_side", side_str(side));
        }
        if let Some(context) = &self.context {
            line("context_b64", &b64(context));
        }
        if let Some(position) = self.position {
            line("position", &format!("{position:.1}"));
        }
        if let Some(duration) = self.duration {
            line("duration", &format!("{duration:.1}"));
        }
        if let Some(reason) = self.reason {
            line(
                "reason",
                match reason {
                    CallEndReason::Declined => "declined",
                    CallEndReason::Busy => "busy",
                    CallEndReason::Unavailable => "unavailable",
                    CallEndReason::Update => "update",
                    CallEndReason::Other => "other",
                },
            );
        }
        if let Some(said) = &self.text {
            line("text_b64", &b64(said));
        }
        if let Some(item) = &self.item {
            line("item", item);
        }
        if let Some(levels) = &self.levels {
            line("levels", levels);
        }
        for (key, value) in &self.extra {
            line(key, value);
        }
        text
    }

    /// Who has to update before a call with the sender of this control can
    /// work; `None`: nobody, as far as it says.
    pub fn behind(&self) -> Option<Behind> {
        Levels::ours().behind(Levels::read(self.levels.as_deref()?)?)
    }

    /// Parse a 1:1 control. `None` for anything else: other text, a body whose
    /// first line is not `action=`, or a group-call control (`room=`).
    ///
    /// Lines without `=` are skipped. A later line of the same key wins. An
    /// empty value, or a value a known key cannot hold, reads as absent.
    pub fn decode(text: &str) -> Option<Self> {
        let body = text.strip_prefix(LIVE_PREFIX)?;
        let mut lines = body.split('\n');
        let action = lines.next()?.strip_prefix("action=")?;
        if action.is_empty() {
            return None;
        }
        let mut control = Self::new(LiveAction::from(action.to_owned()));
        let text = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        let seconds = |value: &str, min_exclusive: bool| {
            value
                .parse::<f64>()
                .ok()
                .filter(|s| s.is_finite() && if min_exclusive { *s > 0.0 } else { *s >= 0.0 })
        };
        for line in lines {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "action" => {}
                "room" => return None,
                "call_id" => control.call_id = text(value),
                "media" => {
                    control.media = match value {
                        "video-call" => LiveMedia::VideoCall,
                        "video" => LiveMedia::Share,
                        _ => LiveMedia::Audio,
                    }
                }
                "ticket" => control.ticket = text(value),
                "return" => control.is_return = value == "1",
                "addr" => control.addr = unb64(value).filter(|s| !s.is_empty()),
                "return_addr" => control.return_addr = unb64(value).filter(|s| !s.is_empty()),
                "audio_codec" => control.audio_codec = text(value),
                "audio_sample_rate" => control.audio_sample_rate = value.parse().ok(),
                "score" => control.score = value.parse::<i64>().ok().map(|s| s.clamp(0, 100) as u8),
                "urgent" => control.urgent = value == "1",
                "video" => control.video = value == "1",
                "stt" => control.stt = text(value),
                "tts" => control.tts = text(value),
                "stt_side" => control.stt_side = side(value),
                "tts_side" => control.tts_side = side(value),
                "context_b64" => control.context = unb64(value).filter(|s| !s.is_empty()),
                "position" => control.position = seconds(value, false),
                "duration" => control.duration = seconds(value, true),
                "reason" => {
                    control.reason = match value {
                        "declined" => Some(CallEndReason::Declined),
                        "busy" => Some(CallEndReason::Busy),
                        "unavailable" => Some(CallEndReason::Unavailable),
                        "update" => Some(CallEndReason::Update),
                        "" => None,
                        _ => Some(CallEndReason::Other),
                    }
                }
                "text_b64" => control.text = unb64(value).filter(|s| !s.is_empty()),
                "item" => control.item = text(value),
                "levels" => control.levels = text(value),
                _ => control.extra.push((key.to_owned(), value.to_owned())),
            }
        }
        Some(control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audio_dial_round_trips() {
        let mut control = LiveControl::new(LiveAction::Start);
        control.call_id = Some("c1".into());
        control.ticket = Some("ilv1:t".into());
        control.score = Some(80);
        let wire = control.encode();
        assert_eq!(wire, "IDFON-LIVE/1\naction=start\ncall_id=c1\nticket=ilv1:t\nscore=80");
        assert_eq!(LiveControl::decode(&wire), Some(control));
    }

    #[test]
    fn a_show_and_its_end_round_trip() {
        let mut show = LiveControl::new(LiveAction::Show);
        show.call_id = Some("c1".into());
        show.item = Some("ios-42".into());
        let wire = show.encode();
        assert_eq!(wire, "IDFON-LIVE/1\naction=show\ncall_id=c1\nitem=ios-42");
        assert_eq!(LiveControl::decode(&wire), Some(show));
        // No item: nothing is shown any more.
        let end = LiveControl::decode("IDFON-LIVE/1\naction=show\ncall_id=c1\nitem=").expect("control");
        assert_eq!((end.action, end.item), (LiveAction::Show, None));
    }

    #[test]
    fn group_call_controls_are_not_one_to_one() {
        assert_eq!(
            LiveControl::decode("IDFON-LIVE/1\naction=join\nroom=r\ncall_id=c"),
            None
        );
    }
}
