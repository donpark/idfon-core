//! Relay selection: parameter > configuration > default (docs/relay-config.md).
//!
//! Relay selection is never compiled into a binary. Every endpoint bind
//! resolves it at runtime, **per field**, from the highest source that sets it:
//!
//! 1. **parameter** — per-run input: `idfond --relay-…` flags, the apps'
//!    launch args (`-relayurls …`), or [`set_parameter_override`] (the FFI);
//!    `IDFON_RELAY_*` environment variables sit at the bottom of this tier
//!    (headless processes and scripts).
//! 2. **configuration** — the persisted setting: `~/.idfon/relay.conf`.
//!    The apps hold their persisted setting in their own store and pass it
//!    down as a parameter.
//!
//! `urls = "idfon"` ([`IDFON`]) means idfon's relays, whichever they are now
//! ([`crate::relay_list`]).
//!
//! There is no default: with no relay set, binding fails ([`RelayError`]).
//! n0's public relays are never used, and neither is n0's DNS: instead of
//! publishing and looking up addresses there, every endpoint id resolves to
//! the configured relays ([`RelayLookup`]). `none` disables relays (loopback
//! tests, direct-only processes).
//!
//! A relay-only peer (no IP transports) is for enterprise NAT / tests; it is
//! orthogonal to the map and merges sticky-true across sources.
//!
//! `bulk` and `media` say which paths file transfers and call media may use
//! (stream affinity, idfon-home `docs/stream-affinity.md`); they resolve with
//! the same precedence and are applied by [`crate::affinity`].

use std::{fmt, path::PathBuf, str::FromStr, sync::RwLock};

use futures_util::{stream, StreamExt};
use iroh::{
    address_lookup::{self, AddressLookup, EndpointData, EndpointInfo, Item},
    endpoint::Builder,
    EndpointId, RelayMap, RelayMode, RelayUrl, TransportAddr,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayConfig {
    /// Comma-separated `https://…` relay URLs, `idfon` for idfon's relays,
    /// or `none` for no relay.
    /// `None` when the source does not set it (an empty string also counts
    /// as unset).
    pub urls: Option<String>,
    /// Shared bearer token (`shared_token` relays only). `None` = unset.
    pub token: Option<String>,
    /// Drop IP transports: relay-only.
    pub only: bool,
    /// Which paths file transfers may use. `None` = unset.
    pub bulk: Option<BulkPolicy>,
    /// Which paths call media may use. `None` = unset.
    pub media: Option<MediaPolicy>,
}

/// Which paths file-transfer data may use (`relay.bulk`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BulkPolicy {
    /// Direct paths, or any relay except the shared free ones (ours, n0's):
    /// [`crate::affinity::is_shared_relay`].
    #[default]
    Auto,
    /// Direct paths only.
    DirectOnly,
    /// No restriction (iroh's own path scheduling).
    Any,
}

/// Which paths call media may use (`relay.media`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaPolicy {
    /// No restriction: the relay is the fallback when direct paths fail.
    #[default]
    Any,
    /// Direct paths only: media stops while only a relay path is open.
    DirectOnly,
}

/// A policy value that is not one of the accepted words.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown policy {0:?} (expected {1})")]
pub struct PolicyParseError(String, &'static str);

impl PolicyParseError {
    /// `value` is not one of the words in `expected`.
    pub fn new(value: &str, expected: &'static str) -> Self {
        Self(value.to_string(), expected)
    }
}

impl FromStr for BulkPolicy {
    type Err = PolicyParseError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "direct-only" => Ok(Self::DirectOnly),
            "any" => Ok(Self::Any),
            _ => Err(PolicyParseError(value.to_string(), "auto, direct-only or any")),
        }
    }
}

impl FromStr for MediaPolicy {
    type Err = PolicyParseError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "any" => Ok(Self::Any),
            "direct-only" => Ok(Self::DirectOnly),
            _ => Err(PolicyParseError(value.to_string(), "any or direct-only")),
        }
    }
}

impl fmt::Display for BulkPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::DirectOnly => "direct-only",
            Self::Any => "any",
        })
    }
}

impl fmt::Display for MediaPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Any => "any",
            Self::DirectOnly => "direct-only",
        })
    }
}

