//! The holler's sealed payload (`idfon-holler/1`, idfon-core
//! `docs/chat-envelopes.md` "Holler"): a doorbell that also says where the
//! voice clip is and how to open it, so the recipient's notification
//! extension can play it as the notification's sound with the app closed.
//!
//! The sender encrypts the clip with a fresh 32-byte key (AES-256-GCM),
//! hands the ciphertext to the edge, which keeps it for two minutes under
//! its SHA-256 digest, and seals the key and the digest here. The edge sees
//! the ciphertext and this blob only: it can neither hear the clip nor swap
//! it, because the digest is signed with the sender's account key, like the
//! doorbell's sender id (security review M3).
//!
//! Plaintext: `sender (32 bytes: the Ed25519 public key behind the sender's
//! peer id) || sent_at (8, big-endian Unix seconds) || signature (64) ||
//! urgency (1: 0 low, 1 normal, 2 urgent) || clip digest (32, SHA-256 of the
//! encrypted clip) || clip key (32) || name (UTF-8, at most 64 characters)`.
//! The signature covers [`SIGNED`] `|| SHA3-256(recipient's doorbell key)
//! || sent_at || urgency || clip digest || clip key || name`: bound to one
//! recipient, one clip and one time. A holler is fresh or useless, so it
//! opens for [`MAX_AGE_SECS`] only.
//!
//! The daemon seals (`doorbell.seal` with `holler`); the phone and its
//! notification extension open through [`crate::ffi::idfon_holler_open`].

use aws_lc_rs::{digest, signature};

use crate::{copy32, doorbell::MAX_NAME_BYTES, doorbell::MAX_NAME_CHARS, Error};

/// `seal`/`open` info for hollers.
pub const INFO: &[u8] = b"idfon-holler/1";
/// What the sender's signature starts with.
const SIGNED: &[u8] = b"idfon-holler/1 sender\n";
/// How old a holler may be when it opens. The phone refuses older ones
/// sooner (two minutes, `HollerPolicy.staleAfter`); this bounds a replay.
pub const MAX_AGE_SECS: u64 = 10 * 60;
/// How far ahead of the recipient's clock a holler may be.
const MAX_SKEW_SECS: u64 = 5 * 60;
const SENDER_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;
const HEADER_LEN: usize = SENDER_LEN + 8 + SIGNATURE_LEN;
/// Urgency, clip digest, clip key.
const CLIP_LEN: usize = 1 + 32 + 32;

/// The sender's advisory urgency: the recipient's phone caps it at what it
/// allows the sender and decides how (and whether) it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Low,
    Normal,
    Urgent,
}

impl Urgency {
    fn byte(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::Urgent => 2,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Low),
            1 => Some(Self::Normal),
            2 => Some(Self::Urgent),
            _ => None,
        }
    }

    /// `low` | `normal` | `urgent`, as the wire spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::Urgent => "urgent",
        }
    }

    /// The urgency `text` names, if any.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "urgent" => Some(Self::Urgent),
            _ => None,
        }
    }
}

/// Where the clip is and how to open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub urgency: Urgency,
    /// SHA-256 of the encrypted clip: the name the edge keeps it under.
    pub digest: [u8; 32],
    /// Its AES-256-GCM key.
    pub key: [u8; 32],
}

/// A holler that opened and whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holler {
    /// The sender's Ed25519 public key: its peer id's bytes.
    pub sender: [u8; 32],
    /// The name the sender gave. The phone prefers its own name for them.
    pub name: String,
    /// When it was sealed (Unix seconds, the sender's clock).
    pub sent_at: u64,
    pub clip: Clip,
}

