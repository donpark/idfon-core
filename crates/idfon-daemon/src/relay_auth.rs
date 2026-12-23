//! Owner-side relay auto-enrollment (idfon-edge/docs/relay-auth.md §6).
//!
//! When `IDFON_RELAY_ENROLL_URL` points at a relay-auth deployment, the daemon
//! keeps every local identity endpoint and every known peer device endpoint
//! admitted there, and revokes exactly the endpoints that stop existing (set
//! difference against [`Store::relay_admitted`]). Authority comes from an
//! identity key the relay lists in `IDFON_RELAY_ISSUERS`: the owner bootstrap
//! signs a single-use challenge (proof format pinned by
//! `idfon_core::relay_owner_proof_bytes` / `sign_relay_owner_proof`).
//!
//! Deliberately not here yet: caller-side grant enrollment (mint/deliver/
//! `/enroll`) — grants need persisted ticket ids plus `revoke-ticket` handling
//! or revocation becomes ineffective, so that half is a follow-up.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use idfon_core::IdentityKey;
use idfon_protocol::{Identity, Peer};
use tokio::sync::Notify;

use crate::Store;

/// Lease asked for on every upsert. Long enough that a laptop being closed for
/// a week is harmless; the maintenance loop tops up at half-life.
const DEFAULT_LEASE_DAYS: u64 = 30;
/// Maintenance cadence. Only needs to beat the lease half-life; mutations
/// poke the loop for immediacy.
const TICK: Duration = Duration::from_secs(6 * 60 * 60);
/// The first wait after a pass that failed; each further one doubles it, up to
/// [`RETRY_MAX`]. A new contact is off the relay until a pass works.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Reuse a minted token until this long before its server-side expiry
/// (re-minting for every call would grow the server's token table forever).
const TOKEN_REUSE_MARGIN_MS: u64 = 5 * 60 * 1000;

// carried-state: scope=process, ends=the maintenance loop's notified() consumes a stored wake; holds no other state
static POKE: OnceLock<Arc<Notify>> = OnceLock::new();

fn notify() -> Arc<Notify> {
    POKE.get_or_init(|| Arc::new(Notify::new())).clone()
}

/// Wake the maintenance loop after a peer/identity mutation. Safe from sync
/// code and from tests with no runtime; wakes coalesce.
pub fn poke() {
    notify().notify_one();
}

/// Whether a wake is waiting, taken with the question.
#[cfg(test)]
pub fn take_poke() -> bool {
    let notify = notify();
    let waiting = std::pin::pin!(notify.notified());
    waiting.enable()
}

/// Opt-in: `IDFON_RELAY_ENROLL_URL` is the relay-auth owner API base, e.g.
/// `https://relay.example.com:9443`. Unset = this module does nothing.
fn enroll_url() -> Option<String> {
    std::env::var("IDFON_RELAY_ENROLL_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
}

/// `https://relay.example.com:9443/x` -> `https://relay.example.com:9443`,
/// serialized like the WHATWG `URL.origin` relay-auth compares against
/// (default ports omitted).
fn auth_origin(base: &str) -> Result<String> {
    let url = reqwest::Url::parse(base).map_err(|error| anyhow!("bad enroll URL {base}: {error}"))?;
    let host = url.host_str().ok_or_else(|| anyhow!("enroll URL {base} has no host"))?;
    // `port()` is `None` for the scheme's default port, as `URL.origin` omits it.
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    Ok(format!("{}://{}{port}", url.scheme(), host.to_ascii_lowercase()))
}

fn lease_days() -> u64 {
    std::env::var("IDFON_RELAY_ENROLL_LEASE_DAYS")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|days| *days > 0)
        .unwrap_or(DEFAULT_LEASE_DAYS)
}