/// Parses a policy setting named `name`; an empty value is unset, and an
/// unknown word is logged and treated as unset.
pub fn parse_policy<T: FromStr<Err = PolicyParseError>>(name: &str, value: Option<String>) -> Option<T> {
    let value = non_empty(value)?;
    match value.parse() {
        Ok(policy) => Some(policy),
        Err(error) => {
            tracing::warn!(target: "idfon.relay", "{name}: {error}; ignored");
            None
        }
    }
}

impl RelayConfig {
    /// True when this config contributes nothing.
    pub fn is_unset(&self) -> bool {
        self.urls.is_none() && self.token.is_none() && !self.only && self.bulk.is_none() && self.media.is_none()
    }

    /// The effective file-transfer policy (default [`BulkPolicy::Auto`]).
    pub fn bulk(&self) -> BulkPolicy {
        self.bulk.unwrap_or_default()
    }

    /// The effective call-media policy (default [`MediaPolicy::Any`]).
    pub fn media(&self) -> MediaPolicy {
        self.media.unwrap_or_default()
    }

    /// Per-field merge: `over` wins where it sets a field; `only` is sticky.
    fn merged(mut self, over: RelayConfig) -> RelayConfig {
        self.urls = over.urls.or(self.urls);
        self.token = over.token.or(self.token);
        self.only |= over.only;
        self.bulk = over.bulk.or(self.bulk);
        self.media = over.media.or(self.media);
        self
    }

    fn from_env() -> Option<RelayConfig> {
        let urls = non_empty(std::env::var("IDFON_RELAY_URLS").ok());
        let token = non_empty(std::env::var("IDFON_RELAY_TOKEN").ok());
        let only = env_truthy("IDFON_RELAY_ONLY");
        let bulk = parse_policy("IDFON_RELAY_BULK", std::env::var("IDFON_RELAY_BULK").ok());
        let media = parse_policy("IDFON_RELAY_MEDIA", std::env::var("IDFON_RELAY_MEDIA").ok());
        let config = RelayConfig {
            urls,
            token,
            only,
            bulk,
            media,
        };
        (!config.is_unset()).then_some(config)
    }

    /// `[relay]` in `~/.idfon/config.toml` (the legacy `relay.conf` fills
    /// keys it leaves unset; see `idfon_config`).
    fn from_file() -> Option<RelayConfig> {
        let urls = non_empty(idfon_config::file_value("IDFON_RELAY_URLS"));
        let token = non_empty(idfon_config::file_value("IDFON_RELAY_TOKEN"));
        let only = idfon_config::file_value("IDFON_RELAY_ONLY").is_some_and(|value| is_truthy(&value));
        let bulk = parse_policy("relay.bulk", idfon_config::file_value("IDFON_RELAY_BULK"));
        let media = parse_policy("relay.media", idfon_config::file_value("IDFON_RELAY_MEDIA"));
        let config = RelayConfig {
            urls,
            token,
            only,
            bulk,
            media,
        };
        (!config.is_unset()).then_some(config)
    }

    /// Whether idfon's relays are among them, so that a relay added to the
    /// list ([`crate::relay_list`]) matters to this process.
    pub fn uses_idfon(&self) -> bool {
        self.urls.as_deref().is_some_and(|urls| urls.split(',').any(is_idfon))
    }

    /// The effective relay map: `Custom` for a URL list or `idfon`,
    /// `Disabled` for `none`. Unset or unparseable is an error, never a
    /// fallback.
    pub fn relay_mode(&self) -> Result<RelayMode, RelayError> {
        let urls = self.urls.as_deref().ok_or(RelayError::Unset)?;
        relay_mode_from(urls, self.token.as_deref())
    }

    /// No relay: direct paths only (`urls = "none"`).
    pub fn disabled() -> RelayConfig {
        RelayConfig {
            urls: Some(NONE.into()),
            ..RelayConfig::default()
        }
    }
}

/// The `urls` value that disables relays.
pub const NONE: &str = "none";

/// The `urls` value that means idfon's relays ([`crate::relay_list`]): alone,
/// their live map; in a list with others, the ones known when it is read.
pub const IDFON: &str = "idfon";

fn is_idfon(word: &str) -> bool {
    word.trim().eq_ignore_ascii_case(IDFON)
}

