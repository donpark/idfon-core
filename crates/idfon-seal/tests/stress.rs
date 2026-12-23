//! What reaches the phone sealed, under changed input (crates/idfon-stress):
//! the sealed bytes, and the plaintext inside them, which anyone who holds the
//! recipient's public key can write. Nothing panics, and nothing changed opens.

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use idfon_seal::{doorbell, holler};

#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

const NOW: u64 = 1_800_000_000;

fn signer() -> (Ed25519KeyPair, [u8; 32]) {
    let pair = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).expect("a key");
    let id = pair.public_key().as_ref().try_into().expect("32 bytes");
    (pair, id)
}

fn sign(pair: &Ed25519KeyPair) -> impl FnOnce(&[u8]) -> [u8; 64] + '_ {
    |message| pair.sign(message).as_ref().try_into().expect("64 bytes")
}

fn a_holler(sender: [u8; 32]) -> holler::Holler {
    holler::Holler {
        sender,
        name: "Mom".into(),
        sent_at: NOW,
        urgency: holler::Urgency::Urgent,
        holler_id: [1; 16],
        phrase_id: [2; 16],
        phrase_digest: [3; 16],
        text: "Call me back".into(),
    }
}

#[test]
fn sealed_bytes() {
    let (secret, public) = idfon_seal::generate().expect("a key pair");
    let (pair, id) = signer();
    let bell = doorbell::seal(&public, &id, "Mom", NOW, sign(&pair)).expect("seals");
    let shout = holler::seal(&public, &a_holler(id), sign(&pair)).expect("seals");
    idfon_stress::bytes("sealed bytes", &[&bell, &shout], |sealed| {
        assert_eq!(doorbell::open(&secret, sealed, NOW).is_ok(), sealed == bell);
        assert_eq!(holler::open(&secret, sealed, NOW).is_ok(), sealed == shout);
    });
    idfon_stress::bytes("keys", &[&public, &secret], |key| {
        let _ = idfon_seal::is_public_key(key);
        let _ = idfon_seal::public_key(key);
        let _ = doorbell::open(key, &bell, NOW);
        if let Ok(sealed) = idfon_seal::seal(key, b"info", b"x") {
            assert_eq!(sealed.len(), idfon_seal::SEAL_OVERHEAD + 1);
        }
    });
}

#[test]
fn what_is_sealed() {
    let (secret, public) = idfon_seal::generate().expect("a key pair");
    let (pair, id) = signer();
    let bell = doorbell::seal(&public, &id, "Mom", NOW, sign(&pair)).expect("seals");
    let bell = idfon_seal::open(&secret, doorbell::INFO, &bell).expect("opens");
    let shout = holler::seal(&public, &a_holler(id), sign(&pair)).expect("seals");
    let shout = idfon_seal::open(&secret, holler::INFO, &shout).expect("opens");
    idfon_stress::bytes("what is sealed", &[&bell, &shout], |plaintext| {
        let sealed = idfon_seal::seal(&public, doorbell::INFO, plaintext).expect("seals");
        assert_eq!(doorbell::open(&secret, &sealed, NOW).is_ok(), plaintext == bell);
        let sealed = idfon_seal::seal(&public, holler::INFO, plaintext).expect("seals");
        assert_eq!(holler::open(&secret, &sealed, NOW).is_ok(), plaintext == shout);
    });
}

/// Any time either phone's clock may read.
#[test]
fn times() {
    let (secret, public) = idfon_seal::generate().expect("a key pair");
    let (pair, id) = signer();
    idfon_stress::rounds("sealed times", |rng| {
        let (sent, now) = (rng.number(), rng.number());
        let bell = doorbell::seal(&public, &id, "Mom", sent, sign(&pair)).expect("seals");
        if doorbell::open(&secret, &bell, now).is_ok() {
            assert!(now.saturating_sub(sent) <= doorbell::MAX_AGE_SECS);
        }
    });
}