/// The relay's admission keys are lowercase 64-hex; normalize once so a
/// malformed id never reaches the API (it would 403 "bad endpoint id" and
/// warn on every tick).
fn normalize_endpoint(value: &str) -> Option<String> {
    let lowered = value.trim().to_lowercase();
    (lowered.len() == 64 && lowered.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(lowered)
}

/// Every endpoint id the daemon wants admitted: local identities' transport
/// endpoints plus each peer's primary and additional device endpoints
/// (`Peer::devices` is how a multi-device account reaches all of its devices).
/// Labels are best-effort bookkeeping for the ops view: kinds only, never a
/// name, so the relay's list doesn't show which card goes with which person.
fn desired_endpoints(identities: &[Identity], peers: &[Peer]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut add = |id: &str, label: &str| {
        if let Some(id) = normalize_endpoint(id) {
            out.entry(id).or_insert_with(|| label.to_owned());
        }
    };
    for identity in identities {
        if let Some(endpoint) = identity.endpoint_id.as_deref() {
            add(endpoint, "self");
        }
    }
    for peer in peers {
        if let Some(endpoint) = peer.endpoint_id.as_deref() {
            add(endpoint, "contact");
        }
        for device in &peer.devices {
            add(&device.endpoint_id, "contact device");
        }
    }
    out
}

/// What stops being admitted: tracked endpoints that fell out of the desired
/// set (peer removed, device removed, identity deleted — including removals
/// that arrived via state sync). Only ids this daemon tracked are touched:
/// the entries it made. Those of ops or other owners are never revoked here.
fn stale_endpoints(admitted: &BTreeSet<String>, desired: &BTreeMap<String, String>) -> Vec<String> {
    admitted
        .iter()
        .filter(|id| !desired.contains_key(*id))
        .cloned()
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

/// The identity key + transport endpoint an owner bootstrap is bound to.
#[derive(Clone)]
struct Signer {
    /// Lowercase hex public key — must appear in the relay's
    /// `IDFON_RELAY_ISSUERS` for the bootstrap to succeed.
    identity: String,
    /// The identity's transport endpoint id (what connects to the relay).
    endpoint: String,
    key: IdentityKey,
}

/// The relay understood and said no: asking again soon gets the same answer.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// An answer other than success as an error, a [`Refused`] when it is final.
fn unsuccessful(what: &str, status: reqwest::StatusCode, value: &serde_json::Value) -> anyhow::Error {
    let message = format!("{what}: {status} {value}");
    if status.is_client_error() && !matches!(status.as_u16(), 408 | 429) {
        Refused(message).into()
    } else {
        anyhow!(message)
    }
}

fn is_refused(error: &anyhow::Error) -> bool {
    error.is::<Refused>()
}

struct Client {
    base: String,
    lease_days: u64,
    http: reqwest::Client,
    token: tokio::sync::Mutex<Option<(String, u64)>>,
}

impl Client {
    fn new(base: String, lease_days: u64) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| anyhow!("relay-auth http client: {error}"))?;
        Ok(Self {
            base,
            lease_days,
            http,
            token: tokio::sync::Mutex::new(None),
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
        bearer: Option<&str>,
    ) -> Result<(reqwest::StatusCode, serde_json::Value)> {
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(serde_json::to_string(body).map_err(|error| anyhow!(error))?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow!("relay-auth request failed: {error}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| anyhow!("relay-auth response failed: {error}"))?;
        let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        Ok((status, value))
    }

    /// `POST /owner/challenge` + `POST /owner/enroll`. The relay only accepts
    /// identities it lists as issuers (403 on the challenge, no state
    /// written), which is also how a non-owner daemon discovers it is not the
    /// owner. Mints and caches the owner token.
    async fn bootstrap(&self, signer: &Signer) -> Result<String> {
        let challenge = serde_json::json!({
            "identity": signer.identity,
            "endpoint_id": signer.endpoint,
        });
        let (status, value) = self
            .call(reqwest::Method::POST, "/owner/challenge", Some(&challenge), None)
            .await?;
        if !status.is_success() {
            return Err(unsuccessful("owner challenge", status, &value));
        }
        let nonce = value
            .get("nonce")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("owner challenge returned no nonce: {value}"))?;
        // The proof names the origin this daemon is talking to, so a relay
        // only accepts a signature made for it.
        let origin = auth_origin(&self.base)?;
        let signature =
            idfon_core::sign_relay_owner_proof(&signer.key, &signer.identity, &signer.endpoint, nonce, &origin);
        let enroll = serde_json::json!({
            "identity": signer.identity,
            "endpoint_id": signer.endpoint,
            "nonce": nonce,
            "signature": signature,
            "proof": 2,
        });
        let (status, value) = self
            .call(reqwest::Method::POST, "/owner/enroll", Some(&enroll), None)
            .await?;
        if !status.is_success() {
            return Err(unsuccessful("owner enroll", status, &value));
        }
        let token = value
            .get("token")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("owner enroll returned no token: {value}"))?
            .to_owned();
        let expires = value
            .get("expires")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| now_ms() + TOKEN_REUSE_MARGIN_MS);
        *self.token.lock().await = Some((token.clone(), expires));
        Ok(token)
    }

    async fn owner_token(&self, signer: &Signer) -> Result<String> {
        if let Some((token, expires)) = self.token.lock().await.clone() {
            if now_ms() + TOKEN_REUSE_MARGIN_MS < expires {
                return Ok(token);
            }
        }
        self.bootstrap(signer).await
    }

    /// Upsert the admission entry (extends its lease). `lease_days` keeps
    /// hand-made long leases from collapsing to the service default.
    async fn admit(&self, signer: &Signer, endpoint: &str, label: &str) -> Result<()> {
        let body = serde_json::json!({
            "endpoint_id": endpoint,
            "label": label,
            "lease_days": self.lease_days,
        });
        let mut attempt = false;
        loop {
            let token = self.owner_token(signer).await?;
            let (status, value) = self
                .call(reqwest::Method::POST, "/owner/entries", Some(&body), Some(&token))
                .await?;
            if status.is_success() {
                return Ok(());
            }
            if !attempt && is_token_error(status, &value) {
                attempt = true;
                self.token.lock().await.take();
                continue;
            }
            return Err(unsuccessful(&format!("admit {endpoint}"), status, &value));
        }
    }

    /// `true` = gone from the relay-auth state; `false` = the entry belongs to
    /// another identity (not ours to delete — stop tracking it). Errors keep
    /// the id tracked so the next tick retries.
    async fn revoke(&self, signer: &Signer, endpoint: &str) -> Result<bool> {
        let mut attempt = false;
        loop {
            let token = self.owner_token(signer).await?;
            let (status, value) = self
                .call(
                    reqwest::Method::DELETE,
                    &format!("/owner/entries/{endpoint}"),
                    None,
                    Some(&token),
                )
                .await?;
            if status.is_success() {
                return Ok(true);
            }
            if !attempt && is_token_error(status, &value) {
                attempt = true;
                self.token.lock().await.take();
                continue;
            }
            if status.as_u16() == 403
                && value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|error| error.contains("another identity"))
            {
                return Ok(false);
            }
            return Err(unsuccessful(&format!("revoke {endpoint}"), status, &value));
        }
    }

    /// Current leases (`GET /owner/entries`), for the top-up rule below.
    async fn leases(&self, signer: &Signer) -> Result<BTreeMap<String, u64>> {
        let mut attempt = false;
        loop {
            let token = self.owner_token(signer).await?;
            let (status, value) = self
                .call(reqwest::Method::GET, "/owner/entries", None, Some(&token))
                .await?;
            if status.is_success() {
                let mut out = BTreeMap::new();
                if let Some(entries) = value.get("entries").and_then(serde_json::Value::as_array) {
                    for entry in entries {
                        if let (Some(id), Some(expires)) = (
                            entry.get("endpoint_id").and_then(serde_json::Value::as_str),
                            entry.get("lease_expires").and_then(serde_json::Value::as_u64),
                        ) {
                            out.insert(id.to_lowercase(), expires);
                        }
                    }
                }
                return Ok(out);
            }
            if !attempt && is_token_error(status, &value) {
                attempt = true;
                self.token.lock().await.take();
                continue;
            }
            return Err(unsuccessful("list entries", status, &value));
        }
    }
}