/// Why an endpoint can't be built: relay selection has no default.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RelayError {
    #[error(
        "no relay configured: set IDFON_RELAY_URLS, --relay-urls, or relay.urls in \
         ~/.idfon/config.toml (\"idfon\" for idfon's relays, \"none\" for no relay)"
    )]
    Unset,
    #[error("invalid relay URLs {0:?}: expected comma-separated relay URLs, \"idfon\" or \"none\"")]
    Invalid(String),
}

/// Per-run parameter override of the relay selection (`urls`, `token`,
/// `only`). Empty/`None` fields stay unset and are filled from lower tiers;
/// [`RelayConfig::default`] clears the override entirely. The path policy
/// has its own slot ([`set_parameter_policy`]), so neither call clears the
/// other.
pub fn set_parameter_override(config: RelayConfig) {
    let config = RelayConfig {
        bulk: None,
        media: None,
        ..config
    };
    let mut slot = PARAMETER.write().expect("relay parameter poisoned");
    *slot = (!config.is_unset()).then_some(config);
}

/// Per-run parameter override of the path policy. `None` leaves a field to
/// the lower tiers.
pub fn set_parameter_policy(bulk: Option<BulkPolicy>, media: Option<MediaPolicy>) {
    *POLICY.write().expect("relay policy poisoned") = (bulk, media);
}

// carried-state: scope=setting+launch, ends=replaced by the next set_parameter_override / set_parameter_policy
static PARAMETER: RwLock<Option<RelayConfig>> = RwLock::new(None);
static POLICY: RwLock<(Option<BulkPolicy>, Option<MediaPolicy>)> = RwLock::new((None, None));

/// The effective relay config: parameter > env > `~/.idfon/relay.conf` > default.
pub fn resolve() -> RelayConfig {
    let (bulk, media) = *POLICY.read().expect("relay policy poisoned");
    let policy = RelayConfig {
        bulk,
        media,
        ..RelayConfig::default()
    };
    let parameter = PARAMETER
        .read()
        .expect("relay parameter poisoned")
        .clone()
        .unwrap_or_default()
        .merged(policy);
    resolve_from(
        (!parameter.is_unset()).then_some(parameter),
        RelayConfig::from_env(),
        RelayConfig::from_file(),
    )
}

fn resolve_from(parameter: Option<RelayConfig>, env: Option<RelayConfig>, file: Option<RelayConfig>) -> RelayConfig {
    let mut config = RelayConfig::default();
    for source in [file, env, parameter].into_iter().flatten() {
        config = config.merged(source);
    }
    config
}

/// The endpoint builder every bind site uses: hybrid post-quantum TLS
/// ([`crate::tls`]) and the resolved relay selection. Fails when no relay is
/// configured.
pub fn endpoint_builder() -> Result<Builder, RelayError> {
    apply(crate::tls::builder(), &resolve())
}

/// Whether this process's endpoints bind 127.0.0.1 only. `.cargo/config.toml`
/// sets it for everything cargo runs, so for every test, here and in the repos
/// that build on this one. On every interface, the macOS firewall asks about
/// each new test binary (every version or dependency change makes one), and
/// drops what comes to the LAN addresses until someone answers. Clippy refuses
/// an endpoint that doesn't start from [`crate::tls::builder`] (`clippy.toml`).
pub fn on_loopback() -> bool {
    std::env::var_os("IDFON_TEST_LOOPBACK").is_some_and(|value| value == "1")
}

/// Has `builder` open no port that another device can reach: it binds
/// 127.0.0.1, and asks no router for a port mapping. For tests that need an
/// endpoint not made by [`crate::tls::builder`].
#[doc(hidden)]
pub fn loopback_only(builder: Builder) -> Builder {
    builder
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .clear_ip_transports()
        .bind_addr(std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)))
        .expect("a loopback address is valid")
}

/// For tests that need no relay.
#[doc(hidden)]
pub fn test_without_relay() {
    set_parameter_override(RelayConfig::disabled());
}

