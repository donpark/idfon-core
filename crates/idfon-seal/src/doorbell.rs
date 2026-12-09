//! The message doorbell's sealed payload (`IDFON-DOORBELL/2`, idfon-core
//! `docs/chat-envelopes.md`): who rang, sealed to the recipient's doorbell
//! key and signed with the sender's account key.
//!
//! Every contact holds the same doorbell key, so sealing alone proved
//! nothing: any contact could seal "Mom" and Mom's id, and the phone showed
//! "Mom: New message" with Mom's photo (security review M3). The signature
//! makes the sender prove the id it names; the phone then shows its own name
//! for that contact.
//!
//! Plaintext: `sender (32 bytes: the Ed25519 public key behind the sender's
//! peer id) || sent_at (8, big-endian Unix seconds) || signature (64) ||
//! name (UTF-8, at most 64 characters)`. The signature covers
//! [`SIGNED`] `|| SHA3-256(recipient's doorbell key) || sent_at || name`:
//! bound to one recipient (a contact who opened a doorbell can't re-seal it
//! to someone else) and to its time (one replays only within [`MAX_AGE_SECS`]).
//!
//! The daemon seals (it holds the account key; the apps ask it with
//! `doorbell.seal`); the phone and its notification extension open through
//! [`crate::ffi::idfon_doorbell_open`].

use aws_lc_rs::{digest, signature};

use crate::{copy32, Error};

/// `seal`/`open` info for doorbells.
pub const INFO: &[u8] = b"idfon-doorbell/2";
/// What the sender's signature starts with.
const SIGNED: &[u8] = b"idfon-doorbell/2 sender\n";
/// Longest name a doorbell carries, in characters.
pub const MAX_NAME_CHARS: usize = 64;
/// Longest name in bytes (64 characters of up to 4 UTF-8 bytes).
pub const MAX_NAME_BYTES: usize = MAX_NAME_CHARS * 4;
/// How old a doorbell may be when it opens: a phone that was off gets the
/// push late, but not a replay from last week.
pub const MAX_AGE_SECS: u64 = 2 * 24 * 60 * 60;
/// How far ahead of the recipient's clock a doorbell may be.
const MAX_SKEW_SECS: u64 = 5 * 60;
const SENDER_LEN: usize = 32;
const SIGNATURE_LEN: usize = 64;
const HEADER_LEN: usize = SENDER_LEN + 8 + SIGNATURE_LEN;

/// A doorbell that opened and whose signature checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doorbell {
    /// The sender's Ed25519 public key: its peer id's bytes.
    pub sender: [u8; 32],
    /// The name the sender gave. The phone prefers its own name for them.
    pub name: String,
    /// When it was sealed (Unix seconds, the sender's clock).
    pub sent_at: u64,
}

impl Doorbell {
    /// The sender's peer id: 64 lowercase hex characters.
    pub fn sender_id(&self) -> String {
        self.sender.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// Seals a doorbell from `sender` (its Ed25519 public key) named `name` (cut
/// to 64 characters) to `recipient` (an X-Wing doorbell key) at `sent_at`.
/// `sign` signs with the sender's account key: Ed25519 over the bytes given.
pub fn seal(
    recipient: &[u8],
    sender: &[u8; 32],
    name: &str,
    sent_at: u64,
    sign: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<Vec<u8>, Error> {
    if !crate::is_public_key(recipient) {
        return Err(Error("not a doorbell key"));
    }
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let signature = sign(&signed(recipient, sent_at, &name));
    let mut plaintext = Vec::with_capacity(HEADER_LEN + name.len());
    plaintext.extend_from_slice(sender);
    plaintext.extend_from_slice(&sent_at.to_be_bytes());
    plaintext.extend_from_slice(&signature);
    plaintext.extend_from_slice(name.as_bytes());
    crate::seal(recipient, INFO, &plaintext)
}

/// Opens a doorbell with our doorbell `secret` at `now` (Unix seconds).
/// Fails unless it opens, the sender it names signed it for our key, and it
/// is at most two days old (five minutes ahead of our clock at most).
pub fn open(secret: &[u8], sealed: &[u8], now: u64) -> Result<Doorbell, Error> {
    let recipient = crate::public_key(secret)?;
    let plaintext = crate::open(secret, INFO, sealed)?;
    if plaintext.len() < HEADER_LEN || plaintext.len() > HEADER_LEN + MAX_NAME_BYTES {
        return Err(Error("not a doorbell"));
    }
    let sender = copy32(&plaintext[..SENDER_LEN]);
    let mut time = [0u8; 8];
    time.copy_from_slice(&plaintext[SENDER_LEN..SENDER_LEN + 8]);
    let sent_at = u64::from_be_bytes(time);
    let signature = &plaintext[SENDER_LEN + 8..HEADER_LEN];
    let name = std::str::from_utf8(&plaintext[HEADER_LEN..]).map_err(|_| Error("not a doorbell"))?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(Error("not a doorbell"));
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, sender)
        .verify(&signed(&recipient, sent_at, name), signature)
        .map_err(|_| Error("not signed by the sender it names"))?;
    if sent_at > now.saturating_add(MAX_SKEW_SECS) || now.saturating_sub(sent_at) > MAX_AGE_SECS {
        return Err(Error("doorbell too old or from the future"));
    }
    Ok(Doorbell {
        sender,
        name: name.to_owned(),
        sent_at,
    })
}

/// The bytes the sender signs.
fn signed(recipient: &[u8], sent_at: u64, name: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(SIGNED.len() + 32 + 8 + name.len());
    message.extend_from_slice(SIGNED);
    message.extend_from_slice(digest::digest(&digest::SHA3_256, recipient).as_ref());
    message.extend_from_slice(&sent_at.to_be_bytes());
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
        fn ring(&self, recipient: &[u8], name: &str, sent_at: u64) -> Vec<u8> {
            seal(recipient, &self.id(), name, sent_at, self.sign()).unwrap()
        }
    }

    #[test]
    fn opens_with_the_sender_it_names() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let doorbell = open(&secret, &mom.ring(&public, "Mom", NOW), NOW + 60).unwrap();
        assert_eq!(
            doorbell,
            Doorbell {
                sender: mom.id(),
                name: "Mom".into(),
                sent_at: NOW
            }
        );
        assert_eq!(doorbell.sender_id().len(), 64);
    }