fn is_token_error(status: reqwest::StatusCode, value: &serde_json::Value) -> bool {
    status.as_u16() == 401
        || (status.as_u16() == 403
            && value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|error| error.contains("owner token required")))
}

struct Snapshot {
    signers: Vec<Signer>,
    desired: BTreeMap<String, String>,
    admitted: BTreeSet<String>,
}

/// Snapshot what the reconcile needs and release the store lock before any
/// `.await`.
fn snapshot(store: &Arc<Mutex<Store>>) -> Snapshot {
    let state = store.lock().expect("store mutex poisoned");
    let mut signers = Vec::new();
    for identity in &state.identities {
        let (Some(endpoint), Ok(key)) = (
            identity.endpoint_id.as_deref().and_then(normalize_endpoint),
            state.identity_key(&identity.id),
        ) else {
            continue;
        };
        signers.push(Signer {
            identity: key.peer_id(),
            endpoint,
            key,
        });
    }
    Snapshot {
        desired: desired_endpoints(&state.identities, &state.peers),
        admitted: state
            .relay_admitted
            .iter()
            .filter_map(|id| normalize_endpoint(id))
            .collect(),
        signers,
    }
}

/// Records that `endpoint`'s entry is ours to revoke. Saved at once: an entry
/// not on record is never revoked, and lapses only with its lease.
fn track(store: &Arc<Mutex<Store>>, admitted: &mut BTreeSet<String>, endpoint: &str) {
    if admitted.insert(endpoint.to_owned()) {
        persist_admitted(store, admitted);
    }
}

