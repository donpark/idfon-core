//! The C ABI. The apps declare it by hand (idfon-ios `Idfon-Bridging.h` and
//! `NotificationService/Seal-Bridging.h`, idfon-mac `IdfonFFI.h`); keep them
//! in step with this file.
//!
//! Buffers have fixed sizes: a secret key is [`SECRET_KEY_LEN`] (2432)
//! bytes, a public key [`PUBLIC_KEY_LEN`] (1216), a ciphertext
//! [`CIPHERTEXT_LEN`] (1120) and a shared secret [`SHARED_SECRET_LEN`] (32).
//! The key functions return 0 on success and -1 on failure;
//! `idfon_seal_seal` and `idfon_seal_open` return the number of bytes
//! written, or -1 (a bad key or message, or `out_cap` too small).
//!
//! `idfon_doorbell_open` opens a message doorbell ([`crate::doorbell`]) and
//! `idfon_holler_open` a holler ([`crate::holler`]); only the daemon seals
//! them (it holds the account key the sender signs with).

use crate::{doorbell, holler, CIPHERTEXT_LEN, PUBLIC_KEY_LEN, SECRET_KEY_LEN, SHARED_SECRET_LEN};

/// A fresh key pair into `secret_out` (2432 bytes) and `public_out` (1216).
///
/// # Safety
/// Both pointers must be valid for writes of those lengths.
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_keypair(secret_out: *mut u8, public_out: *mut u8) -> i32 {
    if secret_out.is_null() || public_out.is_null() {
        return -1;
    }
    let Ok((secret, public)) = crate::generate() else {
        return -1;
    };
    std::ptr::copy_nonoverlapping(secret.as_ptr(), secret_out, SECRET_KEY_LEN);
    std::ptr::copy_nonoverlapping(public.as_ptr(), public_out, PUBLIC_KEY_LEN);
    0
}

/// The public key (1216 bytes) for `secret` (2432).
///
/// # Safety
/// `secret` must be valid for reads of 2432 bytes, `public_out` for writes
/// of 1216.
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_public_key(secret: *const u8, public_out: *mut u8) -> i32 {
    let (Some(secret), false) = (input(secret, SECRET_KEY_LEN), public_out.is_null()) else {
        return -1;
    };
    let Ok(public) = crate::public_key(secret) else {
        return -1;
    };
    std::ptr::copy_nonoverlapping(public.as_ptr(), public_out, PUBLIC_KEY_LEN);
    0
}

/// Encapsulates to `public` (1216 bytes): the ciphertext into
/// `ciphertext_out` (1120), the shared secret into `shared_out` (32).
///
/// # Safety
/// The pointers must be valid for those lengths.
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_encapsulate(
    public: *const u8,
    ciphertext_out: *mut u8,
    shared_out: *mut u8,
) -> i32 {
    let Some(public) = input(public, PUBLIC_KEY_LEN) else {
        return -1;
    };
    if ciphertext_out.is_null() || shared_out.is_null() {
        return -1;
    }
    let Ok((ciphertext, shared)) = crate::encapsulate(public) else {
        return -1;
    };
    std::ptr::copy_nonoverlapping(ciphertext.as_ptr(), ciphertext_out, CIPHERTEXT_LEN);
    std::ptr::copy_nonoverlapping(shared.as_ptr(), shared_out, SHARED_SECRET_LEN);
    0
}

/// Decapsulates `ciphertext` (1120 bytes) with `secret` (2432) into
/// `shared_out` (32). An altered ciphertext still succeeds with a different
/// secret (ML-KEM's implicit rejection): authenticate what you derive.
///
/// # Safety
/// The pointers must be valid for those lengths.
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_decapsulate(secret: *const u8, ciphertext: *const u8, shared_out: *mut u8) -> i32 {
    let (Some(secret), Some(ciphertext)) = (input(secret, SECRET_KEY_LEN), input(ciphertext, CIPHERTEXT_LEN)) else {
        return -1;
    };
    if shared_out.is_null() {
        return -1;
    }
    let Ok(shared) = crate::decapsulate(secret, ciphertext) else {
        return -1;
    };
    std::ptr::copy_nonoverlapping(shared.as_ptr(), shared_out, SHARED_SECRET_LEN);
    0
}

