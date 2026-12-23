//! TLS for every iroh endpoint, and every other TLS client in an idfon
//! process: hybrid post-quantum key exchange.
//!
//! Since iroh 1.7 its default provider prefers X25519MLKEM768 too, but iroh
//! has no switch to require it. Every endpoint starts from [`builder`], which
//! sets our provider explicitly: aws-lc-rs with the same groups whichever
//! backend iroh's features pick, and [`KeyExchange::RequireHybrid`]. X25519
//! alone would let a future quantum computer decrypt calls, messages and
//! files from a recording.
//!
//! TLS clients outside iroh (reqwest, tokio-websockets: the speech and LLM
//! providers a voice agent streams call audio to, the edge) use rustls'
//! process-default provider. Every idfon process installs
//! [`crypto_provider`] as that default at startup
//! ([`install_process_default`]) so they offer hybrid first too.
//!
//! [`KeyExchange`] (`tls.key_exchange`, `IDFON_TLS_KEY_EXCHANGE`) says whether
//! iroh connections (peers, relay HTTPS, relay address discovery) only prefer
//! hybrid (the default) or require it. Requiring it refuses peers and relays
//! without ML-KEM, such as iroh before 1.7. TLS 1.3 signs the handshake,
//! so between two endpoints that offer hybrid an attacker can't force X25519
//! either way: requiring it guards against misconfigured and old peers, and is
//! policy. It doesn't cover the process default: we don't run the speech and
//! LLM providers' servers, and a provider without ML-KEM would stop working.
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

use std::{fmt, str::FromStr, sync::Arc};

use iroh::{
    endpoint::{presets, Builder},
    Endpoint, RelayProtocolVersion,
};
use rustls::crypto::{aws_lc_rs, CryptoProvider};

use crate::relay::PolicyParseError;

/// The setting [`key_exchange`] reads (`tls.key_exchange` in config.toml).
pub const KEY_EXCHANGE_SETTING: &str = "IDFON_TLS_KEY_EXCHANGE";

/// Which key exchange iroh connections accept: peers, relay HTTPS and relay
/// address discovery (`tls.key_exchange`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyExchange {
    /// Hybrid X25519MLKEM768 first; X25519 and the NIST curves remain for
    /// peers and relays without ML-KEM.
    #[default]
    PreferHybrid,
    /// X25519MLKEM768 only: peers and relays without ML-KEM can't connect.
    RequireHybrid,
}

impl FromStr for KeyExchange {
    type Err = PolicyParseError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "prefer-hybrid" | "prefer" => Ok(Self::PreferHybrid),
            "require-hybrid" | "require" => Ok(Self::RequireHybrid),
            _ => Err(PolicyParseError::new(value, "prefer-hybrid or require-hybrid")),
        }
    }
}

impl fmt::Display for KeyExchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PreferHybrid => "prefer-hybrid",
            Self::RequireHybrid => "require-hybrid",
        })
    }
}

/// The configured [`KeyExchange`] (env, then config.toml; default
/// [`KeyExchange::PreferHybrid`]). An unknown value fails closed: it is
/// logged and read as [`KeyExchange::RequireHybrid`].
pub fn key_exchange() -> KeyExchange {
    parse_key_exchange(idfon_config::get(KEY_EXCHANGE_SETTING))
}

fn parse_key_exchange(value: Option<String>) -> KeyExchange {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return KeyExchange::default();
    };
    value.parse().unwrap_or_else(|error| {
        tracing::warn!(target: "idfon.tls", "tls.key_exchange: {error}; requiring hybrid");
        KeyExchange::RequireHybrid
    })
}

/// aws-lc-rs with key exchange groups in preference order. Preferring
/// hybrid: X25519MLKEM768 first; X25519 and the NIST curves remain for peers
/// and relays without ML-KEM. Requiring it: X25519MLKEM768 alone. Never a
/// standalone ML-KEM group: the ECC half is what still protects the session
/// if ML-KEM breaks (SIKE did, suddenly).
pub fn crypto_provider(key_exchange: KeyExchange) -> Arc<CryptoProvider> {
    Arc::new(provider(key_exchange))
}

fn provider(key_exchange: KeyExchange) -> CryptoProvider {
    use aws_lc_rs::kx_group::{SECP256R1, SECP384R1, X25519, X25519MLKEM768};
    let kx_groups = match key_exchange {
        KeyExchange::PreferHybrid => vec![X25519MLKEM768, X25519, SECP256R1, SECP384R1],
        KeyExchange::RequireHybrid => vec![X25519MLKEM768],
    };
    CryptoProvider {
        kx_groups,
        ..aws_lc_rs::default_provider()
    }
}