fn untrack(store: &Arc<Mutex<Store>>, admitted: &mut BTreeSet<String>, endpoint: &str) {
    if admitted.remove(endpoint) {
        persist_admitted(store, admitted);
    }
}

fn persist_admitted(store: &Arc<Mutex<Store>>, admitted: &BTreeSet<String>) {
    let mut state = store.lock().expect("store mutex poisoned");
    state.relay_admitted = admitted.iter().cloned().collect();
    state.save_or_warn();
}

/// One pass: admit what is wanted and lapses, revoke what we admitted and is
/// no longer wanted. An error is one worth another pass soon; what the relay
/// refuses is logged and left to the next tick.
async fn reconcile(client: &Client, store: &Arc<Mutex<Store>>, owner: &mut Option<Signer>) -> Result<()> {
    let snapshot = snapshot(store);
    if snapshot.signers.is_empty() {
        return Ok(());
    }
    // Owner authority: the first identity whose key the relay trusts as an
    // issuer. Remembered across ticks (the token cache lives in the client).
    let mut unreachable = None;
    if owner.is_none() {
        for signer in &snapshot.signers {
            match client.owner_token(signer).await {
                Ok(_) => {
                    *owner = Some(signer.clone());
                    break;
                }
                Err(error) if is_refused(&error) => {
                    tracing::debug!(target: "idfon.daemon", identity = %signer.identity, error = %error, "not a relay issuer");
                }
                // Offline, or the relay is down: it may be one.
                Err(error) => unreachable = Some(error),
            }
        }
    }
    let Some(signer) = owner.clone() else {
        if let Some(error) = unreachable {
            return Err(error);
        }
        tracing::info!(target: "idfon.daemon", "relay enrollment skipped: no local identity key is listed in IDFON_RELAY_ISSUERS");
        return Ok(());
    };

    // Top-up rule: skip an upsert while the server-side lease is still long.
    // Keeps hand-made multi-year entries (infra agents) from collapsing to our
    // lease, and turns the loop into "extend before it lapses".
    // Without the list this pass can tell neither what lapses nor whose an
    // entry is, so it does nothing.
    let leases = client.leases(&signer).await.inspect_err(|error| {
        if is_refused(error) {
            // No longer an issuer: look for one again.
            *owner = None;
        }
    })?;
    let now = now_ms();
    let top_up_below = now + client.lease_days * 24 * 60 * 60 * 1000 / 2;

    let mut admitted = snapshot.admitted;
    let mut failed = 0;
    for (endpoint, label) in &snapshot.desired {
        // /owner/enroll already keeps the bootstrapping endpoint alive with an
        // owner-role entry; upserting it here would downgrade it to caller.
        if *endpoint == signer.endpoint {
            track(store, &mut admitted, endpoint);
            continue;
        }
        let lease = leases.get(endpoint).copied().filter(|expires| *expires > now);
        if lease.is_some_and(|expires| expires > top_up_below) {
            continue;
        }
        match client.admit(&signer, endpoint, label).await {
            // An entry that was there without us (an ops entry for an agent
            // that is a contact too) is kept from lapsing, not taken over:
            // removing the contact must not cut the agent off the relay.
            Ok(()) if lease.is_some() => {}
            Ok(()) => track(store, &mut admitted, endpoint),
            Err(error) => {
                failed += u32::from(!is_refused(&error));
                tracing::warn!(target: "idfon.daemon", endpoint = %endpoint, error = %error, "relay admission upsert failed");
            }
        }
    }

    for endpoint in stale_endpoints(&admitted, &snapshot.desired) {
        match client.revoke(&signer, &endpoint).await {
            Ok(true) => untrack(store, &mut admitted, &endpoint),
            Ok(false) => {
                tracing::info!(target: "idfon.daemon", endpoint = %endpoint, "relay entry owned by another identity; leaving it");
                untrack(store, &mut admitted, &endpoint);
            }
            Err(error) => {
                failed += u32::from(!is_refused(&error));
                tracing::warn!(target: "idfon.daemon", endpoint = %endpoint, error = %error, "relay revocation failed; will retry");
            }
        }
    }

    if failed > 0 {
        return Err(anyhow!("{failed} relay entries not updated"));
    }
    Ok(())
}