/// Seals `plaintext` to `public` (1216 bytes) for `info` into `out`, which
/// needs `plaintext_len + 1136` bytes. Returns the length written or -1.
///
/// # Safety
/// The pointers must be valid for their lengths (`info` and `plaintext` may
/// be null when their length is 0).
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_seal(
    public: *const u8,
    info: *const u8,
    info_len: usize,
    plaintext: *const u8,
    plaintext_len: usize,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    let (Some(public), Some(info), Some(plaintext)) = (
        input(public, PUBLIC_KEY_LEN),
        input(info, info_len),
        input(plaintext, plaintext_len),
    ) else {
        return -1;
    };
    let Ok(sealed) = crate::seal(public, info, plaintext) else {
        return -1;
    };
    output(&sealed, out, out_cap)
}

/// Opens `sealed` with `secret` (2432 bytes) for `info` into `out` (at
/// least `sealed_len - 1136` bytes). Returns the plaintext length or -1.
///
/// # Safety
/// The pointers must be valid for their lengths (`info` may be null when
/// `info_len` is 0).
#[no_mangle]
pub unsafe extern "C" fn idfon_seal_open(
    secret: *const u8,
    info: *const u8,
    info_len: usize,
    sealed: *const u8,
    sealed_len: usize,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    let (Some(secret), Some(info), Some(sealed)) = (
        input(secret, SECRET_KEY_LEN),
        input(info, info_len),
        input(sealed, sealed_len),
    ) else {
        return -1;
    };
    let Ok(plaintext) = crate::open(secret, info, sealed) else {
        return -1;
    };
    output(&plaintext, out, out_cap)
}

/// Opens a sealed doorbell with our doorbell `secret` (2432 bytes) at `now`
/// (Unix seconds): the sender's peer id, 64 lowercase hex characters, into
/// `sender_out` (64 bytes, no terminator) and the name it gave (UTF-8) into
/// `name_out`, which needs 256 bytes for the longest. Returns the name's
/// length, or -1: it doesn't open, the sender it names didn't sign it for
/// our key, or it is more than two days old.
///
/// # Safety
/// The pointers must be valid for their lengths.
#[no_mangle]
pub unsafe extern "C" fn idfon_doorbell_open(
    secret: *const u8,
    sealed: *const u8,
    sealed_len: usize,
    now: u64,
    sender_out: *mut u8,
    name_out: *mut u8,
    name_cap: usize,
) -> isize {
    let (Some(secret), Some(sealed)) = (input(secret, SECRET_KEY_LEN), input(sealed, sealed_len)) else {
        return -1;
    };
    if sender_out.is_null() {
        return -1;
    }
    let Ok(opened) = doorbell::open(secret, sealed, now) else {
        return -1;
    };
    if opened.name.len() > name_cap || (name_out.is_null() && !opened.name.is_empty()) {
        return -1;
    }
    std::ptr::copy_nonoverlapping(opened.sender_id().as_ptr(), sender_out, 64);
    output(opened.name.as_bytes(), name_out, name_cap)
}

