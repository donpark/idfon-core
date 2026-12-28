//! The holler's sealed payload (`idfon-holler/1`, idfon-core
//! `docs/chat-envelopes.md` "Holler"): a doorbell that also names the phrase
//! to play, so the recipient's notification extension can play it as the
//! notification's sound with idfon closed.
//!
//! A phrase is a voice message of the sender's that the recipient made a
//! holler; her phone keeps it as a prepared sound file, and tells the
//! sender's phone which ones it has (`IDFON-HOLLER/2` `action=have`). A
//! holler only names one: the edge carries this blob as the sealed payload of
//! an ordinary doorbell and holds no audio. The phrase's digest and text are signed with the sender's
//! account key, like the doorbell's sender id (security review M3), so a
//! contact holding the recipient's doorbell key can't holler as someone
//! else or swap the phrase or its text.
//!
//! Plaintext: `sender (32 bytes: the Ed25519 public key behind the sender's
//! peer id) || sent_at (8, big-endian Unix seconds) || signature (64) ||
//! urgency (1: 1 normal, 2 urgent) || holler id (16, a UUID's bytes) ||
//! phrase id (16, a UUID's bytes) || phrase digest (16: the first 16 bytes
//! of the SHA-256 of the phrase's audio) || text length (1) || text
//! (UTF-8, at most 60 characters, one line) || name (UTF-8, at most 64
//! characters)`. The signature covers [`SIGNED`] `|| SHA3-256(recipient's
//! doorbell key) || sent_at ||` everything after the signature: bound to one
//! recipient, one phrase, one text and one time. It opens for as long as a
//! doorbell does ([`MAX_AGE_SECS`]); the phone decides itself when a holler
//! is too late to play.
//!
//! The daemon seals (`doorbell.seal` with `holler`); the phone and its
//! notification extension open through [`crate::ffi::idfon_holler_open`].

use aws_lc_rs::{digest, signature};

use crate::{copy32, doorbell::MAX_NAME_BYTES, doorbell::MAX_NAME_CHARS, Error};

/// `seal`/`open` info for hollers.
pub const INFO: &[u8] = b"idfon-holler/1";
/// What the sender's signature starts with.
const SIGNED: &[u8] = b"idfon-holler/1 sender\n";
/// How old a holler may be when it opens: a doorbell's two days. The phone
/// plays only fresh ones (two minutes, `HollerPolicy`) and shows the rest as
/// plain notifications.
pub const MAX_AGE_SECS: u64 = crate::doorbell::MAX_AGE_SECS;
/// Longest text a holler carries, in characters.
pub const MAX_TEXT_CHARS: usize = 60;
/// Longest text in bytes (60 characters of up to 4 UTF-8 bytes).
pub const MAX_TEXT_BYTES: usize = MAX_TEXT_CHARS * 4;
/// How far ahead of the recipient's clock a holler may be.
const MAX_SKEW_SECS: u64 = 5 * 60;
const SENDER_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;
const HEADER_LEN: usize = SENDER_LEN + 8 + SIGNATURE_LEN;
/// Urgency, holler id, phrase id, phrase digest, text length.
const FIXED_LEN: usize = 1 + 16 + 16 + 16 + 1;
/// The longest plaintext: the edge's `MAX_SEALED` (1920 bytes sealed)
/// leaves room for 784.
pub const MAX_PLAINTEXT_LEN: usize = HEADER_LEN + FIXED_LEN + MAX_TEXT_BYTES + MAX_NAME_BYTES;

/// The sender's advisory urgency: the recipient's phone decides whether and
/// how it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Normal,
    Urgent,
}

impl Urgency {
    /// 1 normal, 2 urgent: the byte the seal and the C ABI carry.
    pub fn byte(self) -> u8 {
        match self {
            Self::Normal => 1,
            Self::Urgent => 2,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Normal),
            2 => Some(Self::Urgent),
            _ => None,
        }
    }

    /// `normal` | `urgent`, as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Urgent => "urgent",
        }
    }

    /// The urgency `text` names, if any.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "normal" => Some(Self::Normal),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }
}

