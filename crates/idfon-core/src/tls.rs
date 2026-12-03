//! TLS for every iroh endpoint: hybrid post-quantum key exchange.
//!
//! iroh's presets pick rustls' `ring` provider whenever iroh's default
//! `tls-ring` feature is on, and `ring` has no ML-KEM: calls, messages and
//! files would get X25519 only, which a future quantum computer can decrypt
//! from a recording. Every endpoint therefore starts from [`builder`].
//!
//! The builder also requires relay protocol v3 (iroh-relay 1.6), which binds
//! the relay handshake signature to the relay's URL. With v2 or older, a
//! relay this endpoint connects to can replay the signature to another relay
//! and take over the endpoint's slot there. The cost: relays that don't offer
//! v3 (older than iroh-relay 1.6, or no `relay_urls` configured) are
//! unusable, both as our home relay and as a peer's home relay.
//!
//! It starts from no preset: no relays, no address lookup. iroh's N0 preset
//! would add n0's public relays and publish every endpoint's address to n0's
//! DNS; [`crate::relay`] sets the relays and the lookup instead. And it sends
//! only through relays in its own map (`relay_map_only`), so a peer's address
//! that names another relay (n0's, from an old contact card) never makes it
//! connect there.

use std::sync::Arc;

use iroh::{
    endpoint::{presets, Builder},
    Endpoint, RelayProtocolVersion,
};
use rustls::crypto::{aws_lc_rs, CryptoProvider};

/// aws-lc-rs with key exchange groups in preference order: hybrid
/// X25519MLKEM768 first; X25519 and the NIST curves remain for peers and
/// relays without ML-KEM. Never a standalone ML-KEM group: the ECC half is
/// what still protects the session if ML-KEM breaks (SIKE did, suddenly).
pub fn crypto_provider() -> Arc<CryptoProvider> {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
    Arc::new(CryptoProvider {
        kx_groups: vec![X25519MLKEM768, X25519, SECP256R1, SECP384R1],
        ..aws_lc_rs::default_provider()
    })
}

/// An empty builder (no relays, no address lookup) with [`crypto_provider`],
/// relay protocol v3 or later, and sends through relays in its map only.
/// Bind sites use [`crate::relay::endpoint_builder`], which adds the relays.
pub fn builder() -> Builder {
    Endpoint::builder(presets::Empty)
        .crypto_provider(crypto_provider())
        .min_relay_protocol_version(RelayProtocolVersion::V3)
        .relay_map_only(true)
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;

    use super::*;

    #[test]
    fn prefers_hybrid_and_never_offers_standalone_ml_kem() {
        let groups: Vec<_> = crypto_provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
        for standalone in [NamedGroup::MLKEM512, NamedGroup::MLKEM768, NamedGroup::MLKEM1024] {
            assert!(!groups.contains(&standalone), "{standalone:?} has no ECC half");
        }
    }
}