/// Applies a config to a builder: its relay map and [`RelayLookup`], or no
/// relay for `none`; no IP transports when relay-only.
pub fn apply(builder: Builder, config: &RelayConfig) -> Result<Builder, RelayError> {
    let mut builder = match config.relay_mode()? {
        RelayMode::Custom(map) => builder
            .address_lookup(RelayLookup::new(&map))
            .relay_mode(RelayMode::Custom(map)),
        mode => builder.relay_mode(mode),
    };
    if config.only {
        builder = builder.clear_ip_transports();
    }
    if let Some(ca) = ca_override() {
        builder = builder.ca_tls_config(ca);
    }
    Ok(builder)
}

/// Waits until `endpoint` has an address a peer can dial: its home relay
/// ([`iroh::Endpoint::online`]), or with relays off (`none`), a direct
/// address (`online` alone would wait forever). No timeout: callers bound it.
pub async fn dialable(endpoint: &iroh::Endpoint) {
    use iroh::Watcher as _;
    if !matches!(resolve().relay_mode(), Ok(RelayMode::Disabled)) {
        endpoint.online().await;
        return;
    }
    let mut addr = endpoint.watch_addr();
    while addr.get().ip_addrs().next().is_none() {
        if addr.updated().await.is_err() {
            return;
        }
    }
}

/// Address lookup that answers every endpoint id with every relay in the map,
/// one added since the endpoint was bound included.
///
/// It replaces n0's DNS (pkarr): nothing is published anywhere, and a peer
/// known only by its id (a live ticket, a card whose relay is someone
/// else's) is reached through our relays. iroh asks it whenever a
/// connection has no working path yet, so a stored address naming another
/// relay still gets ours as paths.
///
/// With several relays (one per region), iroh sends a dial's first packets
/// through every one; the peer's home relay delivers them (as does any relay
/// the peer is connected to), and the connection stays there
/// (`tests/multi_relay.rs`). That costs the dialer a
/// connection to each relay (closed after 60 s idle), so it suits a handful
/// of relays, not dozens (docs/relay-config.md, "Several relays").
#[derive(Debug, Clone)]
pub struct RelayLookup {
    /// Shared with the endpoint, not a copy.
    map: RelayMap,
}

impl RelayLookup {
    pub fn new(map: &RelayMap) -> Self {
        Self { map: map.clone() }
    }
}

impl AddressLookup for RelayLookup {
    fn resolve(
        &self,
        endpoint_id: EndpointId,
    ) -> Option<stream::BoxStream<'static, Result<Item, address_lookup::Error>>> {
        if self.map.is_empty() {
            return None;
        }
        let relays: Vec<RelayUrl> = self.map.urls();
        let data = EndpointData::new(relays.into_iter().map(TransportAddr::Relay).collect());
        let item = Item::new(EndpointInfo::from_parts(endpoint_id, data), "idfon-relay", None);
        Some(stream::iter([Ok(item)]).boxed())
    }
}

/// Trust anchors for a relay with a private CA (`IDFON_RELAY_CA_FILE`, a PEM
/// bundle). The relay client verifies against Mozilla's roots by default, so a
/// self-signed relay (a lab, or a self-hosted relay with its own CA) is
/// unreachable without this. Peer connections are unaffected: they use raw
/// public keys, not PKI.
fn ca_override() -> Option<iroh::tls::CaTlsConfig> {
    use rustls_pki_types::{pem::PemObject, CertificateDer};
    let path = idfon_config::get("IDFON_RELAY_CA_FILE")?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .ok()?
        .filter_map(Result::ok)
        .collect();
    (!certs.is_empty()).then(|| iroh::tls::CaTlsConfig::custom_roots(certs))
}

