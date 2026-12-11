//! Hybrid post-quantum sealing for what idfon encrypts outside iroh's TLS:
//! the message doorbell (our name sealed to a phone's key, carried by the
//! edge and Apple's push service) and the Transfer to New iPhone key
//! exchange. iroh connections get the same protection from TLS
//! (`idfon_core::tls`); this crate covers the bytes that never ride one.
//!
//! The KEM is X-Wing (draft-connolly-cfrg-xwing-kem): ML-KEM-768 and X25519
//! combined with SHA3-256, so the shared secret holds while either holds. A
//! recording made today stays sealed after X25519 falls to a quantum
//! computer (ML-KEM still holds), and after a break of ML-KEM (X25519 still
//! holds). Never use ML-KEM alone here.
//!
//! One difference from the draft: the secret key is kept expanded (ML-KEM's
//! 2400-byte decapsulation key, then the 32-byte X25519 scalar) instead of
//! the draft's 32-byte seed, because aws-lc-rs has no seeded ML-KEM key
//! generation. Encapsulation, decapsulation and the combiner follow the draft.
//!
//! [`seal`] and [`open`] carry one message: X-Wing's shared secret goes
//! through HKDF-SHA256 with the caller's `info` to a single-use
//! ChaCha20-Poly1305 key. Sealed bytes are the X-Wing ciphertext, then the
//! AEAD ciphertext and tag.
//!
//! [`doorbell`] is the message doorbell's payload: sealed, and signed by
//! the sender's account key. [`holler`] is a holler's: a doorbell that also
//! names the phrase to play.
//!
//! The same code runs everywhere: the daemon, both apps (iroh-c-ffi
//! re-exports [`ffi`]) and the iPhone's notification extension (this crate's
//! own static library).

use aws_lc_rs::{
    aead, agreement, digest,
    encoding::{AsBigEndian, Curve25519SeedBin},
    hkdf, kem,
    rand::SystemRandom,
};

pub mod doorbell;
pub mod ffi;
pub mod holler;

const ML_KEM_PUBLIC_LEN: usize = 1184;
const ML_KEM_SECRET_LEN: usize = 2400;
const ML_KEM_CIPHERTEXT_LEN: usize = 1088;
/// Where ML-KEM-768's encapsulation key sits in its decapsulation key
/// (after `dk_PKE`, 384 bytes per each of k = 3 polynomials).
const ML_KEM_EK_OFFSET: usize = 384 * 3;
const X25519_LEN: usize = 32;

/// An X-Wing public key: ML-KEM-768's encapsulation key, then X25519's.
pub const PUBLIC_KEY_LEN: usize = ML_KEM_PUBLIC_LEN + X25519_LEN;
/// A secret key: ML-KEM-768's decapsulation key, then the X25519 scalar.
pub const SECRET_KEY_LEN: usize = ML_KEM_SECRET_LEN + X25519_LEN;
/// An X-Wing ciphertext: ML-KEM-768's, then the ephemeral X25519 key.
pub const CIPHERTEXT_LEN: usize = ML_KEM_CIPHERTEXT_LEN + X25519_LEN;
/// The shared secret [`encapsulate`] and [`decapsulate`] agree on.
pub const SHARED_SECRET_LEN: usize = 32;
/// What [`seal`] adds to a message: the X-Wing ciphertext and the AEAD tag.
pub const SEAL_OVERHEAD: usize = CIPHERTEXT_LEN + 16;

/// X-Wing's domain separator, `\.//^\`.
const XWING_LABEL: &[u8] = b"\\.//^\\";

/// Why a key, ciphertext or sealed message was refused. Deliberately vague:
/// a failed open says only that it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(&'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Error {}

/// A fresh key pair: (secret, public).
pub fn generate() -> Result<(Vec<u8>, Vec<u8>), Error> {
    let failed = |_| Error("key generation failed");
    let ml_kem = kem::DecapsulationKey::generate(&kem::ML_KEM_768).map_err(failed)?;
    let x25519 = agreement::PrivateKey::generate(&agreement::X25519).map_err(failed)?;
    let mut secret = Vec::with_capacity(SECRET_KEY_LEN);
    secret.extend_from_slice(ml_kem.key_bytes().map_err(failed)?.as_ref());
    let scalar: Curve25519SeedBin<'_> = x25519.as_be_bytes().map_err(failed)?;
    secret.extend_from_slice(scalar.as_ref());
    let public = public_key(&secret)?;
    Ok((secret, public))
}