/// Opens a sealed holler with our doorbell `secret` (2432 bytes) at `now`
/// (Unix seconds): the sender's peer id, 64 lowercase hex characters, into
/// `sender_out` (64 bytes, no terminator); its urgency (0 low, 1 normal, 2
/// urgent) into `urgency_out`; when it was sealed (Unix seconds) into
/// `sent_at_out`; the clip's SHA-256 digest into `digest_out` (32) and its
/// AES-256-GCM key into `key_out` (32); and the name it gave (UTF-8) into
/// `name_out`, which needs 256 bytes for the longest. Returns the name's
/// length, or -1: it doesn't open, the sender it names didn't sign it for
/// our key, or it is more than ten minutes old.
///
/// # Safety
/// The pointers must be valid for their lengths.
#[no_mangle]
pub unsafe extern "C" fn idfon_holler_open(
    secret: *const u8,
    sealed: *const u8,
    sealed_len: usize,
    now: u64,
    sender_out: *mut u8,
    urgency_out: *mut u8,
    sent_at_out: *mut u64,
    digest_out: *mut u8,
    key_out: *mut u8,
    name_out: *mut u8,
    name_cap: usize,
) -> isize {
    let (Some(secret), Some(sealed)) = (input(secret, SECRET_KEY_LEN), input(sealed, sealed_len)) else {
        return -1;
    };
    if sender_out.is_null()
        || urgency_out.is_null()
        || sent_at_out.is_null()
        || digest_out.is_null()
        || key_out.is_null()
    {
        return -1;
    }
    let Ok(opened) = holler::open(secret, sealed, now) else {
        return -1;
    };
    if opened.name.len() > name_cap || (name_out.is_null() && !opened.name.is_empty()) {
        return -1;
    }
    std::ptr::copy_nonoverlapping(opened.sender_id().as_ptr(), sender_out, 64);
    *urgency_out = match opened.clip.urgency {
        holler::Urgency::Low => 0,
        holler::Urgency::Normal => 1,
        holler::Urgency::Urgent => 2,
    };
    *sent_at_out = opened.sent_at;
    std::ptr::copy_nonoverlapping(opened.clip.digest.as_ptr(), digest_out, 32);
    std::ptr::copy_nonoverlapping(opened.clip.key.as_ptr(), key_out, 32);
    output(opened.name.as_bytes(), name_out, name_cap)
}

/// `len` bytes at `ptr`; null is only an empty input.
unsafe fn input<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    match (ptr.is_null(), len) {
        (true, 0) => Some(&[]),
        (true, _) => None,
        (false, _) => Some(std::slice::from_raw_parts(ptr, len)),
    }
}