    /// The hole this closes: a contact holds our doorbell key and seals
    /// someone else's id. It doesn't open without that someone's signature.
    #[test]
    fn a_contact_cannot_ring_as_someone_else() {
        let (secret, public) = crate::generate().unwrap();
        let (mom, eve) = (Account::new(), Account::new());
        let forged = seal(&public, &mom.id(), "Mom", NOW, eve.sign()).unwrap();
        assert!(open(&secret, &forged, NOW).is_err());
    }

    /// A doorbell Mom sent Bob, re-sealed by Bob to Carol, doesn't open for
    /// Carol: the signature names Bob's key.
    #[test]
    fn a_doorbell_does_not_reseal_to_another_recipient() {
        let (bob_secret, bob) = crate::generate().unwrap();
        let (carol_secret, carol) = crate::generate().unwrap();
        let mom = Account::new();
        let to_bob = mom.ring(&bob, "Mom", NOW);
        let plaintext = crate::open(&bob_secret, INFO, &to_bob).unwrap();
        let to_carol = crate::seal(&carol, INFO, &plaintext).unwrap();
        assert!(open(&carol_secret, &to_carol, NOW).is_err());
        assert!(
            open(&carol_secret, &to_bob, NOW).is_err(),
            "and Bob's doesn't open for Carol"
        );
    }

    #[test]
    fn a_changed_name_or_time_breaks_the_signature() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let mut plaintext = crate::open(&secret, INFO, &mom.ring(&public, "Mom", NOW)).unwrap();
        let mut renamed = plaintext.clone();
        renamed.truncate(HEADER_LEN);
        renamed.extend_from_slice(b"Dad");
        assert!(open(&secret, &crate::seal(&public, INFO, &renamed).unwrap(), NOW).is_err());
        plaintext[SENDER_LEN + 7] ^= 1;
        assert!(open(&secret, &crate::seal(&public, INFO, &plaintext).unwrap(), NOW).is_err());
    }

    #[test]
    fn old_and_future_doorbells_do_not_open() {
        let (secret, public) = crate::generate().unwrap();
        let mom = Account::new();
        let sealed = mom.ring(&public, "Mom", NOW);
        assert!(
            open(&secret, &sealed, NOW + MAX_AGE_SECS).is_ok(),
            "two days late still opens"
        );
        assert!(
            open(&secret, &sealed, NOW + MAX_AGE_SECS + 1).is_err(),
            "a replay after that doesn't"
        );
        assert!(open(&secret, &sealed, NOW - MAX_SKEW_SECS).is_ok());
        assert!(
            open(&secret, &sealed, NOW - MAX_SKEW_SECS - 1).is_err(),
            "from the future"
        );
    }

    #[test]
    fn names_are_cut_to_64_characters() {
        let (secret, public) = crate::generate().unwrap();
        let long = "名".repeat(100);
        let doorbell = open(&secret, &Account::new().ring(&public, &long, NOW), NOW).unwrap();
        assert_eq!(doorbell.name.chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn plain_seals_and_bad_keys_are_refused() {
        let (secret, public) = crate::generate().unwrap();
        let unsigned = crate::seal(&public, INFO, br#"{"n":"Mom","i":"00"}"#).unwrap();
        assert!(open(&secret, &unsigned, NOW).is_err(), "the unsigned payload of before");
        let mom = Account::new();
        assert!(seal(&[0u8; 32], &mom.id(), "Mom", NOW, mom.sign()).is_err());
    }
}