/// The public key that goes with `secret`.
///
/// aws-lc can't export the encapsulation key of an imported decapsulation
/// key, so it is read from the key's FIPS 203 layout,
/// `dk_PKE || ek || H(ek) || z`, and checked against the embedded `H(ek)`.
pub fn public_key(secret: &[u8]) -> Result<Vec<u8>, Error> {
    let (_, x25519) = parse_secret(secret)?;
    let encapsulation = &secret[ML_KEM_EK_OFFSET..ML_KEM_EK_OFFSET + ML_KEM_PUBLIC_LEN];
    let hash = &secret[ML_KEM_EK_OFFSET + ML_KEM_PUBLIC_LEN..][..32];
    if digest::digest(&digest::SHA3_256, encapsulation).as_ref() != hash {
        return Err(Error("not a secret key"));
    }
    let mut public = Vec::with_capacity(PUBLIC_KEY_LEN);
    public.extend_from_slice(encapsulation);
    public.extend_from_slice(
        x25519
            .compute_public_key()
            .map_err(|_| Error("not a secret key"))?
            .as_ref(),
    );
    Ok(public)
}

/// Whether `public` is a well-formed public key (the right length, an
/// ML-KEM-768 key aws-lc accepts).
pub fn is_public_key(public: &[u8]) -> bool {
    public.len() == PUBLIC_KEY_LEN && kem::EncapsulationKey::new(&kem::ML_KEM_768, &public[..ML_KEM_PUBLIC_LEN]).is_ok()
}

/// Encapsulates to `public`: (ciphertext, shared secret).
pub fn encapsulate(public: &[u8]) -> Result<(Vec<u8>, [u8; SHARED_SECRET_LEN]), Error> {
    if public.len() != PUBLIC_KEY_LEN {
        return Err(Error("not a public key"));
    }
    let (ml_kem_public, x25519_public) = public.split_at(ML_KEM_PUBLIC_LEN);
    let ml_kem = kem::EncapsulationKey::new(&kem::ML_KEM_768, ml_kem_public).map_err(|_| Error("not a public key"))?;
    let (ml_kem_ciphertext, ml_kem_shared) = ml_kem.encapsulate().map_err(|_| Error("encapsulation failed"))?;

    let ephemeral = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new())
        .map_err(|_| Error("encapsulation failed"))?;
    let x25519_ciphertext = ephemeral
        .compute_public_key()
        .map_err(|_| Error("encapsulation failed"))?;
    let x25519_ciphertext: [u8; X25519_LEN] = x25519_ciphertext
        .as_ref()
        .try_into()
        .map_err(|_| Error("encapsulation failed"))?;
    // aws-lc refuses a low-order X25519 key (an all-zero shared secret).
    let x25519_shared = agreement::agree_ephemeral(
        ephemeral,
        agreement::UnparsedPublicKey::new(&agreement::X25519, x25519_public),
        Error("not a public key"),
        |shared| Ok(copy32(shared)),
    )?;

    let shared = combine(
        ml_kem_shared.as_ref(),
        &x25519_shared,
        &x25519_ciphertext,
        x25519_public,
    );
    let mut ciphertext = Vec::with_capacity(CIPHERTEXT_LEN);
    ciphertext.extend_from_slice(ml_kem_ciphertext.as_ref());
    ciphertext.extend_from_slice(&x25519_ciphertext);
    Ok((ciphertext, shared))
}