/// Makes [`crypto_provider`] (preferring hybrid, whatever [`key_exchange`]
/// says) rustls' process default, for TLS clients that don't take a provider
/// (reqwest, tokio-websockets). Call first thing at startup: the first
/// install wins. Returns whether the process default now
/// prefers hybrid key exchange; when something installed another provider
/// first (`ring`: X25519 only), logs a warning and returns false.
pub fn install_process_default() -> bool {
    let _ = provider(KeyExchange::PreferHybrid).install_default();
    let hybrid = CryptoProvider::get_default().is_some_and(|installed| {
        installed.kx_groups.first().map(|group| group.name()) == Some(rustls::NamedGroup::X25519MLKEM768)
    });
    if !hybrid {
        tracing::warn!(target: "idfon.tls", "rustls process default doesn't prefer X25519MLKEM768: TLS outside iroh is X25519 only");
    }
    hybrid
}

/// An empty builder (no relays, no address lookup) with [`crypto_provider`]
/// for the configured [`key_exchange`], relay protocol v3 or later, and sends
/// through relays in its map only. Bind sites use
/// [`crate::relay::endpoint_builder`], which adds the relays.
pub fn builder() -> Builder {
    builder_with(key_exchange())
}

/// [`builder`] with `key_exchange` instead of the configured one.
pub fn builder_with(key_exchange: KeyExchange) -> Builder {
    #[expect(clippy::disallowed_methods, reason = "the one every other endpoint starts from")]
    let builder = Endpoint::builder(presets::Empty)
        .crypto_provider(crypto_provider(key_exchange))
        .min_relay_protocol_version(RelayProtocolVersion::V3)
        .relay_map_only(true);
    if crate::relay::on_loopback() {
        return crate::relay::loopback_only(builder);
    }
    builder
}

/// The key exchange group `conn`'s handshake settled on; `None` before the
/// handshake completes.
pub fn negotiated_group(conn: &iroh::endpoint::Connection) -> Option<rustls::NamedGroup> {
    conn.handshake_data()?
        .downcast::<noq_proto::crypto::rustls::HandshakeData>()
        .ok()?
        .negotiated_key_exchange_group
}

/// Whether `group` uses ML-KEM, alone or in a hybrid.
pub fn is_post_quantum(group: rustls::NamedGroup) -> bool {
    use rustls::NamedGroup;
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    )
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;

    use super::*;

    #[test]
    fn the_process_default_prefers_hybrid() {
        assert!(install_process_default());
        let installed = CryptoProvider::get_default().unwrap();
        assert_eq!(
            installed.kx_groups.first().map(|g| g.name()),
            Some(NamedGroup::X25519MLKEM768)
        );
        assert!(install_process_default(), "a second call keeps it");
    }

    /// rustls' aws-lc default offers hybrid first too
    /// (`prefer-post-quantum`), for TLS that bypasses both
    /// [`crypto_provider`] and the process default (reqwest's fallback).
    #[test]
    fn aws_lc_defaults_prefer_hybrid() {
        let first = |provider: &CryptoProvider| provider.kx_groups.first().map(|g| g.name());
        assert_eq!(first(&aws_lc_rs::default_provider()), Some(NamedGroup::X25519MLKEM768));
    }

    #[test]
    fn prefers_hybrid_and_never_offers_standalone_ml_kem() {
        let groups = |key_exchange| -> Vec<_> {
            crypto_provider(key_exchange)
                .kx_groups
                .iter()
                .map(|g| g.name())
                .collect()
        };
        let (prefer, require) = (groups(KeyExchange::PreferHybrid), groups(KeyExchange::RequireHybrid));
        assert_eq!(prefer.first(), Some(&NamedGroup::X25519MLKEM768));
        assert!(prefer.contains(&NamedGroup::X25519));
        assert_eq!(require, [NamedGroup::X25519MLKEM768]);
        for standalone in [NamedGroup::MLKEM512, NamedGroup::MLKEM768, NamedGroup::MLKEM1024] {
            assert!(
                !prefer.contains(&standalone) && !require.contains(&standalone),
                "{standalone:?} has no ECC half"
            );
        }
    }

    #[test]
    fn key_exchange_defaults_to_prefer_and_fails_closed() {
        let parse = |value: Option<&str>| parse_key_exchange(value.map(str::to_string));
        assert_eq!(parse(None), KeyExchange::PreferHybrid);
        assert_eq!(parse(Some(" ")), KeyExchange::PreferHybrid);
        assert_eq!(parse(Some("prefer-hybrid")), KeyExchange::PreferHybrid);
        assert_eq!(parse(Some("Require-Hybrid")), KeyExchange::RequireHybrid);
        assert_eq!(parse(Some("require")), KeyExchange::RequireHybrid);
        assert_eq!(
            parse(Some("x25519")),
            KeyExchange::RequireHybrid,
            "an unknown value never weakens it"
        );
        for policy in [KeyExchange::PreferHybrid, KeyExchange::RequireHybrid] {
            assert_eq!(policy.to_string().parse::<KeyExchange>().unwrap(), policy);
        }
    }
}
