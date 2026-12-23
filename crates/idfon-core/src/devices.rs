//! An identity's device set: the endpoints it runs on, signed by its key.
//!
//! Since the account/endpoint split (idfon-home `docs/identity-and-networks.md`
//! §5.1), an identity's key never runs an iroh endpoint. Each device has its
//! own endpoint key, never copied, and the identity signs the list of them. A
//! contact dials only endpoints from the newest set it holds, so a card,
//! message or relayer can't point someone's messages at an endpoint the
//! identity didn't sign.
//!
//! The set is versioned: a contact keeps the highest version it has seen and
//! ignores older ones, so an old set (say, one naming a phone that was lost)
//! can't be replayed. Versions are seconds since the epoch, raised by one
//! when the clock hasn't moved past the last version, so a restored identity
//! on a new phone outranks the old phone's set without knowing its number.
//!
//! Wire form, compact enough for a QR code: `d1.` then unpadded base64url of
//! `version (u64 BE) ‖ count (u8) ‖ endpoint ids (32 bytes each) ‖ signature
//! (64 bytes)`. The account id is not in the token: whoever reads it already
//! knows whose set it should be (the card's `account_id`, the envelope's
//! signer) and verifies against that.

use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use thiserror::Error;

use crate::IdentityKey;

/// The most endpoints one set may name.
pub const MAX_DEVICES: usize = 8;

/// The token's prefix, which names its format.
const TOKEN_PREFIX: &str = "d1.";

/// Signed bytes start here, so a device-set signature can never be taken for
/// a message, ticket, introduction or doorbell signature by the same key.
const DOMAIN: &[u8] = b"idfon-device-set/1\n";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DeviceSetError {
    #[error("malformed device set")]
    Malformed,
    #[error("a device set names at least one endpoint")]
    Empty,
    #[error("a device set names at most {MAX_DEVICES} endpoints")]
    TooMany,
    #[error("a device set names an endpoint twice")]
    Duplicate,
    #[error("invalid endpoint id in a device set")]
    InvalidEndpoint,
    #[error("a device set may not name the identity's own key as an endpoint")]
    IdentityAsEndpoint,
    #[error("invalid account id")]
    InvalidAccount,
    #[error("device set signature does not verify")]
    BadSignature,
}

/// A verified device set: who signed it, its version and the endpoints it
/// names, in the signer's order (the first is the device that signed it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSet {
    account_id: String,
    version: u64,
    endpoints: Vec<String>,
    signature: [u8; 64],
}

impl DeviceSet {
    /// Signs `endpoints` (64-hex endpoint ids) as `key`'s devices at
    /// `version`.
    pub fn sign(key: &IdentityKey, version: u64, endpoints: &[String]) -> Result<Self, DeviceSetError> {
        let account = key.verifying_key().to_bytes();
        let parsed = parse_endpoints(&account, endpoints)?;
        let signature = key.sign(&signed_bytes(&account, version, &parsed)).to_bytes();
        Ok(Self {
            account_id: hex::encode(account),
            version,
            endpoints: parsed.iter().map(hex::encode).collect(),
            signature,
        })
    }

    /// Reads a token and verifies it was signed by `account_id`.
    pub fn decode(account_id: &str, token: &str) -> Result<Self, DeviceSetError> {
        let account = decode_hex32(account_id).ok_or(DeviceSetError::InvalidAccount)?;
        let verifying = VerifyingKey::from_bytes(&account).map_err(|_| DeviceSetError::InvalidAccount)?;
        let body = token.strip_prefix(TOKEN_PREFIX).ok_or(DeviceSetError::Malformed)?;
        let bytes = base64url::decode(body).ok_or(DeviceSetError::Malformed)?;
        if bytes.len() < 9 + 64 {
            return Err(DeviceSetError::Malformed);
        }
        let version = u64::from_be_bytes(bytes[..8].try_into().expect("8 bytes"));
        let count = usize::from(bytes[8]);
        if bytes.len() != 9 + 32 * count + 64 {
            return Err(DeviceSetError::Malformed);
        }
        let (ids, _) = bytes[9..9 + 32 * count].as_chunks::<32>();
        let endpoints: Vec<String> = ids.iter().map(hex::encode).collect();
        let parsed = parse_endpoints(&account, &endpoints)?;
        let signature: [u8; 64] = bytes[9 + 32 * count..].try_into().expect("64 bytes");
        verifying
            .verify(
                &signed_bytes(&account, version, &parsed),
                &Signature::from_bytes(&signature),
            )
            .map_err(|_| DeviceSetError::BadSignature)?;
        Ok(Self {
            account_id: hex::encode(account),
            version,
            endpoints,
            signature,
        })
    }