/// Decapsulates `ciphertext` with `secret`. ML-KEM rejects implicitly: a
/// wrong or altered ciphertext yields a different secret, not an error, so
/// callers must authenticate what they derive from it (an AEAD or a MAC).
pub fn decapsulate(secret: &[u8], ciphertext: &[u8]) -> Result<[u8; SHARED_SECRET_LEN], Error> {
    if ciphertext.len() != CIPHERTEXT_LEN {
        return Err(Error("not a ciphertext"));
    }
    let (ml_kem, x25519) = parse_secret(secret)?;
    let (ml_kem_ciphertext, x25519_ciphertext) = ciphertext.split_at(ML_KEM_CIPHERTEXT_LEN);
    let ml_kem_shared = ml_kem
        .decapsulate(kem::Ciphertext::from(ml_kem_ciphertext))
        .map_err(|_| Error("decapsulation failed"))?;
    let x25519_shared = agreement::agree(
        &x25519,
        agreement::UnparsedPublicKey::new(&agreement::X25519, x25519_ciphertext),
        Error("not a ciphertext"),
        |shared| Ok(copy32(shared)),
    )?;
    let x25519_public = x25519.compute_public_key().map_err(|_| Error("not a secret key"))?;
    Ok(combine(
        ml_kem_shared.as_ref(),
        &x25519_shared,
        x25519_ciphertext,
        x25519_public.as_ref(),
    ))
}

/// Seals `plaintext` to `public`; only the matching secret key opens it.
/// `info` binds the purpose (e.g. `idfon-doorbell/2`): a message sealed for
/// one purpose doesn't open as another.
pub fn seal(public: &[u8], info: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
    let (ciphertext, shared) = encapsulate(public)?;
    let key = message_key(&shared, info)?;
    let mut body = plaintext.to_vec();
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key([0; 12]),
        aead::Aad::from(info),
        &mut body,
    )
    .map_err(|_| Error("sealing failed"))?;
    let mut sealed = ciphertext;
    sealed.extend_from_slice(&body);
    Ok(sealed)
}

/// Opens what [`seal`] sealed to our public key, for the same `info`.
pub fn open(secret: &[u8], info: &[u8], sealed: &[u8]) -> Result<Vec<u8>, Error> {
    if sealed.len() < SEAL_OVERHEAD {
        return Err(Error("not a sealed message"));
    }
    let (ciphertext, body) = sealed.split_at(CIPHERTEXT_LEN);
    let shared = decapsulate(secret, ciphertext)?;
    let key = message_key(&shared, info)?;
    let mut body = body.to_vec();
    let plaintext = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key([0; 12]),
            aead::Aad::from(info),
            &mut body,
        )
        .map_err(|_| Error("did not open"))?;
    Ok(plaintext.to_vec())
}

fn parse_secret(secret: &[u8]) -> Result<(kem::DecapsulationKey, agreement::PrivateKey), Error> {
    if secret.len() != SECRET_KEY_LEN {
        return Err(Error("not a secret key"));
    }
    let (ml_kem, x25519) = secret.split_at(ML_KEM_SECRET_LEN);
    let ml_kem = kem::DecapsulationKey::new(&kem::ML_KEM_768, ml_kem).map_err(|_| Error("not a secret key"))?;
    let x25519 =
        agreement::PrivateKey::from_private_key(&agreement::X25519, x25519).map_err(|_| Error("not a secret key"))?;
    Ok((ml_kem, x25519))
}

/// X-Wing's combiner: SHA3-256(ss_M || ss_X || ct_X || pk_X || label).
fn combine(ml_kem_shared: &[u8], x25519_shared: &[u8], x25519_ciphertext: &[u8], x25519_public: &[u8]) -> [u8; 32] {
    let mut context = digest::Context::new(&digest::SHA3_256);
    for part in [
        ml_kem_shared,
        x25519_shared,
        x25519_ciphertext,
        x25519_public,
        XWING_LABEL,
    ] {
        context.update(part);
    }
    copy32(context.finish().as_ref())
}

/// The single-use message key: HKDF-SHA256(shared, info).
fn message_key(shared: &[u8; SHARED_SECRET_LEN], info: &[u8]) -> Result<aead::LessSafeKey, Error> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(shared);
    let info = [info];
    let okm = prk
        .expand(&info, &aead::CHACHA20_POLY1305)
        .map_err(|_| Error("key derivation failed"))?;
    Ok(aead::LessSafeKey::new(aead::UnboundKey::from(okm)))
}