impl Holler {
    /// The sender's peer id: 64 lowercase hex characters.
    pub fn sender_id(&self) -> String {
        self.sender.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// Seals a holler from `sender` (its Ed25519 public key) named `name` (cut to
/// 64 characters) to `recipient` (an X-Wing doorbell key) at `sent_at`, for
/// `clip`. `sign` signs with the sender's account key: Ed25519 over the bytes
/// given.
pub fn seal(
    recipient: &[u8],
    sender: &[u8; 32],
    name: &str,
    sent_at: u64,
    clip: &Clip,
    sign: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<Vec<u8>, Error> {
    if !crate::is_public_key(recipient) {
        return Err(Error("not a doorbell key"));
    }
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let signature = sign(&signed(recipient, sent_at, clip, &name));
    let mut plaintext = Vec::with_capacity(HEADER_LEN + CLIP_LEN + name.len());
    plaintext.extend_from_slice(sender);
    plaintext.extend_from_slice(&sent_at.to_be_bytes());
    plaintext.extend_from_slice(&signature);
    plaintext.extend_from_slice(&clip_bytes(clip));
    plaintext.extend_from_slice(name.as_bytes());
    crate::seal(recipient, INFO, &plaintext)
}

/// Opens a holler with our doorbell `secret` at `now` (Unix seconds). Fails
/// unless it opens, the sender it names signed it (and its clip) for our
/// key, and it is at most ten minutes old (five ahead of our clock at most).
pub fn open(secret: &[u8], sealed: &[u8], now: u64) -> Result<Holler, Error> {
    let recipient = crate::public_key(secret)?;
    let plaintext = crate::open(secret, INFO, sealed)?;
    let not_a_holler = Error("not a holler");
    if plaintext.len() < HEADER_LEN + CLIP_LEN || plaintext.len() > HEADER_LEN + CLIP_LEN + MAX_NAME_BYTES {
        return Err(not_a_holler);
    }
    let sender = copy32(&plaintext[..SENDER_LEN]);
    let mut time = [0u8; 8];
    time.copy_from_slice(&plaintext[SENDER_LEN..SENDER_LEN + 8]);
    let sent_at = u64::from_be_bytes(time);
    let signature = &plaintext[SENDER_LEN + 8..HEADER_LEN];
    let clip = &plaintext[HEADER_LEN..HEADER_LEN + CLIP_LEN];
    let clip = Clip {
        urgency: Urgency::from_byte(clip[0]).ok_or(not_a_holler)?,
        digest: copy32(&clip[1..33]),
        key: copy32(&clip[33..65]),
    };
    let name = std::str::from_utf8(&plaintext[HEADER_LEN + CLIP_LEN..]).map_err(|_| Error("not a holler"))?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(Error("not a holler"));
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, sender)
        .verify(&signed(&recipient, sent_at, &clip, name), signature)
        .map_err(|_| Error("not signed by the sender it names"))?;
    if sent_at > now.saturating_add(MAX_SKEW_SECS) || now.saturating_sub(sent_at) > MAX_AGE_SECS {
        return Err(Error("holler too old or from the future"));
    }
    Ok(Holler {
        sender,
        name: name.to_owned(),
        sent_at,
        clip,
    })
}

fn clip_bytes(clip: &Clip) -> [u8; CLIP_LEN] {
    let mut bytes = [0u8; CLIP_LEN];
    bytes[0] = clip.urgency.byte();
    bytes[1..33].copy_from_slice(&clip.digest);
    bytes[33..65].copy_from_slice(&clip.key);
    bytes
}

/// The bytes the sender signs.
fn signed(recipient: &[u8], sent_at: u64, clip: &Clip, name: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNED.len() + 32 + 8 + CLIP_LEN + name.len());
    message.extend_from_slice(SIGNED);
    message.extend_from_slice(digest::digest(&digest::SHA3_256, recipient).as_ref());
    message.extend_from_slice(&sent_at.to_be_bytes());
    message.extend_from_slice(&clip_bytes(clip));
    message.extend_from_slice(name.as_bytes());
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
        fn holler(&self, recipient: &[u8], clip: &Clip, sent_at: u64) -> Vec<u8> {
            seal(recipient, &self.id(), "Mom", sent_at, clip, self.sign()).unwrap()
        }
    }

    fn clip() -> Clip {
        Clip {
            urgency: Urgency::Urgent,
            digest: [7; 32],
            key: [9; 32],
        }
    }

    #[test]
    fn opens_with_the_sender_and_clip_it_names() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let holler = open(&secret, &mom.holler(&public, &clip(), NOW), NOW + 5).unwrap();
        assert_eq!(
            holler,
            Holler {
                sender: mom.id(),
                name: "Mom".into(),
                sent_at: NOW,
                clip: clip()
            }
        );
    }

    #[test]
    fn a_contact_cannot_holler_as_someone_else() {
        let (secret, public) = crate::generate().unwrap();
        let (mom, eve) = (Account::new(), Account::new());
        let forged = seal(&public, &mom.id(), "Mom", NOW, &clip(), eve.sign()).unwrap();
        assert!(open(&secret, &forged, NOW).is_err());
    }

    /// The edge (or anyone with the recipient's public key) can't point a
    /// holler at another clip: the digest and key are signed.
    #[test]
    fn a_swapped_clip_breaks_the_signature() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let plaintext = crate::open(&secret, INFO, &mom.holler(&public, &clip(), NOW)).unwrap();
        for offset in [HEADER_LEN, HEADER_LEN + 1, HEADER_LEN + 40] {
            let mut changed = plaintext.clone();
            changed[offset] ^= 1;
            assert!(open(&secret, &crate::seal(&public, INFO, &changed).unwrap(), NOW).is_err());
        }
    }

    #[test]
    fn a_doorbell_is_not_a_holler_and_back() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let doorbell = crate::doorbell::seal(&public, &mom.id(), "Mom", NOW, mom.sign()).unwrap();
        assert!(open(&secret, &doorbell, NOW).is_err());
        assert!(crate::doorbell::open(&secret, &mom.holler(&public, &clip(), NOW), NOW).is_err());
    }

    #[test]
    fn a_holler_goes_stale_in_ten_minutes() {
        let (secret, public) = crate::generate().unwrap();
        let sealed = Account::new().holler(&public, &clip(), NOW);
        assert!(open(&secret, &sealed, NOW + MAX_AGE_SECS).is_ok());
        assert!(open(&secret, &sealed, NOW + MAX_AGE_SECS + 1).is_err(), "a replay");
        assert!(
            open(&secret, &sealed, NOW - MAX_SKEW_SECS - 1).is_err(),
            "from the future"
        );
    }

    #[test]
    fn urgencies_round_trip() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        for urgency in [Urgency::Low, Urgency::Normal, Urgency::Urgent] {
            let clip = Clip { urgency, ..clip() };
            assert_eq!(
                open(&secret, &mom.holler(&public, &clip, NOW), NOW)
                    .unwrap()
                    .clip
                    .urgency,
                urgency
            );
            assert_eq!(Urgency::parse(urgency.as_str()), Some(urgency));
        }
        assert_eq!(Urgency::parse("loud"), None);
    }
}