    /// The token: `d1.` and base64url.
    pub fn encode(&self) -> String {
        let mut bytes = Vec::with_capacity(9 + 32 * self.endpoints.len() + 64);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.push(u8::try_from(self.endpoints.len()).expect("at most MAX_DEVICES"));
        for endpoint in &self.endpoints {
            bytes.extend_from_slice(&decode_hex32(endpoint).expect("checked when made"));
        }
        bytes.extend_from_slice(&self.signature);
        format!("{TOKEN_PREFIX}{}", base64url::encode(&bytes))
    }

    /// The signer: the identity these endpoints belong to.
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// The endpoint ids (64-char lowercase hex), the signing device first.
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    /// Whether `endpoint_id` (hex, either case) is one of the set's.
    pub fn contains(&self, endpoint_id: &str) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| endpoint.eq_ignore_ascii_case(endpoint_id))
    }
}

/// The version for a new set: now in seconds, or one past `previous` when the
/// clock hasn't passed it (a set signed twice in a second, or a clock behind
/// the last set's).
pub fn next_version(previous: Option<u64>) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    match previous {
        Some(previous) if previous >= now => previous.saturating_add(1),
        _ => now,
    }
}

fn parse_endpoints(account: &[u8; 32], endpoints: &[String]) -> Result<Vec<[u8; 32]>, DeviceSetError> {
    if endpoints.is_empty() {
        return Err(DeviceSetError::Empty);
    }
    if endpoints.len() > MAX_DEVICES {
        return Err(DeviceSetError::TooMany);
    }
    let mut parsed = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        let bytes = decode_hex32(endpoint).ok_or(DeviceSetError::InvalidEndpoint)?;
        VerifyingKey::from_bytes(&bytes).map_err(|_| DeviceSetError::InvalidEndpoint)?;
        if &bytes == account {
            return Err(DeviceSetError::IdentityAsEndpoint);
        }
        if parsed.contains(&bytes) {
            return Err(DeviceSetError::Duplicate);
        }
        parsed.push(bytes);
    }
    Ok(parsed)
}

fn signed_bytes(account: &[u8; 32], version: u64, endpoints: &[[u8; 32]]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DOMAIN.len() + 32 + 9 + 32 * endpoints.len());
    bytes.extend_from_slice(DOMAIN);
    bytes.extend_from_slice(account);
    bytes.extend_from_slice(&version.to_be_bytes());
    bytes.push(u8::try_from(endpoints.len()).expect("at most MAX_DEVICES"));
    for endpoint in endpoints {
        bytes.extend_from_slice(endpoint);
    }
    bytes
}

fn decode_hex32(value: &str) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).ok()?;
    Some(bytes)
}