pub(crate) fn copy32(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(&bytes[..32]);
    out
}

#[cfg(test)]
pub(crate) fn copy64(bytes: &[u8]) -> [u8; 64] {
    let mut out = [0u8; 64];
    out.copy_from_slice(bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &[u8] = b"idfon-seal-test/1";

    #[test]
    fn keys_have_the_documented_sizes() {
        let (secret, public) = generate().unwrap();
        assert_eq!((secret.len(), public.len()), (SECRET_KEY_LEN, PUBLIC_KEY_LEN));
        assert_eq!(public_key(&secret).unwrap(), public);
        assert!(is_public_key(&public));
        assert!(!is_public_key(&public[..PUBLIC_KEY_LEN - 1]));
    }

    #[test]
    fn both_sides_agree_on_the_shared_secret() {
        let (secret, public) = generate().unwrap();
        let (ciphertext, shared) = encapsulate(&public).unwrap();
        assert_eq!(ciphertext.len(), CIPHERTEXT_LEN);
        assert_eq!(decapsulate(&secret, &ciphertext).unwrap(), shared);
        let (again, other) = encapsulate(&public).unwrap();
        assert_ne!((again, other), (ciphertext, shared), "each encapsulation is fresh");
    }

    /// Altering either half of the ciphertext changes the secret: the
    /// combiner binds ML-KEM and X25519 both.
    #[test]
    fn either_half_of_the_ciphertext_matters() {
        let (secret, public) = generate().unwrap();
        let (ciphertext, shared) = encapsulate(&public).unwrap();
        for index in [0, ML_KEM_CIPHERTEXT_LEN - 1, ML_KEM_CIPHERTEXT_LEN, CIPHERTEXT_LEN - 1] {
            let mut altered = ciphertext.clone();
            altered[index] ^= 1;
            assert_ne!(decapsulate(&secret, &altered).ok(), Some(shared), "byte {index}");
        }
    }

    #[test]
    fn a_sealed_message_opens_with_the_recipient_key_only() {
        let (secret, public) = generate().unwrap();
        let sealed = seal(&public, INFO, b"Ann").unwrap();
        assert_eq!(sealed.len(), 3 + SEAL_OVERHEAD);
        assert_eq!(open(&secret, INFO, &sealed).unwrap(), b"Ann");
        let (stranger, _) = generate().unwrap();
        assert!(open(&stranger, INFO, &sealed).is_err());
    }

    #[test]
    fn info_tampering_and_truncation_fail() {
        let (secret, public) = generate().unwrap();
        let sealed = seal(&public, INFO, b"Ann").unwrap();
        assert!(open(&secret, b"idfon-other/1", &sealed).is_err(), "another purpose");
        for index in [0, CIPHERTEXT_LEN, sealed.len() - 1] {
            let mut altered = sealed.clone();
            altered[index] ^= 1;
            assert!(open(&secret, INFO, &altered).is_err(), "byte {index}");
        }
        assert!(open(&secret, INFO, &sealed[..SEAL_OVERHEAD - 1]).is_err());
        assert_eq!(open(&secret, INFO, &seal(&public, INFO, b"").unwrap()).unwrap(), b"");
    }

    #[test]
    fn malformed_keys_are_refused() {
        let (secret, public) = generate().unwrap();
        assert!(encapsulate(&public[1..]).is_err());
        assert!(decapsulate(&secret[1..], &[0; CIPHERTEXT_LEN]).is_err());
        assert!(decapsulate(&secret, &[0; CIPHERTEXT_LEN - 1]).is_err());
        // A low-order X25519 half (all zeros): aws-lc refuses the agreement.
        let mut low_order = public.clone();
        low_order[ML_KEM_PUBLIC_LEN..].fill(0);
        assert!(encapsulate(&low_order).is_err());
        // The embedded encapsulation key no longer matches its hash.
        let mut corrupt = secret.clone();
        corrupt[ML_KEM_EK_OFFSET] ^= 1;
        assert!(public_key(&corrupt).is_err());
    }
}