/// A holler: what the sender seals, and what opens when its signature
/// checks out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holler {
    /// The sender's Ed25519 public key: its peer id's bytes.
    pub sender: [u8; 32],
    /// The name the sender gave. The phone prefers its own name for them.
    pub name: String,
    /// When it was sealed (Unix seconds, the sender's clock).
    pub sent_at: u64,
    pub urgency: Urgency,
    /// This holler's id (a UUID's bytes): the `ref` of its receipts.
    pub holler_id: [u8; 16],
    /// The phrase to play (a UUID's bytes).
    pub phrase_id: [u8; 16],
    /// The first 16 bytes of the SHA-256 of the phrase's Ogg audio: the
    /// phone plays its copy only if it has this one.
    pub phrase_digest: [u8; 16],
    /// The phrase's line of text, for the notification's body.
    pub text: String,
}

impl Holler {
    /// The sender's peer id: 64 lowercase hex characters.
    pub fn sender_id(&self) -> String {
        self.sender.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// Whether `text` can be a holler's text: at most 60 characters (so at most
/// 240 bytes), one line, no control characters.
pub fn is_text(text: &str) -> bool {
    text.len() <= MAX_TEXT_BYTES
        && text.chars().count() <= MAX_TEXT_CHARS
        && !text
            .chars()
            .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
}

/// Seals `holler` to `recipient` (an X-Wing doorbell key), its name cut to
/// 64 characters. `sign` signs with the account key behind `holler.sender`:
/// Ed25519 over the bytes given. Fails for a text [`is_text`] refuses.
pub fn seal(recipient: &[u8], holler: &Holler, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Result<Vec<u8>, Error> {
    if !crate::is_public_key(recipient) {
        return Err(Error("not a doorbell key"));
    }
    if !is_text(&holler.text) {
        return Err(Error("not a holler's text"));
    }
    let name: String = holler.name.chars().take(MAX_NAME_CHARS).collect();
    let body = body(holler, &name);
    let signature = sign(&signed(recipient, holler.sent_at, &body));
    let mut plaintext = Vec::with_capacity(HEADER_LEN + body.len());
    plaintext.extend_from_slice(&holler.sender);
    plaintext.extend_from_slice(&holler.sent_at.to_be_bytes());
    plaintext.extend_from_slice(&signature);
    plaintext.extend_from_slice(&body);
    crate::seal(recipient, INFO, &plaintext)
}

/// Opens a holler with our doorbell `secret` at `now` (Unix seconds). Fails
/// unless it opens, the sender it names signed it (its phrase and text too)
/// for our key, and it is at most two days old (five minutes ahead of our
/// clock at most).
pub fn open(secret: &[u8], sealed: &[u8], now: u64) -> Result<Holler, Error> {
    let recipient = crate::public_key(secret)?;
    let plaintext = crate::open(secret, INFO, sealed)?;
    let not_a_holler = Error("not a holler");
    if plaintext.len() < HEADER_LEN + FIXED_LEN || plaintext.len() > MAX_PLAINTEXT_LEN {
        return Err(not_a_holler);
    }
    let sender = copy32(&plaintext[..SENDER_LEN]);
    let mut time = [0u8; 8];
    time.copy_from_slice(&plaintext[SENDER_LEN..SENDER_LEN + 8]);
    let sent_at = u64::from_be_bytes(time);
    let signature = &plaintext[SENDER_LEN + 8..HEADER_LEN];
    let body = &plaintext[HEADER_LEN..];
    let urgency = Urgency::from_byte(body[0]).ok_or(not_a_holler)?;
    let text_len = usize::from(body[FIXED_LEN - 1]);
    if text_len > MAX_TEXT_BYTES || body.len() < FIXED_LEN + text_len {
        return Err(not_a_holler);
    }
    let text = std::str::from_utf8(&body[FIXED_LEN..FIXED_LEN + text_len]).map_err(|_| not_a_holler)?;
    let name = std::str::from_utf8(&body[FIXED_LEN + text_len..]).map_err(|_| not_a_holler)?;
    if !is_text(text) || name.len() > MAX_NAME_BYTES || name.chars().count() > MAX_NAME_CHARS {
        return Err(not_a_holler);
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, sender)
        .verify(&signed(&recipient, sent_at, body), signature)
        .map_err(|_| Error("not signed by the sender it names"))?;
    if sent_at > now.saturating_add(MAX_SKEW_SECS) || now.saturating_sub(sent_at) > MAX_AGE_SECS {
        return Err(Error("holler too old or from the future"));
    }
    let id = |at: usize| -> [u8; 16] {
        let mut id = [0u8; 16];
        id.copy_from_slice(&body[at..at + 16]);
        id
    };
    Ok(Holler {
        sender,
        name: name.to_owned(),
        sent_at,
        urgency,
        holler_id: id(1),
        phrase_id: id(17),
        phrase_digest: id(33),
        text: text.to_owned(),
    })
}

/// Everything after the signature: urgency, ids, digest, text, `name`.
fn body(holler: &Holler, name: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(FIXED_LEN + holler.text.len() + name.len());
    body.push(holler.urgency.byte());
    body.extend_from_slice(&holler.holler_id);
    body.extend_from_slice(&holler.phrase_id);
    body.extend_from_slice(&holler.phrase_digest);
    // `is_text` holds it to 240 bytes.
    body.push(holler.text.len() as u8);
    body.extend_from_slice(holler.text.as_bytes());
    body.extend_from_slice(name.as_bytes());
    body
}

/// The bytes the sender signs.
fn signed(recipient: &[u8], sent_at: u64, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNED.len() + 32 + 8 + body.len());
    message.extend_from_slice(SIGNED);
    message.extend_from_slice(digest::digest(&digest::SHA3_256, recipient).as_ref());
    message.extend_from_slice(&sent_at.to_be_bytes());
    message.extend_from_slice(body);
    message
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };

    use super::*;

    const NOW: u64 = 1_800_000_000;

    struct Account(Ed25519KeyPair);

    impl Account {
        fn new() -> Self {
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
            Self(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
        }
        fn id(&self) -> [u8; 32] {
            copy32(self.0.public_key().as_ref())
        }
        fn sign(&self) -> impl FnOnce(&[u8]) -> [u8; 64] + '_ {
            |message| {
                let mut signature = [0u8; 64];
                signature.copy_from_slice(self.0.sign(message).as_ref());
                signature
            }
        }
        fn shout(&self) -> Holler {
            Holler {
                sender: self.id(),
                name: "Mom".into(),
                sent_at: NOW,
                urgency: Urgency::Urgent,
                holler_id: [1; 16],
                phrase_id: [2; 16],
                phrase_digest: [3; 16],
                text: "Call me back".into(),
            }
        }
        fn holler(&self, recipient: &[u8], holler: &Holler) -> Vec<u8> {
            seal(recipient, holler, self.sign()).unwrap()
        }
    }

    #[test]
    fn opens_with_the_sender_and_phrase_it_names() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let holler = open(&secret, &mom.holler(&public, &mom.shout()), NOW + 5).unwrap();
        assert_eq!(holler, mom.shout());
        assert_eq!(holler.sender_id().len(), 64);
    }