/// Unpadded base64url (RFC 4648 §5), the token's body. Small enough to keep
/// here rather than add a dependency to every build of the core.
mod base64url {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    pub(super) fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let value = chunk.iter().enumerate().fold(0u32, |value, (index, byte)| {
                value | u32::from(*byte) << (16 - 8 * index)
            });
            for index in 0..=chunk.len() {
                out.push(char::from(ALPHABET[(value >> (18 - 6 * index)) as usize & 63]));
            }
        }
        out
    }

    pub(super) fn decode(text: &str) -> Option<Vec<u8>> {
        if text.len() % 4 == 1 {
            return None;
        }
        let mut out = Vec::with_capacity(text.len() * 3 / 4);
        for chunk in text.as_bytes().chunks(4) {
            let mut value = 0u32;
            for (index, symbol) in chunk.iter().enumerate() {
                let digit = ALPHABET.iter().position(|candidate| candidate == symbol)? as u32;
                value |= digit << (18 - 6 * index);
            }
            let produced = chunk.len() - 1;
            // Bits past the last byte must be zero: one encoding per value.
            if value & ((1 << (24 - 8 * produced)) - 1) != 0 {
                return None;
            }
            for index in 0..produced {
                out.push((value >> (16 - 8 * index)) as u8);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> String {
        IdentityKey::generate().peer_id()
    }

    #[test]
    fn a_set_round_trips_and_verifies_against_its_signer() {
        let key = IdentityKey::generate();
        let endpoints = vec![endpoint(), endpoint()];
        let set = DeviceSet::sign(&key, 7, &endpoints).unwrap();
        let read = DeviceSet::decode(&key.peer_id(), &set.encode()).unwrap();
        assert_eq!(read, set);
        assert_eq!(read.account_id(), key.peer_id());
        assert_eq!(read.version(), 7);
        assert_eq!(read.endpoints(), endpoints.as_slice());
        assert!(read.contains(&endpoints[1].to_uppercase()));
    }

    #[test]
    fn another_identitys_key_does_not_verify() {
        let key = IdentityKey::generate();
        let set = DeviceSet::sign(&key, 1, &[endpoint()]).unwrap();
        let other = IdentityKey::generate();
        assert_eq!(
            DeviceSet::decode(&other.peer_id(), &set.encode()),
            Err(DeviceSetError::BadSignature)
        );
    }

    #[test]
    fn a_changed_version_or_endpoint_breaks_the_signature() {
        let key = IdentityKey::generate();
        let token = DeviceSet::sign(&key, 5, &[endpoint()]).unwrap().encode();
        let mut bytes = base64url::decode(token.strip_prefix(TOKEN_PREFIX).unwrap()).unwrap();
        let encode = |bytes: &[u8]| format!("{TOKEN_PREFIX}{}", base64url::encode(bytes));
        bytes[7] = 6; // version 5 → 6
        assert_eq!(
            DeviceSet::decode(&key.peer_id(), &encode(&bytes)),
            Err(DeviceSetError::BadSignature)
        );
        bytes[7] = 5;
        let swapped = endpoint();
        bytes[9..41].copy_from_slice(&decode_hex32(&swapped).unwrap());
        assert_eq!(
            DeviceSet::decode(&key.peer_id(), &encode(&bytes)),
            Err(DeviceSetError::BadSignature)
        );
    }

    #[test]
    fn the_identity_key_is_never_one_of_its_endpoints() {
        let key = IdentityKey::generate();
        assert_eq!(
            DeviceSet::sign(&key, 1, &[key.peer_id()]),
            Err(DeviceSetError::IdentityAsEndpoint)
        );
    }

    #[test]
    fn bad_shapes_are_refused() {
        let key = IdentityKey::generate();
        assert_eq!(DeviceSet::sign(&key, 1, &[]), Err(DeviceSetError::Empty));
        let one = endpoint();
        assert_eq!(
            DeviceSet::sign(&key, 1, &[one.clone(), one]),
            Err(DeviceSetError::Duplicate)
        );
        let many: Vec<String> = (0..=MAX_DEVICES).map(|_| endpoint()).collect();
        assert_eq!(DeviceSet::sign(&key, 1, &many), Err(DeviceSetError::TooMany));
        assert_eq!(
            DeviceSet::sign(&key, 1, &["zz".into()]),
            Err(DeviceSetError::InvalidEndpoint)
        );
        assert_eq!(
            DeviceSet::decode(&key.peer_id(), "d1.AAAA"),
            Err(DeviceSetError::Malformed)
        );
        assert_eq!(
            DeviceSet::decode(&key.peer_id(), "x1.AAAA"),
            Err(DeviceSetError::Malformed)
        );
        assert_eq!(
            DeviceSet::decode("nope", "d1.AAAA"),
            Err(DeviceSetError::InvalidAccount)
        );
    }

    #[test]
    fn a_set_signature_is_not_a_message_signature() {
        // The domain prefix keeps the signed bytes from parsing as anything
        // else the identity key signs (messages and tickets sign JSON).
        assert!(serde_json::from_slice::<serde_json::Value>(DOMAIN).is_err());
    }

    #[test]
    fn base64url_matches_rfc_4648() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64url::encode(plain.as_bytes()), encoded);
            assert_eq!(base64url::decode(encoded).unwrap(), plain.as_bytes());
        }
        assert_eq!(base64url::encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(base64url::decode("-_8").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(base64url::decode("Zh"), None, "stray bits");
        assert_eq!(base64url::decode("Z"), None);
        assert_eq!(base64url::decode("Zm9v="), None, "no padding");
        assert_eq!(base64url::decode("Zm+v"), None, "not the url alphabet");
    }

    #[test]
    fn versions_move_forward() {
        let now = next_version(None);
        assert!(now > 1_700_000_000);
        assert_eq!(next_version(Some(now + 100)), now + 101);
        assert!(next_version(Some(5)) >= now);
    }

    #[test]
    fn one_device_fits_a_small_token() {
        let key = IdentityKey::generate();
        let token = DeviceSet::sign(&key, next_version(None), &[endpoint()])
            .unwrap()
            .encode();
        assert!(token.len() <= 3 + 140, "{} chars", token.len());
        let full: Vec<String> = (0..MAX_DEVICES).map(|_| endpoint()).collect();
        let token = DeviceSet::sign(&key, 1, &full).unwrap().encode();
        assert!(token.len() <= 512, "{} chars", token.len());
    }
}