/// Copies `bytes` to `out`; null is only room for nothing (Swift passes a
/// null base address for empty `Data`).
unsafe fn output(bytes: &[u8], out: *mut u8, out_cap: usize) -> isize {
    if bytes.is_empty() {
        return 0;
    }
    if out.is_null() || out_cap < bytes.len() {
        return -1;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
    bytes.len() as isize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SEAL_OVERHEAD;

    /// The C ABI end to end, as the apps call it.
    #[test]
    fn the_c_abi_round_trips() {
        let mut secret = vec![0u8; SECRET_KEY_LEN];
        let mut public = vec![0u8; PUBLIC_KEY_LEN];
        unsafe {
            assert_eq!(idfon_seal_keypair(secret.as_mut_ptr(), public.as_mut_ptr()), 0);
            let mut derived = vec![0u8; PUBLIC_KEY_LEN];
            assert_eq!(idfon_seal_public_key(secret.as_ptr(), derived.as_mut_ptr()), 0);
            assert_eq!(derived, public);

            let (mut ciphertext, mut sent, mut got) = (vec![0u8; CIPHERTEXT_LEN], [0u8; 32], [0u8; 32]);
            assert_eq!(
                idfon_seal_encapsulate(public.as_ptr(), ciphertext.as_mut_ptr(), sent.as_mut_ptr()),
                0
            );
            assert_eq!(
                idfon_seal_decapsulate(secret.as_ptr(), ciphertext.as_ptr(), got.as_mut_ptr()),
                0
            );
            assert_eq!(sent, got);

            let (info, message) = (b"idfon-doorbell/2", br#"{"n":"Ann","i":"acct"}"#);
            let mut sealed = vec![0u8; message.len() + SEAL_OVERHEAD];
            let written = idfon_seal_seal(
                public.as_ptr(),
                info.as_ptr(),
                info.len(),
                message.as_ptr(),
                message.len(),
                sealed.as_mut_ptr(),
                sealed.len(),
            );
            assert_eq!(written, sealed.len() as isize);
            let mut opened = vec![0u8; sealed.len()];
            let read = idfon_seal_open(
                secret.as_ptr(),
                info.as_ptr(),
                info.len(),
                sealed.as_ptr(),
                sealed.len(),
                opened.as_mut_ptr(),
                opened.len(),
            );
            assert_eq!(&opened[..read as usize], message);

            let short = idfon_seal_seal(
                public.as_ptr(),
                info.as_ptr(),
                info.len(),
                message.as_ptr(),
                message.len(),
                sealed.as_mut_ptr(),
                sealed.len() - 1,
            );
            assert_eq!(short, -1, "out too small");
            assert_eq!(idfon_seal_keypair(std::ptr::null_mut(), public.as_mut_ptr()), -1);
            let null_info = idfon_seal_seal(
                public.as_ptr(),
                std::ptr::null(),
                0,
                message.as_ptr(),
                message.len(),
                sealed.as_mut_ptr(),
                sealed.len(),
            );
            assert_eq!(
                null_info,
                sealed.len() as isize,
                "null info with length 0 is empty info"
            );
        }
    }

    /// The doorbell open the phone and its notification extension call.
    #[test]
    fn the_doorbell_opens_through_the_c_abi() {
        use aws_lc_rs::{
            rand::SystemRandom,
            signature::{Ed25519KeyPair, KeyPair},
        };
        let (secret, public) = crate::generate().unwrap();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let mom = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let id = crate::copy32(mom.public_key().as_ref());
        let sealed = doorbell::seal(&public, &id, "Mom", 1_800_000_000, |message| {
            crate::copy64(mom.sign(message).as_ref())
        })
        .unwrap();
        let (mut sender, mut name) = ([0u8; 64], [0u8; doorbell::MAX_NAME_BYTES]);
        let open = |now: u64, sender: &mut [u8; 64], name: &mut [u8; doorbell::MAX_NAME_BYTES]| unsafe {
            idfon_doorbell_open(
                secret.as_ptr(),
                sealed.as_ptr(),
                sealed.len(),
                now,
                sender.as_mut_ptr(),
                name.as_mut_ptr(),
                name.len(),
            )
        };
        let read = open(1_800_000_060, &mut sender, &mut name);
        assert_eq!(&name[..read as usize], b"Mom");
        let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(std::str::from_utf8(&sender).unwrap(), hex);
        assert_eq!(
            open(1_800_000_000 + doorbell::MAX_AGE_SECS + 1, &mut sender, &mut name),
            -1,
            "too old"
        );
    }

    /// The holler open the notification extension calls.
    #[test]
    fn the_holler_opens_through_the_c_abi() {
        use aws_lc_rs::{
            rand::SystemRandom,
            signature::{Ed25519KeyPair, KeyPair},
        };
        let (secret, public) = crate::generate().unwrap();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let mom = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let id = crate::copy32(mom.public_key().as_ref());
        let clip = holler::Clip {
            urgency: holler::Urgency::Normal,
            digest: [3; 32],
            key: [4; 32],
        };
        let sealed = holler::seal(&public, &id, "Mom", 1_800_000_000, &clip, |message| {
            crate::copy64(mom.sign(message).as_ref())
        })
        .unwrap();
        let (mut sender, mut urgency, mut sent_at) = ([0u8; 64], 9u8, 0u64);
        let (mut digest, mut key, mut name) = ([0u8; 32], [0u8; 32], [0u8; doorbell::MAX_NAME_BYTES]);
        let mut open = |now: u64| unsafe {
            idfon_holler_open(
                secret.as_ptr(),
                sealed.as_ptr(),
                sealed.len(),
                now,
                sender.as_mut_ptr(),
                &mut urgency,
                &mut sent_at,
                digest.as_mut_ptr(),
                key.as_mut_ptr(),
                name.as_mut_ptr(),
                name.len(),
            )
        };
        assert_eq!(open(1_800_000_000 + holler::MAX_AGE_SECS + 1), -1, "too old");
        let read = open(1_800_000_030);
        assert_eq!(&name[..read as usize], b"Mom");
        let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(std::str::from_utf8(&sender).unwrap(), hex);
        assert_eq!((urgency, sent_at, digest, key), (1, 1_800_000_000, [3; 32], [4; 32]));
    }
}