/// How long until the next pass, unless a change wakes the loop first.
/// `failures` counts the failed passes in a row.
fn next_pass(failures: u32) -> Duration {
    match failures {
        0 => TICK,
        _ => RETRY_FIRST
            .saturating_mul(1u32.checked_shl(failures - 1).unwrap_or(u32::MAX))
            .min(RETRY_MAX),
    }
}

/// Spawn the maintenance loop. No-op unless `IDFON_RELAY_ENROLL_URL` is set.
pub fn spawn(store: Arc<Mutex<Store>>) {
    let Some(base) = enroll_url() else {
        return;
    };
    tokio::spawn(async move {
        let client = match Client::new(base, lease_days()) {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(target: "idfon.daemon", error = %error, "relay enrollment disabled: http client");
                return;
            }
        };
        let notify = notify();
        let mut owner: Option<Signer> = None;
        let mut failures = 0;
        loop {
            match reconcile(&client, &store, &mut owner).await {
                Ok(()) => failures = 0,
                Err(error) => {
                    failures += 1;
                    tracing::warn!(target: "idfon.daemon", error = %error, failures, "relay enrollment failed; will retry");
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(next_pass(failures)) => {}
                _ = notify.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {

    #[test]
    fn auth_origin_matches_url_origin() {
        assert_eq!(
            super::auth_origin("https://Relay.Example.com:9443/").unwrap(),
            "https://relay.example.com:9443"
        );
        assert_eq!(
            super::auth_origin("https://relay.example.com:443").unwrap(),
            "https://relay.example.com"
        );
        assert_eq!(
            super::auth_origin("http://127.0.0.1:9090").unwrap(),
            "http://127.0.0.1:9090"
        );
    }
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use ed25519_dalek::{Signature, Verifier};

    fn identity(id: &str, name: &str, endpoint: &str) -> Identity {
        Identity {
            device_set: None,
            devices_announced: None,
            id: id.into(),
            name: name.into(),
            endpoint_id: Some(endpoint.into()),
            public_key: None,
            active: true,
            share: None,
            anonymous: false,
            handed_out: false,
        }
    }

    fn peer(id: &str, name: &str, endpoint: &str, devices: Vec<(&str, Option<&str>)>) -> Peer {
        Peer {
            device_set: None,
            doorbell_key: None,
            doorbell_key_issued_at: None,
            endpoint_addr_at: None,
            id: id.into(),
            identity: "default".into(),
            name: name.into(),
            endpoint_id: Some(endpoint.into()),
            endpoint_addr: None,
            devices: devices
                .into_iter()
                .map(|(endpoint, label)| idfon_protocol::PeerDevice {
                    endpoint_id: endpoint.into(),
                    endpoint_addr: None,
                    endpoint_addr_at: None,
                    label: label.map(Into::into),
                    device_class: None,
                    capabilities: Vec::new(),
                })
                .collect(),
            aliases: Vec::new(),
            ring_score: None,
            call_mode: None,
            pinned: false,
            instant_call: false,
            tags: Vec::new(),
            visibility: None,
            introduced_by: None,
            share: None,
        }
    }

    #[test]
    fn desired_endpoints_covers_account_devices() {
        let identities = vec![
            identity(
                "default",
                "Personal",
                "aa11111111111111111111111111111111111111111111111111111111111111",
            ),
            // Malformed ids never reach the API.
            identity("broken", "Broken", "not-an-endpoint"),
        ];
        let peers = vec![peer(
            "acct",
            "iPhone",
            "bb22222222222222222222222222222222222222222222222222222222222222",
            vec![(
                "cc33333333333333333333333333333333333333333333333333333333333333",
                Some("iPad"),
            )],
        )];
        let desired = desired_endpoints(&identities, &peers);
        let ids: Vec<&str> = desired.keys().map(String::as_str).collect();
        assert_eq!(
            ids,
            vec![
                "aa11111111111111111111111111111111111111111111111111111111111111",
                "bb22222222222222222222222222222222222222222222222222222222222222",
                "cc33333333333333333333333333333333333333333333333333333333333333",
            ]
        );
        assert_eq!(
            desired["cc33333333333333333333333333333333333333333333333333333333333333"],
            "contact device"
        );
        assert_eq!(
            desired["aa11111111111111111111111111111111111111111111111111111111111111"], "self",
            "no names leave the device"
        );
    }

    #[test]
    fn stale_endpoints_are_the_set_difference() {
        let keep = "aa".to_owned() + &"11".repeat(31);
        let gone = "bb".to_owned() + &"22".repeat(31); // e.g. synced peer removal
        let admitted: BTreeSet<String> = [keep.clone(), gone.clone()].into_iter().collect();
        let desired = BTreeMap::from([(keep.clone(), "phone".to_owned())]);
        assert_eq!(stale_endpoints(&admitted, &desired), vec![gone]);
    }

    /// The requests a scripted relay-auth saw: (method, path, body).
    type Captured = Arc<Mutex<Vec<(String, String, String)>>>;

    /// Scripted relay-auth: captures (method, path, body) and answers from a
    /// canned queue. reqwest may pipeline several requests over one
    /// connection, so the loop keeps reading until EOF.
    fn serve(script: Vec<(u16, String)>) -> (String, Captured) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let captured: Captured = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(script));
        let sink = Arc::clone(&captured);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let script = Arc::clone(&script);
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || loop {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut byte).unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    let length: usize = lines
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body = vec![0u8; length];
                    let mut read = 0;
                    while read < length {
                        match stream.read(&mut body[read..]) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => read += n,
                        }
                    }
                    sink.lock()
                        .expect("captured")
                        .push((method, path, String::from_utf8_lossy(&body).into_owned()));
                    let (status, payload) = script
                        .lock()
                        .expect("script")
                        .pop()
                        .unwrap_or((404, r#"{"error":"exhausted"}"#.into()));
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n{payload}",
                        payload.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        return;
                    }
                });
            }
        });
        (base, captured)
    }

    /// `serve` with the answers in the order they are given.
    fn serve_in_order(mut script: Vec<(u16, String)>) -> (String, Captured) {
        script.reverse();
        serve(script)
    }

    /// What a sign-in as the owner is answered with.
    fn signed_in() -> Vec<(u16, String)> {
        let far = now_ms() + 60 * 60 * 1000;
        vec![
            (200, r#"{"nonce":"0011","expires":0}"#.to_owned()),
            (200, format!(r#"{{"token":"tok","expires":{far}}}"#)),
        ]
    }

    /// The relay's list: each endpoint with the days its lease has left.
    fn entries(list: &[(&str, u64)]) -> (u16, String) {
        let entries: Vec<serde_json::Value> = list
            .iter()
            .map(|(id, days)| {
                serde_json::json!({"endpoint_id": id, "lease_expires": now_ms() + days * 24 * 60 * 60 * 1000})
            })
            .collect();
        (200, serde_json::json!({ "entries": entries }).to_string())
    }

    fn ok() -> (u16, String) {
        (200, "{}".to_owned())
    }

    /// The method and the path of what the relay was asked past the sign-in.
    fn asked(captured: &Captured) -> Vec<String> {
        captured
            .lock()
            .expect("captured")
            .iter()
            .skip(2)
            .map(|(method, path, body)| {
                let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                match body["endpoint_id"].as_str() {
                    Some(endpoint) => format!("{method} {endpoint}"),
                    None => format!("{method} {path}"),
                }
            })
            .collect()
    }

    /// A store whose identity has an endpoint, with these contacts.
    fn store_with(name: &str, contacts: &[&str]) -> (Arc<Mutex<Store>>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("idfond-relay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut state = Store::load(&dir).expect("store");
        state.identities[0].endpoint_id = Some("11".repeat(32));
        for contact in contacts {
            state.peers.push(peer(contact, contact, contact, Vec::new()));
        }
        (Arc::new(Mutex::new(state)), dir)
    }

    /// An entry that was there without us stays when the contact goes: it may
    /// be an agent's, made by hand for years. Only ours is revoked.
    #[tokio::test]
    async fn only_entries_this_daemon_made_are_revoked() {
        let (made, long, short) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        let (store, dir) = store_with("ours", &[&made, &long, &short]);
        let mut script = signed_in();
        script.push(entries(&[(&long, 3650), (&short, 2)]));
        script.extend([ok(), ok()]);
        script.push(entries(&[(&made, 30), (&long, 3650), (&short, 30)]));
        script.push(ok());
        let (base, captured) = serve_in_order(script);
        let client = Client::new(base, 30).expect("client");
        let mut owner = None;
        reconcile(&client, &store, &mut owner).await.expect("first pass");
        assert_eq!(
            asked(&captured),
            [
                "GET /owner/entries".to_owned(),
                format!("POST {made}"),
                format!("POST {short}"),
            ],
            "the short lease is kept from lapsing, the long one left alone"
        );
        let saved = Store::load(&dir).expect("saved").relay_admitted;
        assert_eq!(saved, ["11".repeat(32), made.clone()], "on record as ours");

        store.lock().expect("store").peers.clear();
        reconcile(&client, &store, &mut owner).await.expect("second pass");
        assert_eq!(asked(&captured)[4..], [format!("DELETE /owner/entries/{made}")]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Without the relay's list nothing is known about whose an entry is, so
    /// nothing is touched, and the pass is one to try again.
    #[tokio::test]
    async fn nothing_changes_at_the_relay_without_its_list() {
        let (kept, gone) = ("aa".repeat(32), "bb".repeat(32));
        let (store, dir) = store_with("no-list", &[&kept]);
        store.lock().expect("store").relay_admitted = vec![gone];
        let mut script = signed_in();
        script.push((502, "{}".to_owned()));
        let (base, captured) = serve_in_order(script);
        let client = Client::new(base, 30).expect("client");
        assert!(reconcile(&client, &store, &mut None).await.is_err());
        assert_eq!(asked(&captured), ["GET /owner/entries"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Until a pass works a new contact is off the relay: a failed one is an
    /// error, tried again within minutes, not at the next tick six hours on.
    /// What the relay refuses is final and waits for the tick.
    #[tokio::test]
    async fn a_failed_pass_is_tried_again_soon() {
        let contact = "aa".repeat(32);
        let (store, dir) = store_with("retry", &[&contact]);
        let pass = async |script: Vec<(u16, String)>| {
            let (base, _) = serve_in_order(script);
            let client = Client::new(base, 30).expect("client");
            reconcile(&client, &store, &mut None).await
        };
        assert!(
            pass(vec![(503, "{}".to_owned())]).await.is_err(),
            "the relay is restarting"
        );
        let refusal = |error: &str| (403, serde_json::json!({ "error": error }).to_string());
        assert!(pass(vec![refusal("not an issuer")]).await.is_ok());
        let mut admit_fails = signed_in();
        admit_fails.extend([entries(&[]), (500, "{}".to_owned())]);
        assert!(pass(admit_fails).await.is_err());
        let mut admit_refused = signed_in();
        admit_refused.extend([entries(&[]), refusal("entry belongs to another identity")]);
        assert!(pass(admit_refused).await.is_ok());
        assert_eq!(store.lock().expect("store").relay_admitted, ["11".repeat(32)]);

        let minutes = |failures| next_pass(failures).as_secs() / 60;
        assert_eq!(next_pass(0), TICK);
        assert_eq!([1, 2, 3, 4].map(minutes), [1, 2, 4, 8]);
        assert_eq!([7, 33, u32::MAX].map(minutes), [60, 60, 60]);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn signer() -> Signer {
        let key = idfon_core::IdentityKey::decode(&"07".repeat(32)).expect("fixed key");
        let endpoint = "11".repeat(32);
        Signer {
            identity: key.peer_id(),
            endpoint: endpoint.clone(),
            key,
        }
    }

    #[tokio::test]
    async fn client_wire_shapes_match_the_service() {
        let far = now_ms() + 60 * 60 * 1000;
        let (base, captured) = serve(vec![
            // The queue is LIFO: last queued is served first.
            (200, format!(r#"{{"revoked":"22{}"}}"#, "22".repeat(31))),
            (200, r#"{"endpoint_id":"x","lease_expires":1}"#.to_owned()),
            (
                200,
                format!(r#"{{"token":"tok.abc","expires":{far},"endpoint_id":"x"}}"#),
            ),
            (
                200,
                r#"{"nonce":"00112233445566778899aabbccddeeff","expires":0}"#.to_owned(),
            ),
        ]);
        let client = Client::new(base, 30).expect("client");
        let signer = signer();

        // Owner bootstrap: the proof over the wire verifies against the
        // identity key — the exact cross-language contract.
        client.bootstrap(&signer).await.expect("bootstrap");
        {
            let captured = captured.lock().expect("captured");
            // Compare parsed bodies: key order depends on serde_json's
            // `preserve_order`, which any crate in the build can turn on.
            assert_eq!(
                (captured[0].0.as_str(), captured[0].1.as_str()),
                ("POST", "/owner/challenge")
            );
            let challenge: serde_json::Value = serde_json::from_str(&captured[0].2).expect("json");
            assert_eq!(
                challenge,
                serde_json::json!({"endpoint_id": signer.endpoint, "identity": signer.identity})
            );
            let enroll: serde_json::Value = serde_json::from_str(&captured[1].2).expect("json");
            assert_eq!(enroll["nonce"], "00112233445566778899aabbccddeeff");
            assert_eq!(enroll["identity"], signer.identity);
            assert_eq!(enroll["endpoint_id"], signer.endpoint);
            assert_eq!(enroll["proof"], 2);
            let proof = idfon_core::relay_owner_proof_bytes(
                &signer.identity,
                &signer.endpoint,
                "00112233445566778899aabbccddeeff",
                &auth_origin(&client.base).expect("origin"),
            );
            let raw = hex::decode(enroll["signature"].as_str().expect("signature")).expect("hex");
            let signature = Signature::from_bytes(<&[u8; 64]>::try_from(raw.as_slice()).expect("64 bytes"));
            signer
                .key
                .verifying_key()
                .verify(&proof, &signature)
                .expect("proof verifies");
        }

        // Admit: bearer + lease_days; then revoke: DELETE on the entry path.
        let endpoint = "22".repeat(32);
        client.admit(&signer, &endpoint, "phone").await.expect("admit");
        assert!(client.revoke(&signer, &endpoint).await.expect("revoke"));
        {
            let captured = captured.lock().expect("captured");
            assert_eq!(captured.len(), 4, "token is cached; no second bootstrap");
            assert_eq!(captured[2].0, "POST");
            assert_eq!(captured[2].1, "/owner/entries");
            let body: serde_json::Value = serde_json::from_str(&captured[2].2).expect("json");
            assert_eq!(body["endpoint_id"], endpoint);
            assert_eq!(body["label"], "phone");
            assert_eq!(body["lease_days"], 30);
            assert_eq!(
                captured[3],
                ("DELETE".into(), format!("/owner/entries/{endpoint}"), String::new(),)
            );
        }
    }

    #[tokio::test]
    async fn admit_retries_once_on_a_rejected_token() {
        // Request order: challenge, enroll, entries (403 token), challenge,
        // enroll, entries (200). The queue is LIFO.
        let (base, captured) = serve(vec![
            (200, r#"{"endpoint_id":"x","lease_expires":1}"#.to_owned()),
            (
                200,
                format!(
                    r#"{{"token":"tok.new","expires":{},"endpoint_id":"x"}}"#,
                    now_ms() + 60_000
                ),
            ),
            (200, r#"{"nonce":"aabb","expires":0}"#.to_owned()),
            (403, r#"{"error":"owner token required"}"#.to_owned()),
            (
                200,
                format!(
                    r#"{{"token":"tok.old","expires":{},"endpoint_id":"x"}}"#,
                    now_ms() + 60_000
                ),
            ),
            (200, r#"{"nonce":"0011","expires":0}"#.to_owned()),
        ]);
        let client = Client::new(base, 30).expect("client");
        let signer = signer();
        client
            .admit(&signer, &"33".repeat(32), "x")
            .await
            .expect("admit after retry");
        let captured = captured.lock().expect("captured");
        let paths: Vec<&str> = captured.iter().map(|(_, p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/owner/challenge",
                "/owner/enroll",
                "/owner/entries",
                "/owner/challenge",
                "/owner/enroll",
                "/owner/entries",
            ]
        );
    }
}