/// The persisted configuration file: `~/.idfon/config.toml` (`[relay]`).
pub fn config_path() -> PathBuf {
    idfon_config::paths::config_file()
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn env_truthy(name: &str) -> bool {
    is_truthy(&std::env::var(name).unwrap_or_default())
}

fn is_truthy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

fn relay_mode_from(urls: &str, token: Option<&str>) -> Result<RelayMode, RelayError> {
    if urls.trim().eq_ignore_ascii_case(NONE) {
        return Ok(RelayMode::Disabled);
    }
    if is_idfon(urls) {
        // The shared map itself. The token is another relay's: ours take none.
        return Ok(RelayMode::Custom(crate::relay_list::map()));
    }
    let invalid = || RelayError::Invalid(urls.to_string());
    let list: Vec<&str> = urls.split(',').map(str::trim).filter(|url| !url.is_empty()).collect();
    if list.is_empty() {
        return Err(invalid());
    }
    let with_idfon = list.iter().any(|word| is_idfon(word));
    let configs = list
        .into_iter()
        .filter(|word| !is_idfon(word))
        .map(|url| {
            let url: RelayUrl = url.parse().map_err(|_| invalid())?;
            // A plain-http relay is a loopback dev relay (`iroh-relay --dev`):
            // no TLS, so no QUIC address discovery. Probing for it would hold
            // the first net report (and homing) for its 3 s timeout.
            Ok(match url.scheme() {
                "http" => iroh::RelayConfig::new(url, None),
                _ => iroh::RelayConfig::from(url),
            })
        })
        .collect::<Result<Vec<_>, RelayError>>()?;
    let map = RelayMap::from_iter(configs);
    let map = match token {
        Some(token) if !token.is_empty() => map.with_auth_token(token),
        _ => map,
    };
    if with_idfon {
        map.extend(&crate::relay_list::map());
    }
    Ok(RelayMode::Custom(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test's endpoint, here and in the repos built on this one: a port
    /// another device could reach has the macOS firewall ask about each new
    /// test binary. Fails if `.cargo/config.toml` loses its setting.
    #[tokio::test]
    async fn a_tests_endpoint_is_reachable_from_this_mac_only() {
        let endpoint = apply(crate::tls::builder(), &RelayConfig::disabled())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let sockets = endpoint.bound_sockets();
        assert!(!sockets.is_empty());
        assert!(sockets.iter().all(|socket| socket.ip().is_loopback()), "{sockets:?}");
    }

    #[test]
    fn is_truthy_accepts_common_flags() {
        assert!(is_truthy("1") && is_truthy("true") && is_truthy(" YES "));
        assert!(!is_truthy("0") && !is_truthy("") && !is_truthy("no"));
    }

    #[test]
    fn relay_mode_from_parses_urls_and_token() {
        assert_eq!(relay_mode_from("", None).err(), Some(RelayError::Invalid("".into())));
        assert!(relay_mode_from("  ,  ", None).is_err());
        assert!(relay_mode_from("not a url", None).is_err());
        assert!(matches!(relay_mode_from(" None ", None), Ok(RelayMode::Disabled)));
        let mode = relay_mode_from(
            "https://relay.example.com, https://relay2.example.com:8443",
            Some("tok"),
        )
        .expect("two relays");
        match mode {
            RelayMode::Custom(map) => assert_eq!(map.len(), 2),
            _ => panic!("expected RelayMode::Custom"),
        }
    }

    /// `idfon` alone is the shared map: what the list learns later reaches the
    /// endpoints already bound. Beside a relay of one's own, idfon's are
    /// added to it, and never see its token.
    #[test]
    fn idfon_means_idfons_relays() {
        let map = |urls: &str, token: Option<&str>| match relay_mode_from(urls, token) {
            Ok(RelayMode::Custom(map)) => map,
            other => panic!("{urls}: {other:?}"),
        };
        let idfons = crate::relay_list::map();
        assert_eq!(map(" Idfon ", Some("tok")), idfons);
        assert!(idfons.relays::<Vec<_>>().iter().all(|relay| relay.auth_token.is_none()));

        let own: RelayUrl = "https://relay.corp:8443".parse().unwrap();
        let mixed = map("https://relay.corp:8443, idfon", Some("tok"));
        assert_eq!(mixed.len(), idfons.len() + 1);
        assert_eq!(mixed.get(&own).unwrap().auth_token.as_deref(), Some("tok"));
        assert!(idfons
            .urls::<Vec<_>>()
            .iter()
            .all(|url| mixed.get(url).unwrap().auth_token.is_none()));
        assert!(!idfons.contains(&own));

        let uses = |urls: &str| {
            RelayConfig {
                urls: Some(urls.into()),
                ..RelayConfig::default()
            }
            .uses_idfon()
        };
        assert!(uses("idfon") && uses("https://relay.corp:8443, idfon"));
        assert!(!uses("none") && !uses("https://relay.corp:8443") && !RelayConfig::default().uses_idfon());
    }

    #[test]
    fn plain_http_relays_skip_quic_address_discovery() {
        let Ok(RelayMode::Custom(map)) = relay_mode_from("http://127.0.0.1:3340, https://relay.example.com", None)
        else {
            panic!("expected RelayMode::Custom");
        };
        let quic = |url: &str| map.get(&url.parse().unwrap()).unwrap().quic.is_some();
        assert!(!quic("http://127.0.0.1:3340"));
        assert!(quic("https://relay.example.com"));
    }

    #[test]
    fn precedence_is_parameter_over_env_over_file_per_field() {
        let file = Some(RelayConfig {
            urls: Some("https://file.example".into()),
            token: Some("file-tok".into()),
            bulk: Some(BulkPolicy::Any),
            media: Some(MediaPolicy::DirectOnly),
            ..RelayConfig::default()
        });
        let env = Some(RelayConfig {
            token: Some("env-tok".into()),
            only: true,
            bulk: Some(BulkPolicy::DirectOnly),
            ..RelayConfig::default()
        });
        let parameter = Some(RelayConfig {
            urls: Some("https://param.example".into()),
            ..RelayConfig::default()
        });
        let config = resolve_from(parameter, env, file);
        assert_eq!(config.urls.as_deref(), Some("https://param.example"));
        assert_eq!(config.token.as_deref(), Some("env-tok"));
        assert!(config.only);
        assert_eq!(config.bulk(), BulkPolicy::DirectOnly);
        assert_eq!(config.media(), MediaPolicy::DirectOnly);
    }

    #[test]
    fn policies_parse_and_default() {
        assert_eq!("auto".parse(), Ok(BulkPolicy::Auto));
        assert_eq!(" Direct-Only ".parse(), Ok(BulkPolicy::DirectOnly));
        assert_eq!("any".parse(), Ok(BulkPolicy::Any));
        assert!("relay".parse::<BulkPolicy>().is_err());
        assert_eq!("direct-only".parse(), Ok(MediaPolicy::DirectOnly));
        assert!("auto".parse::<MediaPolicy>().is_err());
        assert_eq!(parse_policy::<BulkPolicy>("test", Some("bogus".into())), None);
        assert_eq!(parse_policy::<BulkPolicy>("test", Some("  ".into())), None);
        let config = RelayConfig::default();
        assert_eq!(config.bulk(), BulkPolicy::Auto);
        assert_eq!(config.media(), MediaPolicy::Any);
        for policy in [BulkPolicy::Auto, BulkPolicy::DirectOnly, BulkPolicy::Any] {
            assert_eq!(policy.to_string().parse(), Ok(policy));
        }
    }

    #[test]
    fn merge_keeps_lower_policy_fields() {
        let merged = RelayConfig {
            bulk: Some(BulkPolicy::Any),
            ..RelayConfig::default()
        }
        .merged(RelayConfig {
            only: true,
            ..RelayConfig::default()
        });
        assert_eq!(merged.bulk, Some(BulkPolicy::Any));
        assert!(merged.only);
    }

    #[test]
    fn no_relay_configured_is_an_error_not_a_default() {
        let config = resolve_from(None, None, None);
        assert!(config.is_unset());
        assert_eq!(config.relay_mode().err(), Some(RelayError::Unset));
        assert!(apply(crate::tls::builder(), &config).is_err());
        assert!(matches!(RelayConfig::disabled().relay_mode(), Ok(RelayMode::Disabled)));
    }

    #[tokio::test]
    async fn every_id_resolves_to_our_relays() {
        let RelayMode::Custom(map) = relay_mode_from("https://relay.example:8443", None).unwrap() else {
            panic!("expected a custom map");
        };
        let lookup = RelayLookup::new(&map);
        let id = iroh::SecretKey::generate().public();
        let items: Vec<_> = lookup.resolve(id).expect("a result").collect().await;
        let [Ok(item)] = items.as_slice() else {
            panic!("one item: {items:?}")
        };
        assert_eq!(item.endpoint_id(), id);
        let relays: Vec<_> = item.relay_urls().cloned().collect();
        assert_eq!(relays, map.urls::<Vec<_>>());
        assert!(item.ip_addrs().next().is_none());
    }
}