    #[test]
    fn a_contact_cannot_holler_as_someone_else() {
        let (secret, public) = crate::generate().unwrap();
        let (mom, eve) = (Account::new(), Account::new());
        let forged = seal(&public, &mom.shout(), eve.sign()).unwrap();
        assert!(open(&secret, &forged, NOW).is_err());
    }

    /// A holler Mom sent Bob, re-sealed by Bob to Carol, doesn't open for
    /// Carol: the signature names Bob's key.
    #[test]
    fn a_holler_does_not_reseal_to_another_recipient() {
        let (bob_secret, bob) = crate::generate().unwrap();
        let (carol_secret, carol) = crate::generate().unwrap();
        let mom = Account::new();
        let plaintext = crate::open(&bob_secret, INFO, &mom.holler(&bob, &mom.shout())).unwrap();
        let to_carol = crate::seal(&carol, INFO, &plaintext).unwrap();
        assert!(open(&carol_secret, &to_carol, NOW).is_err());
    }

    /// Anyone with the recipient's public key (a contact, the edge passing
    /// it on) can't point a holler at another phrase, change its text or
    /// urgency, or rename it: all of it is signed.
    #[test]
    fn a_swapped_phrase_or_text_breaks_the_signature() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let plaintext = crate::open(&secret, INFO, &mom.holler(&public, &mom.shout())).unwrap();
        let reseal = |plaintext: &[u8]| crate::seal(&public, INFO, plaintext).unwrap();
        assert!(open(&secret, &reseal(&plaintext), NOW).is_ok());
        // Urgency (2 → 1), holler id, phrase id, digest, a text byte, a name byte.
        for offset in [
            HEADER_LEN,
            HEADER_LEN + 1,
            HEADER_LEN + 17,
            HEADER_LEN + 33,
            HEADER_LEN + FIXED_LEN,
            plaintext.len() - 1,
        ] {
            let mut changed = plaintext.clone();
            changed[offset] ^= 3;
            assert!(open(&secret, &reseal(&changed), NOW).is_err(), "byte {offset}");
        }
        let mut other_text = plaintext[..HEADER_LEN + FIXED_LEN - 1].to_vec();
        other_text.push(8);
        other_text.extend_from_slice(b"I'm fine");
        other_text.extend_from_slice(b"Mom");
        assert!(open(&secret, &reseal(&other_text), NOW).is_err(), "another text");
    }

    #[test]
    fn a_doorbell_is_not_a_holler_and_back() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let doorbell = crate::doorbell::seal(&public, &mom.id(), "Mom", NOW, mom.sign()).unwrap();
        assert!(open(&secret, &doorbell, NOW).is_err());
        assert!(crate::doorbell::open(&secret, &mom.holler(&public, &mom.shout()), NOW).is_err());
    }

    /// A late holler still opens for as long as a doorbell does (the phone
    /// shows a stale one as a plain notification); a replay after that
    /// doesn't.
    #[test]
    fn a_holler_ages_out_with_the_doorbell() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let sealed = mom.holler(&public, &mom.shout());
        assert_eq!(MAX_AGE_SECS, crate::doorbell::MAX_AGE_SECS);
        assert!(open(&secret, &sealed, NOW + MAX_AGE_SECS).is_ok(), "two days late");
        assert!(open(&secret, &sealed, NOW + MAX_AGE_SECS + 1).is_err(), "a replay");
        assert!(open(&secret, &sealed, NOW - MAX_SKEW_SECS).is_ok());
        assert!(
            open(&secret, &sealed, NOW - MAX_SKEW_SECS - 1).is_err(),
            "from the future"
        );
    }

    #[test]
    fn urgencies_round_trip_and_low_is_gone() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        for urgency in [Urgency::Normal, Urgency::Urgent] {
            let holler = Holler { urgency, ..mom.shout() };
            assert_eq!(
                open(&secret, &mom.holler(&public, &holler), NOW).unwrap().urgency,
                urgency
            );
            assert_eq!(Urgency::parse(urgency.as_str()), Some(urgency));
        }
        assert_eq!(Urgency::parse("low"), None);
        assert_eq!(Urgency::parse("loud"), None);
        // A signed urgency byte of 0 (low) or 3 doesn't open.
        for byte in [0u8, 3] {
            let mut plaintext = crate::open(&secret, INFO, &mom.holler(&public, &mom.shout())).unwrap();
            plaintext[HEADER_LEN] = byte;
            let signature = mom.sign()(&signed(&public, NOW, &plaintext[HEADER_LEN..]));
            plaintext[SENDER_LEN + 8..HEADER_LEN].copy_from_slice(&signature);
            let sealed = crate::seal(&public, INFO, &plaintext).unwrap();
            assert!(open(&secret, &sealed, NOW).is_err(), "urgency {byte}");
        }
    }

    #[test]
    fn texts_are_one_short_line() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let longest = "\u{1F600}".repeat(MAX_TEXT_CHARS);
        assert_eq!(longest.len(), MAX_TEXT_BYTES);
        for text in ["", "Call me back", longest.as_str()] {
            let holler = Holler {
                text: text.into(),
                ..mom.shout()
            };
            assert_eq!(open(&secret, &mom.holler(&public, &holler), NOW).unwrap().text, text);
        }
        let too_long = "x".repeat(MAX_TEXT_CHARS + 1);
        for text in [
            too_long.as_str(),
            "Call\nme",
            "Call\rme",
            "Call\tme",
            "a\u{7}",
            "a\u{85}b",
            "a\u{2028}b",
        ] {
            let holler = Holler {
                text: text.into(),
                ..mom.shout()
            };
            assert!(seal(&public, &holler, mom.sign()).is_err(), "{text:?}");
        }
        // A signed text with a newline doesn't open either.
        let mut plaintext = crate::open(&secret, INFO, &mom.holler(&public, &mom.shout())).unwrap();
        plaintext[HEADER_LEN + FIXED_LEN + 4] = b'\n';
        let signature = mom.sign()(&signed(&public, NOW, &plaintext[HEADER_LEN..]));
        plaintext[SENDER_LEN + 8..HEADER_LEN].copy_from_slice(&signature);
        assert!(open(&secret, &crate::seal(&public, INFO, &plaintext).unwrap(), NOW).is_err());
    }

    /// A text length past the end, or over 240, is not a holler.
    #[test]
    fn a_bad_text_length_is_not_a_holler() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let plaintext = crate::open(&secret, INFO, &mom.holler(&public, &mom.shout())).unwrap();
        for length in [0xF1u8, 0xFF, 100] {
            let mut changed = plaintext.clone();
            changed[HEADER_LEN + FIXED_LEN - 1] = length;
            let sealed = crate::seal(&public, INFO, &changed).unwrap();
            assert!(open(&secret, &sealed, NOW).is_err(), "length {length}");
        }
        assert!(open(
            &secret,
            &crate::seal(&public, INFO, &plaintext[..HEADER_LEN + 10]).unwrap(),
            NOW
        )
        .is_err());
    }

    #[test]
    fn names_are_cut_to_64_characters() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let holler = Holler {
            name: "名".repeat(100),
            ..mom.shout()
        };
        let opened = open(&secret, &mom.holler(&public, &holler), NOW).unwrap();
        assert_eq!(opened.name.chars().count(), MAX_NAME_CHARS);
    }

    /// The largest holler (60 four-byte characters of text, a 64-character
    /// four-byte name) fits the edge's doorbell cap: `MAX_SEALED`, 2560
    /// base64 characters.
    #[test]
    fn the_largest_holler_fits_the_edge() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let holler = Holler {
            name: "\u{1F600}".repeat(MAX_NAME_CHARS),
            text: "\u{1F600}".repeat(MAX_TEXT_CHARS),
            ..mom.shout()
        };
        let sealed = mom.holler(&public, &holler);
        assert_eq!(sealed.len(), crate::SEAL_OVERHEAD + MAX_PLAINTEXT_LEN);
        let base64_len = sealed.len().div_ceil(3) * 4;
        assert!(base64_len <= 2560, "{base64_len} base64 chars");
        assert_eq!(open(&secret, &sealed, NOW).unwrap(), holler);
    }
}
