//! Short public links (idfon-home `docs/public-links.md`): Share Link hands
//! out `https://idfon.net/c/<slug>` instead of a 1 KB add link. The edge keeps
//! the add link behind the slug and serves it to anyone who opens the short
//! link, so what we publish is relay-only: the card's IP addresses would be
//! public there, and they go stale anyway (endpoint id + relay URL don't).
//!
//! `contact.link` publishes (or replaces, or deletes) an identity's own card
//! link, makes a short link for an introduction from `contact.introduce`, or
//! makes an invite: a new short link for one person whose add link carries a
//! swap token (swaps.rs), deleted once it is used.
//! `contact.resolve` reads a short link back into its add link, from
//! `https://idfon.net` or the configured edge only.
//!
//! Who can ask: both RPCs are local only (the unix socket, or the app's
//! in-process daemon); no peer reaches them. `contact.resolve` fetches only
//! `<allowed origin>/c/<slug>` it builds itself, never a host the caller
//! names, and follows no redirects, so a pasted link can't make the phone
//! fetch anything else.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use idfon_protocol::{ErrorCode, Request, Response};

use crate::{error_response, request_identity, request_text, success, Store, TransportMode};

/// How long the statement we show the edge stays valid: it is a bearer
/// ticket, and `url` may name any server.
const STATEMENT_TTL_SECS: u64 = 10 * 60;
/// The capability of that statement: the edge takes it for `/_links/…` only
/// (idfon-edge `links.rs`); nothing else honors it.
const LINK_PUBLISH: &str = "link.publish";
const TIMEOUT: Duration = Duration::from_secs(15);
/// Short links are read from here, or from the configured edge.
const PUBLIC_ORIGIN: &str = "https://idfon.net";
const SLUG_LEN: usize = 10;
const SLUG_ALPHABET: &str = "abcdefghijkmnpqrstuvwxyz23456789";
/// Far more than any answer the edge gives (an add link is about 1 KB).
const MAX_ANSWER_BYTES: usize = 64 * 1024;
const CARD_PATH: &str = "/_links/card";
const CARD_DELETE_PATH: &str = "/_links/card/delete";
const INTRO_PATH: &str = "/_links/intro";
const INVITE_PATH: &str = "/_links/invite";
const INVITE_DELETE_PATH: &str = "/_links/invite/delete";
/// The apps show this sentence as is (IdfonShared `ShortLink.gone`).
const EXPIRED: &str = "This link no longer works. Ask for a new one.";

struct Failure {
    code: ErrorCode,
    message: String,
    retryable: bool,
}

impl Failure {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::InvalidRequest,
            message: message.into(),
            retryable: false,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::Internal,
            message: message.into(),
            retryable: false,
        }
    }

    fn respond(self, request: &Request) -> Response {
        error_response(
            request.id.clone(),
            &request.method,
            self.code,
            self.message,
            self.retryable,
        )
    }
}

/// An endpoint address (iroh `EndpointAddr` JSON) cut to its relay URLs. A
/// public link always carries this, `relay-gate` or not (unlike
/// `card_address`, which strips only in `relay-gate` builds).
/// Without a relay URL the published card couldn't be dialed, so that is
/// `missing`'s failure, never an address-less card.
fn relay_only(endpoint_addr: &str, missing: impl FnOnce() -> Failure) -> Result<String, Failure> {
    let mut addr: iroh::EndpointAddr = serde_json::from_str(endpoint_addr)
        .map_err(|_| Failure::invalid("the card's address is not an endpoint address"))?;
    addr.addrs.retain(|addr| addr.is_relay());
    if addr.addrs.is_empty() {
        return Err(missing());
    }
    Ok(serde_json::to_string(&addr).expect("endpoint address serializes"))
}

/// Our own endpoint has no relay yet (just started, or offline): retry soon.
fn no_relay_yet() -> Failure {
    Failure {
        code: ErrorCode::PeerOffline,
        message: "not connected to a relay yet; try again in a moment".into(),
        retryable: true,
    }
}

/// A stored contact address without a relay URL (an old or direct-only card).
fn subject_has_no_relay() -> Failure {
    Failure::invalid("this contact's card has no relay address, so a short link couldn't reach them")
}

/// One `POST` to the edge: as which identity, under which ref, and what.
struct Publish {
    identity: String,
    account: String,
    path: &'static str,
    body: serde_json::Value,
}

/// The own-card request: the identity's card, relay-only, as contact.export
/// encodes it (`idfon://add/<base64url ticket JSON>`).
fn card_publish(
    state: &Store,
    transport: Option<&Arc<TransportMode>>,
    identity: &str,
    reset: bool,
    delete: bool,
) -> Result<Publish, Failure> {
    let identity = state
        .find_identity(identity)
        .ok_or_else(|| Failure::invalid("unknown identity"))?;
    let account = identity
        .public_key
        .clone()
        .ok_or_else(|| Failure::internal("identity has no key"))?;
    if delete {
        return Ok(Publish {
            identity: identity.id.clone(),
            account,
            path: CARD_DELETE_PATH,
            body: serde_json::json!({}),
        });
    }
    let mut card = crate::contact_ticket_value(state, transport, &identity.id, false)
        .ok_or_else(|| Failure::invalid("identity has no bound endpoint"))?;
    card.endpoint_addr = relay_only(&card.endpoint_addr, no_relay_yet)?;
    Ok(Publish {
        identity: identity.id.clone(),
        account,
        path: CARD_PATH,
        body: serde_json::json!({
            "link": idfon_protocol::vcf::contact_ticket_link(&card),
            "reset": reset,
        }),
    })
}

/// The introduction request: the link from `contact.introduce`, published as
/// the identity that signed it (the edge files it under the introducer), with
/// the card cut to relay-only. Only a token one of our identities signed, for
/// the card it rides with, is published.
fn intro_publish(state: &Store, text: &str) -> Result<Publish, Failure> {
    let mut link = idfon_protocol::vcf::add_link_from_str(text).map_err(Failure::invalid)?;
    let Some(intro) = link.intro.as_ref() else {
        return Err(Failure::invalid(
            "link has no introduction (contact.introduce makes one); leave link out for your own card",
        ));
    };
    let Some(identity) = state
        .identities
        .iter()
        .find(|identity| identity.public_key.as_deref() == Some(intro.introducer.as_str()))
    else {
        return Err(Failure::invalid(
            "the introduction was not made by any of your identities",
        ));
    };
    if intro.subject != link.contact.account_id {
        return Err(Failure::invalid(
            "the introduction is for someone other than the card's owner",
        ));
    }
    if let Err(error) = idfon_core::verify_introduction(intro, crate::introductions::epoch_now()) {
        return Err(Failure::invalid(format!("the introduction does not verify: {error}")));
    }
    let (identity, account) = (identity.id.clone(), intro.introducer.clone());
    link.contact.endpoint_addr = relay_only(&link.contact.endpoint_addr, subject_has_no_relay)?;
    Ok(Publish {
        identity,
        account,
        path: INTRO_PATH,
        body: serde_json::json!({"link": idfon_protocol::vcf::add_link(&link)}),
    })
}

/// The invite request: the identity's card, relay-only, with a fresh swap
/// token (swaps.rs, 7 days) → the plan and the token. Minted last, so a
/// card that can't be published leaves no token behind.
fn invite_publish(
    state: &mut Store,
    transport: Option<&Arc<TransportMode>>,
    identity: &str,
) -> Result<(Publish, String), Failure> {
    let identity = state
        .find_identity(identity)
        .ok_or_else(|| Failure::invalid("unknown identity"))?
        .clone();
    let account = identity
        .public_key
        .clone()
        .ok_or_else(|| Failure::internal("identity has no key"))?;
    let mut card = crate::contact_ticket_value(state, transport, &identity.id, false)
        .ok_or_else(|| Failure::invalid("identity has no bound endpoint"))?;
    card.endpoint_addr = relay_only(&card.endpoint_addr, no_relay_yet)?;
    let (token, _) = crate::swaps::mint(
        state,
        &identity.id,
        crate::swaps::VIA_LINK,
        crate::swaps::INVITE_TTL_SECS,
        crate::introductions::epoch_now(),
    )
    .map_err(|error| Failure::internal(format!("minting the swap token: {error}")))?;
    let link = idfon_protocol::AddLink {
        contact: card,
        intro: None,
        swap: Some(token.clone()),
    };
    Ok((
        Publish {
            identity: identity.id.clone(),
            account,
            path: INVITE_PATH,
            body: serde_json::json!({"link": idfon_protocol::vcf::add_link(&link)}),
        },
        token,
    ))
}

fn flag(request: &Request, name: &str) -> bool {
    request
        .params
        .get(name)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// `contact.link { identity?, reset?, delete?, link?, url? }`:
///
/// - no `link`: publish or refresh the identity's own card link → `{url,
///   slug, expires}` (`reset: true` replaces it: a new slug, the old one
///   stops working); `delete: true` deletes it → `{deleted}`.
/// - `link` (an introduction link from `contact.introduce`): a new short
///   link for it, made as the identity that is the token's introducer
///   (`identity` is not used) → `{url, slug, expires}`.
/// - `invite: true`: a new short link to the identity's card for one person
///   → `{url, slug, expires}` (7 days). Its add link carries a swap token:
///   the first person who adds the card from it is added back without a
///   request, and the link is then deleted (swaps.rs).
///
/// `url` overrides the edge (`IDFON_EDGE_URL`), as for `peer.doorbell`.
pub async fn link_request(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
) -> Response {
    let base = request_text(&request.params, "url").or_else(|| crate::edge_config().0);
    link_with(request, store, transport, base).await
}

async fn link_with(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    base: Option<String>,
) -> Response {
    match publish(request, store, transport, base).await {
        Ok(result) => success(request, result),
        Err(failure) => failure.respond(request),
    }
}

async fn publish(
    request: &Request,
    store: &Arc<Mutex<Store>>,
    transport: Option<&Arc<TransportMode>>,
    base: Option<String>,
) -> Result<serde_json::Value, Failure> {
    let (reset, delete, invite) = (flag(request, "reset"), flag(request, "delete"), flag(request, "invite"));
    if reset && delete {
        return Err(Failure::invalid("reset and delete don't go together"));
    }
    let link = request_text(&request.params, "link");
    if link.is_some() && (reset || delete) {
        return Err(Failure::invalid(
            "reset and delete are for your own card's link; an introduction gets a new link every time",
        ));
    }
    if invite && (link.is_some() || reset || delete) {
        return Err(Failure::invalid(
            "an invite is a new link to your own card every time: leave out link, reset and delete",
        ));
    }
    if link.is_none() && !delete {
        // Our own card goes out: its identity's endpoint must run (the
        // anonymous one starts on first hand-out).
        crate::hand_out_card(store, transport, &request_identity(request))
            .map_err(|error| Failure::internal(format!("starting the identity's endpoint: {error}")))?;
    }
    // The swap token an invite carries: dropped if its link isn't made.
    let mut minted = None;
    let plan = {
        let mut state = store.lock().expect("store mutex poisoned");
        match &link {
            Some(text) => intro_publish(&state, text)?,
            None if invite => {
                let (plan, token) = invite_publish(&mut state, transport, &request_identity(request))?;
                minted = Some(token);
                plan
            }
            None => card_publish(&state, transport, &request_identity(request), reset, delete)?,
        }
    };
    let body = match post(store, base.clone(), &plan).await {
        Ok(body) => body,
        Err(failure) => {
            if let Some(token) = &minted {
                crate::swaps::forget(&mut store.lock().expect("store mutex poisoned"), &plan.identity, token);
            }
            return Err(failure);
        }
    };
    if plan.path == CARD_DELETE_PATH {
        return Ok(serde_json::json!({"deleted": body["deleted"].as_bool().unwrap_or(false)}));
    }
    let Some(short) = body["url"].as_str() else {
        if let Some(token) = &minted {
            crate::swaps::forget(&mut store.lock().expect("store mutex poisoned"), &plan.identity, token);
        }
        return Err(Failure {
            code: ErrorCode::PeerOffline,
            message: "the edge answered without a link".into(),
            retryable: true,
        });
    };
    if let Some(token) = &minted {
        let Some(slug) = body["slug"].as_str() else {
            crate::swaps::forget(&mut store.lock().expect("store mutex poisoned"), &plan.identity, token);
            return Err(Failure {
                code: ErrorCode::PeerOffline,
                message: "the edge answered without a slug".into(),
                retryable: true,
            });
        };
        let mut state = store.lock().expect("store mutex poisoned");
        crate::swaps::set_slug(&mut state, &plan.identity, token, slug, base.clone());
        let data_dir = state.data_dir.clone();
        state
            .save(&data_dir)
            .map_err(|error| Failure::internal(format!("saving the invite: {error}")))?;
    }
    let kind = match (&link, invite) {
        (Some(_), _) => "intro",
        (None, true) => "invite",
        (None, false) => "card",
    };
    tracing::info!(target: "idfon.daemon", kind, "short link published");
    if invite {
        // Online with an edge: a good moment for any used invite still up.
        delete_used_invites_later(Arc::clone(store));
    }
    Ok(serde_json::json!({"url": short, "slug": body["slug"], "expires": body["expires"]}))
}

/// One `POST` of `plan` to the edge, with the identity's statement → the
/// answer's JSON.
async fn post(store: &Arc<Mutex<Store>>, base: Option<String>, plan: &Publish) -> Result<serde_json::Value, Failure> {
    let url = crate::edge_url(base, &plan.account, plan.path).map_err(Failure::invalid)?;
    let ticket = statement(store, &plan.identity)?;
    let response = client()?
        .post(&url)
        .header("x-idfon-ticket", &ticket)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(plan.body.to_string())
        .send()
        .await
        .map_err(unreachable)?;
    let status = response.status();
    let body = read_json(response).await;
    if !status.is_success() {
        return Err(refused(status, &body, "the link"));
    }
    Ok(body)
}

/// Deletes the used invites' short links at the edge in the background
/// (swaps.rs `InviteDelete`): each stays listed until the edge answers, or
/// until it would have expired there anyway. Runs after a swap, after an
/// invite is published and at every start.
pub(crate) fn delete_used_invites_later(store: Arc<Mutex<Store>>) {
    let due = {
        let mut state = store.lock().expect("store mutex poisoned");
        crate::swaps::invite_deletes_due(&mut state, crate::introductions::epoch_now())
    };
    if due.is_empty() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(target: "idfon.daemon", "no runtime to delete used invites' links");
        return;
    };
    runtime.spawn(delete_used_invites(store, due));
}

async fn delete_used_invites(store: Arc<Mutex<Store>>, due: Vec<crate::swaps::InviteDelete>) {
    for delete in due {
        let base = delete.edge.clone().or_else(|| crate::edge_config().0);
        match delete_invite(&store, &delete.identity, &delete.slug, base).await {
            Ok(()) => {
                let mut state = store.lock().expect("store mutex poisoned");
                if crate::swaps::invite_deleted(&mut state, &delete) {
                    state.save_or_warn();
                }
            }
            Err(failure) => {
                tracing::warn!(target: "idfon.daemon", error = %failure.message, "could not delete a used invite's link; tried again later");
            }
        }
    }
}

async fn delete_invite(
    store: &Arc<Mutex<Store>>,
    identity: &str,
    slug: &str,
    base: Option<String>,
) -> Result<(), Failure> {
    let account = store
        .lock()
        .expect("store mutex poisoned")
        .find_identity(identity)
        .and_then(|identity| identity.public_key.clone())
        .ok_or_else(|| Failure::internal("identity has no key"))?;
    let plan = Publish {
        identity: identity.into(),
        account,
        path: INVITE_DELETE_PATH,
        body: serde_json::json!({"slug": slug}),
    };
    post(store, base, &plan).await?;
    tracing::info!(target: "idfon.daemon", "used invite's link deleted");
    Ok(())
}

/// The identity's own statement for the edge (no subject, `link.publish`,
/// ten minutes), as the push registration presents.
fn statement(store: &Arc<Mutex<Store>>, identity: &str) -> Result<String, Failure> {
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() + STATEMENT_TTL_SECS)
        .unwrap_or_default();
    let issued = crate::capability_ticket_issue(
        &Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "link-statement".into(),
            method: "access.ticket".into(),
            params: serde_json::json!({
                "identity": identity,
                "capabilities": [LINK_PUBLISH],
                "expires_at": expires_at.to_string(),
            }),
        },
        store,
    );
    match &issued.body {
        idfon_protocol::ResponseBody::Success { result, .. } => result["ticket"].as_str().map(str::to_owned),
        _ => None,
    }
    .ok_or_else(|| Failure::internal("could not issue the statement the edge asks for"))
}

fn client() -> Result<reqwest::Client, Failure> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| Failure::internal(format!("http client: {error}")))
}

fn unreachable(error: reqwest::Error) -> Failure {
    Failure {
        code: ErrorCode::PeerOffline,
        message: format!("the edge didn't answer: {error}"),
        retryable: true,
    }
}

fn refused(status: reqwest::StatusCode, body: &serde_json::Value, what: &str) -> Failure {
    let reason = body["error"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| status.to_string());
    let message = format!("the edge refused {what}: {reason}");
    let (code, retryable) = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        (ErrorCode::RateLimited, true)
    } else if status.is_server_error() {
        (ErrorCode::PeerOffline, true)
    } else {
        (ErrorCode::InvalidRequest, false)
    };
    Failure {
        code,
        message,
        retryable,
    }
}

/// The answer's JSON (`null` when it isn't JSON or is oversized).
async fn read_json(mut response: reqwest::Response) -> serde_json::Value {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_ANSWER_BYTES {
            return serde_json::Value::Null;
        }
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// The origin (`scheme://host[:port]`) of a base URL.
fn origin_of(base: &str) -> Option<String> {
    let url = url::Url::parse(base.trim()).ok()?;
    matches!(url.scheme(), "https" | "http").then(|| url.origin().ascii_serialization())
}

/// What to fetch for a short link: `<origin>/c/<slug>`, when `text` is one
/// on an allowed origin with a well-formed slug. Built from the origin and
/// slug only (no user info, query or fragment passes through).
fn short_link_target(text: &str, origins: &[String]) -> Result<String, Failure> {
    let not_short = || Failure::invalid("not a short link (https://idfon.net/c/…)");
    let url = url::Url::parse(text.trim()).map_err(|_| not_short())?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(not_short());
    }
    let origin = url.origin().ascii_serialization();
    if !origins.contains(&origin) {
        return Err(Failure::invalid(format!(
            "short links are read from {PUBLIC_ORIGIN} or the configured edge only"
        )));
    }
    let slug = url.path().strip_prefix("/c/").ok_or_else(not_short)?;
    let slug = slug.strip_suffix('/').unwrap_or(slug).to_ascii_lowercase();
    if slug.len() != SLUG_LEN || !slug.chars().all(|ch| SLUG_ALPHABET.contains(ch)) {
        return Err(Failure::invalid("that short link is not well formed"));
    }
    Ok(format!("{origin}/c/{slug}"))
}

/// `contact.resolve { url }` → `{link, expires}`: the add link behind a short
/// link (`https://idfon.net/c/<slug>`, or the configured edge's origin). The
/// link then goes through the usual add flow (`contact.inspect`, `peer.add`).
pub async fn resolve_request(request: &Request) -> Response {
    let mut origins = vec![PUBLIC_ORIGIN.to_owned()];
    origins.extend(crate::edge_config().0.as_deref().and_then(origin_of));
    resolve_with(request, &origins).await
}

async fn resolve_with(request: &Request, origins: &[String]) -> Response {
    match resolve(request, origins).await {
        Ok(result) => success(request, result),
        Err(failure) => failure.respond(request),
    }
}

async fn resolve(request: &Request, origins: &[String]) -> Result<serde_json::Value, Failure> {
    let text = request_text(&request.params, "url").ok_or_else(|| Failure::invalid("url is required"))?;
    let target = short_link_target(&text, origins)?;
    let response = client()?
        .get(&target)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(unreachable)?;
    let status = response.status();
    let body = read_json(response).await;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(Failure::invalid(EXPIRED));
    }
    if !status.is_success() {
        return Err(refused(status, &body, "the short link"));
    }
    let Some(link) = body["link"]
        .as_str()
        .filter(|link| idfon_protocol::vcf::add_link_from_str(link).is_ok())
    else {
        return Err(Failure::invalid("the edge answered without an add link"));
    };
    Ok(serde_json::json!({"link": link, "expires": body["expires"]}))
}

/// Any short link and any card's address, under changed input.
#[cfg(test)]
pub(crate) fn stress(address: &str) {
    let origins = [PUBLIC_ORIGIN.to_owned()];
    let short = format!("{PUBLIC_ORIGIN}/c/{}", "a".repeat(SLUG_LEN));
    idfon_stress::text("short links", &[&short], |text| {
        origin_of(text);
        if let Ok(target) = short_link_target(text, &origins) {
            assert!(target.starts_with(PUBLIC_ORIGIN) && target.len() == short.len());
        }
    });
    assert!(relay_only(address, no_relay_yet).is_ok());
    idfon_stress::text("relay addresses", &[address], |text| {
        if let Ok(addr) = relay_only(text, no_relay_yet) {
            assert!(!addr.contains("\"Ip\""));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use idfon_core::transport::FakeTransport;
    use idfon_protocol::ResponseBody;
    use iroh::EndpointAddr;

    const RELAY: &str = "https://relay.example.test";

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// An address with our relay and two IPs.
    fn full_addr(endpoint: iroh::EndpointId) -> String {
        let addr = EndpointAddr::new(endpoint)
            .with_relay_url(RELAY.parse().unwrap())
            .with_ip_addr("203.0.113.7:4433".parse().unwrap())
            .with_ip_addr("192.168.1.20:4433".parse().unwrap());
        serde_json::to_string(&addr).unwrap()
    }

    #[test]
    fn an_address_without_a_relay_is_refused_not_published() {
        let endpoint = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let ip_only =
            serde_json::to_string(&EndpointAddr::new(endpoint).with_ip_addr("203.0.113.7:4433".parse().unwrap()))
                .unwrap();
        let own = relay_only(&ip_only, no_relay_yet).expect_err("own card refused");
        assert!(own.retryable && own.code == ErrorCode::PeerOffline, "{}", own.message);
        let theirs = relay_only(&ip_only, subject_has_no_relay).expect_err("intro refused");
        assert!(!theirs.retryable && theirs.code == ErrorCode::InvalidRequest);
        let bare = serde_json::to_string(&EndpointAddr::new(endpoint)).unwrap();
        assert!(
            relay_only(&bare, no_relay_yet).is_err(),
            "an empty address is refused too"
        );
        assert_relay_only(&relay_only(&full_addr(endpoint), no_relay_yet).ok().unwrap());
    }

    /// The address kept the relay URL and lost every IP.
    fn assert_relay_only(endpoint_addr: &str) {
        let addr: EndpointAddr = serde_json::from_str(endpoint_addr).unwrap();
        let relay: iroh::RelayUrl = RELAY.parse().unwrap();
        assert_eq!(addr.relay_urls().collect::<Vec<_>>(), [&relay], "relay URL kept");
        assert_eq!(addr.ip_addrs().count(), 0, "IPs stripped: {endpoint_addr}");
    }

    /// A daemon store with the default identity bound to an endpoint whose
    /// ticket carries IPs, and a second identity, `work`, that knows Stella
    /// (whose stored address carries IPs too).
    struct Node {
        dir: std::path::PathBuf,
        store: Arc<Mutex<Store>>,
        transport: Arc<TransportMode>,
    }

    impl Node {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "idfond-links-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let mut state = Store::load(&dir).unwrap();
            let fake = FakeTransport::default();
            let endpoint = iroh::SecretKey::from_bytes(&state.endpoint_key("default").unwrap().to_bytes()).public();
            state.identities[0].endpoint_id = Some(endpoint.to_string());
            state.identities[0].name = "Don".into();
            fake.set_endpoint_ticket("default", full_addr(endpoint).into_bytes());
            state.identities.push(idfon_protocol::Identity {
                device_set: None,
                devices_announced: None,
                id: "work".into(),
                name: "Don at Work".into(),
                endpoint_id: None,
                public_key: None,
                active: false,
                share: None,
                anonymous: false,
                handed_out: false,
            });
            let data_dir = state.data_dir.clone();
            state.ensure_identity_keys(&data_dir).unwrap();
            let stella_key = idfon_core::IdentityKey::generate();
            let stella_endpoint = iroh::SecretKey::generate().public();
            let stella: idfon_protocol::Peer = serde_json::from_value(serde_json::json!({
                "id": stella_key.peer_id(), "identity": "work", "name": "Stella",
                "endpoint_id": stella_endpoint.to_string(),
                "endpoint_addr": full_addr(stella_endpoint), "aliases": []
            }))
            .unwrap();
            state.peers.push(stella);
            Self {
                dir,
                store: Arc::new(Mutex::new(state)),
                transport: Arc::new(TransportMode::Fake(fake)),
            }
        }

        fn public_key(&self, identity: &str) -> String {
            self.store
                .lock()
                .unwrap()
                .find_identity(identity)
                .and_then(|identity| identity.public_key.clone())
                .unwrap()
        }

        /// `work` introduces Stella: the link `contact.introduce` returns.
        fn introduce_stella(&self) -> String {
            let response = crate::introductions::contact_introduce(
                &request(
                    "contact.introduce",
                    serde_json::json!({"ref": "Stella", "identity": "work"}),
                ),
                &self.store,
            );
            ok(response)["link"].as_str().unwrap().to_owned()
        }

        async fn link(&self, base: Option<String>, params: serde_json::Value) -> Response {
            link_with(
                &request("contact.link", params),
                &self.store,
                Some(&self.transport),
                base,
            )
            .await
        }
    }

    impl Drop for Node {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn request(method: &str, params: serde_json::Value) -> Request {
        Request {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: method.into(),
            method: method.into(),
            params,
        }
    }

    fn ok(response: Response) -> serde_json::Value {
        match response.body {
            ResponseBody::Success { result, .. } => result,
            ResponseBody::Failure { error, .. } => panic!("failed: {}", error.message),
        }
    }

    fn failed(response: Response) -> idfon_protocol::ApiError {
        match response.body {
            ResponseBody::Success { result, .. } => panic!("succeeded: {result}"),
            ResponseBody::Failure { error, .. } => error,
        }
    }

    /// What the stand-in edge saw: path, `x-idfon-ticket`, `accept`, body.
    type Seen = Arc<Mutex<Vec<(String, String, String, serde_json::Value)>>>;

    /// A local stand-in for the edge that records each request and answers
    /// `answer(path)` (status, JSON).
    async fn edge(answer: fn(&str) -> (u16, serde_json::Value)) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let recorder = Arc::clone(&seen);
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
                let recorder = Arc::clone(&recorder);
                async move {
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    recorder.lock().unwrap().push((
                        uri.path().to_owned(),
                        header("x-idfon-ticket"),
                        header("accept"),
                        serde_json::from_str(&body).unwrap_or_default(),
                    ));
                    let (status, json) = answer(uri.path());
                    (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(json))
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    fn published(path: &str) -> (u16, serde_json::Value) {
        if path.ends_with("/delete") {
            (200, serde_json::json!({"deleted": true}))
        } else {
            (
                200,
                serde_json::json!({"url": "https://idfon.net/c/k3x9q2mpz7", "slug": "k3x9q2mpz7", "expires": 1_800_000_000u64}),
            )
        }
    }

    /// The statement is the identity's own: issued by `account`, no subject,
    /// `link.publish` only, expiring within ten minutes.
    fn assert_statement(ticket: &str, account: &str) {
        let statement = idfon_core::CapabilityTicket::decode(ticket).unwrap();
        assert_eq!(statement.issuer(), account, "issued by the identity");
        assert!(statement.subject().is_none(), "no subject");
        assert_eq!(
            statement.capabilities(),
            [idfon_protocol::Capability::new(LINK_PUBLISH)],
            "link.publish only"
        );
        let expires = statement.expires_at().expect("the statement expires");
        assert!(
            expires <= now() + STATEMENT_TTL_SECS && expires > now(),
            "within ten minutes, not {expires}"
        );
    }

    /// An invite is a new relay-only link to the identity's own card for
    /// one person, carrying a swap token the daemon keeps (hashed, with the
    /// slug the edge gave) to add back whoever brings it; it doesn't go with
    /// reset, delete or an introduction link.
    #[tokio::test]
    async fn an_invite_is_a_new_relay_only_link_with_a_swap_token() {
        let node = Node::new("invite");
        let (base, seen) = edge(published).await;
        let account = node.public_key("default");

        let result = ok(node
            .link(
                Some(base.clone()),
                serde_json::json!({"identity": "default", "invite": true}),
            )
            .await);
        assert_eq!(result["url"], "https://idfon.net/c/k3x9q2mpz7");
        let (path, ticket, _, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, format!("/{account}/_links/invite"));
        assert_statement(&ticket, &account);
        let link = idfon_protocol::vcf::add_link_from_str(body["link"].as_str().unwrap()).unwrap();
        assert!(link.intro.is_none());
        assert_eq!(link.contact.account_id, account);
        assert_relay_only(&link.contact.endpoint_addr);
        let token = link.swap.expect("the invite carries a swap token");
        {
            let state = node.store.lock().unwrap();
            assert_eq!(state.swap_tokens.len(), 1);
            let kept = &state.swap_tokens[0];
            assert_eq!(kept.identity, "default");
            assert_eq!(kept.slug.as_deref(), Some("k3x9q2mpz7"));
            assert_eq!(kept.via, crate::swaps::VIA_LINK);
            assert_ne!(kept.hash, token, "only the hash is kept");
        }
        assert_eq!(Store::load(&node.dir).unwrap().swap_tokens.len(), 1, "saved");

        // Each invite is a new token.
        ok(node
            .link(
                Some(base.clone()),
                serde_json::json!({"identity": "default", "invite": true}),
            )
            .await);
        let second = seen.lock().unwrap()[1].3["link"].as_str().unwrap().to_owned();
        assert_ne!(
            idfon_protocol::vcf::add_link_from_str(&second).unwrap().swap.unwrap(),
            token
        );

        for params in [
            serde_json::json!({"invite": true, "reset": true}),
            serde_json::json!({"invite": true, "delete": true}),
            serde_json::json!({"invite": true, "link": node.introduce_stella()}),
        ] {
            let error = failed(node.link(Some(base.clone()), params).await);
            assert!(error.message.contains("leave out"), "{}", error.message);
        }
        assert_eq!(seen.lock().unwrap().len(), 2, "nothing sent for a bad request");
    }

    /// An invite the edge doesn't make leaves no token behind.
    #[tokio::test]
    async fn a_failed_invite_keeps_no_token() {
        let node = Node::new("invite-failed");
        let (broken, _) = edge(|_| (500, serde_json::json!({}))).await;
        failed(node.link(Some(broken), serde_json::json!({"invite": true})).await);
        assert!(node.store.lock().unwrap().swap_tokens.is_empty());
        let (empty, _) = edge(|_| (200, serde_json::json!({}))).await;
        failed(node.link(Some(empty), serde_json::json!({"invite": true})).await);
        assert!(node.store.lock().unwrap().swap_tokens.is_empty());
        failed(node.link(None, serde_json::json!({"invite": true})).await);
        assert!(node.store.lock().unwrap().swap_tokens.is_empty());
    }

    /// A used invite's link is deleted at the edge it was published to (the
    /// in-process daemon names its edge per call), as the identity that made
    /// it. Until the edge answers, it stays listed (and saved) for the next
    /// try.
    #[tokio::test]
    async fn a_used_invite_is_deleted_at_the_edge_it_went_to() {
        let node = Node::new("invite-delete");
        let (base, seen) = edge(published).await;
        let account = node.public_key("default");
        let published = node.link(Some(base.clone()), serde_json::json!({"invite": true})).await;
        assert!(published.ok, "{published:?}");
        let token = idfon_protocol::vcf::add_link_from_str(seen.lock().unwrap()[0].3["link"].as_str().unwrap())
            .unwrap()
            .swap
            .unwrap();
        let now = crate::introductions::epoch_now();
        {
            let mut state = node.store.lock().unwrap();
            crate::swaps::take(&mut state, "default", &token, now).unwrap();
            state.save_or_warn();
        }
        let due = crate::swaps::invite_deletes_due(&mut node.store.lock().unwrap(), now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].edge.as_deref(), Some(base.as_str()), "the edge it went to");
        assert_eq!(
            crate::Store::load(&node.store.lock().unwrap().data_dir)
                .unwrap()
                .invite_deletes,
            due,
            "kept for a retry"
        );

        // An edge that can't be reached: still listed.
        let unreachable = crate::swaps::InviteDelete {
            edge: Some("http://127.0.0.1:9".into()),
            ..due[0].clone()
        };
        node.store.lock().unwrap().invite_deletes = vec![unreachable.clone()];
        delete_used_invites(Arc::clone(&node.store), vec![unreachable]).await;
        assert_eq!(node.store.lock().unwrap().invite_deletes.len(), 1);

        node.store.lock().unwrap().invite_deletes = due.clone();
        delete_used_invites(Arc::clone(&node.store), due).await;
        let (path, ticket, _, body) = seen.lock().unwrap()[1].clone();
        assert_eq!(path, format!("/{account}/_links/invite/delete"));
        assert_statement(&ticket, &account);
        assert_eq!(body, serde_json::json!({"slug": "k3x9q2mpz7"}));
        assert!(node.store.lock().unwrap().invite_deletes.is_empty(), "done");
        assert!(crate::Store::load(&node.store.lock().unwrap().data_dir)
            .unwrap()
            .invite_deletes
            .is_empty());
    }

    /// Linkability: the anonymous identity's card link names only that
    /// identity (its account in the path, its statement, its endpoint and its
    /// "Anonymous (3f9a2c)" name), nothing of the named one; publishing it
    /// marks the card handed out.
    #[tokio::test]
    async fn the_anonymous_card_link_carries_nothing_of_the_named_identity() {
        let node = Node::new("anonymous-card");
        let (named, anonymous_account, anonymous_name) = {
            let mut state = node.store.lock().unwrap();
            let endpoint = iroh::SecretKey::from_bytes(&state.endpoint_key("anonymous").unwrap().to_bytes()).public();
            let TransportMode::Fake(fake) = node.transport.as_ref() else {
                unreachable!("Node uses the fake transport")
            };
            fake.set_endpoint_ticket("anonymous", full_addr(endpoint).into_bytes());
            let anonymous = state.identities.iter_mut().find(|item| item.anonymous).unwrap();
            anonymous.endpoint_id = Some(endpoint.to_string());
            assert!(!anonymous.handed_out);
            let anonymous = (anonymous.public_key.clone().unwrap(), anonymous.name.clone());
            let named = state.find_identity("default").unwrap().clone();
            let named = [
                named.public_key.unwrap(),
                named.endpoint_id.unwrap(),
                named.name,
                idfon_core::account_alias(&node_key(&state)),
            ];
            (named, anonymous.0, anonymous.1)
        };
        let (base, seen) = edge(published).await;
        ok(node
            .link(Some(base), serde_json::json!({"identity": "anonymous"}))
            .await);
        let (path, ticket, _, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, format!("/{anonymous_account}/_links/card"));
        assert_statement(&ticket, &anonymous_account);
        let link = idfon_protocol::vcf::add_link_from_str(body["link"].as_str().unwrap()).unwrap();
        assert_eq!(link.contact.account_id, anonymous_account);
        assert_eq!(link.contact.label.as_deref(), Some(anonymous_name.as_str()));
        // The signed device set is base64: a short name can turn up in it by
        // chance. What it signs for is checked by itself.
        let mut contact = serde_json::to_value(&link.contact).unwrap();
        let set = contact.as_object_mut().unwrap().remove("device_set").unwrap();
        let set = idfon_core::devices::DeviceSet::decode(&anonymous_account, set.as_str().unwrap()).unwrap();
        let card = format!("{contact} {:?}", set.endpoints());
        for value in &named {
            assert!(
                !card.contains(value.as_str()),
                "the card names the named identity ({value}): {card}"
            );
            assert!(
                !path.contains(value.as_str()),
                "the path names the named identity: {path}"
            );
        }
        let state = node.store.lock().unwrap();
        assert!(state.find_identity("anonymous").unwrap().handed_out, "handed out");
    }

    /// The named identity's account id.
    fn node_key(state: &Store) -> String {
        state.find_identity("default").unwrap().public_key.clone().unwrap()
    }

    /// The own card goes out relay-only (whether or not `relay-gate` is
    /// built), under the identity's account, with its own `link.publish`
    /// statement; reset and delete send their bodies.
    #[tokio::test]
    async fn own_card_link_is_relay_only_with_the_identitys_statement() {
        let node = Node::new("card");
        let (base, seen) = edge(published).await;
        let account = node.public_key("default");

        let result = ok(node
            .link(Some(base.clone()), serde_json::json!({"identity": "default"}))
            .await);
        assert_eq!(
            result,
            serde_json::json!({"url": "https://idfon.net/c/k3x9q2mpz7", "slug": "k3x9q2mpz7", "expires": 1_800_000_000u64})
        );
        let (path, ticket, _, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, format!("/{account}/_links/card"));
        assert_statement(&ticket, &account);
        assert_eq!(body["reset"], false);
        let link = body["link"].as_str().unwrap();
        assert!(link.starts_with("idfon://add/"), "{link}");
        let link = idfon_protocol::vcf::add_link_from_str(link).unwrap();
        assert!(link.intro.is_none());
        assert_eq!(link.contact.account_id, account);
        assert_eq!(link.contact.label.as_deref(), Some("Don"));
        assert_relay_only(&link.contact.endpoint_addr);

        ok(node
            .link(
                Some(base.clone()),
                serde_json::json!({"identity": "default", "reset": true}),
            )
            .await);
        let (path, _, _, body) = seen.lock().unwrap()[1].clone();
        assert_eq!(path, format!("/{account}/_links/card"));
        assert_eq!(body["reset"], true);

        let result = ok(node
            .link(
                Some(base.clone()),
                serde_json::json!({"identity": "default", "delete": true}),
            )
            .await);
        assert_eq!(result, serde_json::json!({"deleted": true}));
        let (path, ticket, _, body) = seen.lock().unwrap()[2].clone();
        assert_eq!(path, format!("/{account}/_links/card/delete"));
        assert_statement(&ticket, &account);
        assert_eq!(body, serde_json::json!({}));

        let error = failed(
            node.link(
                Some(base),
                serde_json::json!({"identity": "default", "reset": true, "delete": true}),
            )
            .await,
        );
        assert!(error.message.contains("don't go together"), "{}", error.message);
        assert_eq!(seen.lock().unwrap().len(), 3, "nothing sent for a bad request");
    }

    /// An introduction link is published as the identity that signed it (not
    /// the session's), with the subject's IPs stripped and the token intact.
    #[tokio::test]
    async fn an_introduction_link_goes_out_as_its_introducer_without_ips() {
        let node = Node::new("intro");
        let (base, seen) = edge(published).await;
        let work = node.public_key("work");
        let introduced = node.introduce_stella();

        let result = ok(node
            .link(
                Some(base),
                serde_json::json!({"identity": "default", "link": introduced}),
            )
            .await);
        assert_eq!(result["url"], "https://idfon.net/c/k3x9q2mpz7");
        let (path, ticket, _, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(path, format!("/{work}/_links/intro"));
        assert_statement(&ticket, &work);
        assert_eq!(body.as_object().unwrap().len(), 1, "only the link: {body}");
        let sent = idfon_protocol::vcf::add_link_from_str(body["link"].as_str().unwrap()).unwrap();
        let original = idfon_protocol::vcf::add_link_from_str(&introduced).unwrap();
        assert_relay_only(&sent.contact.endpoint_addr);
        assert_eq!(sent.contact.account_id, original.contact.account_id);
        assert_eq!(
            sent.intro.as_ref().map(|intro| intro.to_json()),
            original.intro.as_ref().map(|intro| intro.to_json()),
            "the signed token rides unchanged"
        );
        assert_eq!(sent.intro.unwrap().introducer, work);
    }

    /// Only a token one of our identities signed, for the card it rides
    /// with, is published; a bare card link is not an introduction.
    #[tokio::test]
    async fn introductions_we_did_not_sign_are_refused() {
        let node = Node::new("intro-refused");
        let other = Node::new("intro-other");
        let (base, seen) = edge(published).await;
        let link = |params: serde_json::Value| node.link(Some(base.clone()), params);

        let theirs = other.introduce_stella();
        let error = failed(link(serde_json::json!({"link": theirs})).await);
        assert!(
            error.message.contains("not made by any of your identities"),
            "{}",
            error.message
        );

        let mut tampered = idfon_protocol::vcf::add_link_from_str(&node.introduce_stella()).unwrap();
        tampered.intro.as_mut().unwrap().note = Some("changed".into());
        let error = failed(link(serde_json::json!({"link": idfon_protocol::vcf::add_link(&tampered)})).await);
        assert!(error.message.contains("does not verify"), "{}", error.message);

        let mut swapped = idfon_protocol::vcf::add_link_from_str(&node.introduce_stella()).unwrap();
        swapped.contact.account_id = idfon_core::IdentityKey::generate().peer_id();
        let error = failed(link(serde_json::json!({"link": idfon_protocol::vcf::add_link(&swapped)})).await);
        assert!(
            error.message.contains("other than the card's owner"),
            "{}",
            error.message
        );

        let bare = idfon_protocol::vcf::contact_ticket_link(&swapped.contact);
        let error = failed(link(serde_json::json!({"link": bare})).await);
        assert!(error.message.contains("no introduction"), "{}", error.message);

        let error = failed(link(serde_json::json!({"link": "https://example.com/x"})).await);
        assert_eq!(error.code, ErrorCode::InvalidRequest);

        let error = failed(link(serde_json::json!({"link": node.introduce_stella(), "reset": true})).await);
        assert!(error.message.contains("own card"), "{}", error.message);
        assert!(seen.lock().unwrap().is_empty(), "nothing reached the edge");
    }

    /// The edge's refusals and silences come back as errors with its reason.
    #[tokio::test]
    async fn edge_failures_are_errors() {
        let node = Node::new("edge-errors");
        let (refusing, _) = edge(|_| (403, serde_json::json!({"error": "the statement has expired"}))).await;
        let error = failed(node.link(Some(refusing), serde_json::json!({})).await);
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("the statement has expired"), "{}", error.message);

        let (busy, _) = edge(|_| (429, serde_json::json!({"error": "too many links"}))).await;
        let error = failed(node.link(Some(busy), serde_json::json!({})).await);
        assert_eq!((error.code, error.retryable), (ErrorCode::RateLimited, true));

        let (broken, _) = edge(|_| (500, serde_json::json!({}))).await;
        let error = failed(node.link(Some(broken), serde_json::json!({})).await);
        assert_eq!((error.code, error.retryable), (ErrorCode::PeerOffline, true));
        assert!(error.message.contains("500"), "{}", error.message);

        let (empty, _) = edge(|_| (200, serde_json::json!({}))).await;
        let error = failed(node.link(Some(empty), serde_json::json!({})).await);
        assert!(error.message.contains("without a link"), "{}", error.message);

        let error = failed(
            node.link(Some("http://127.0.0.1:9".into()), serde_json::json!({}))
                .await,
        );
        assert_eq!(error.code, ErrorCode::PeerOffline);
        assert!(error.message.contains("didn't answer"), "{}", error.message);

        let error = failed(node.link(None, serde_json::json!({})).await);
        assert!(error.message.contains("no edge configured"), "{}", error.message);
    }

    #[test]
    fn short_links_are_read_from_allowed_origins_only() {
        let origins = [PUBLIC_ORIGIN.to_owned(), origin_of("http://127.0.0.1:8080/").unwrap()];
        let target = |text: &str| short_link_target(text, &origins).map_err(|failure| failure.message);
        assert_eq!(
            target("https://idfon.net/c/k3x9q2mpz7").unwrap(),
            "https://idfon.net/c/k3x9q2mpz7"
        );
        assert_eq!(
            target(" https://IDFON.net:443/c/K3X9Q2MPZ7/?s=20#top ").unwrap(),
            "https://idfon.net/c/k3x9q2mpz7",
            "case, default port, trailing slash, query and fragment"
        );
        assert_eq!(
            target("http://127.0.0.1:8080/c/k3x9q2mpz7").unwrap(),
            "http://127.0.0.1:8080/c/k3x9q2mpz7",
            "the configured edge"
        );
        for other in [
            "http://idfon.net/c/k3x9q2mpz7",
            "https://evil.example/c/k3x9q2mpz7",
            "https://idfon.net@evil.example/c/k3x9q2mpz7",
            "https://idfon.net.evil.example/c/k3x9q2mpz7",
            "https://ybndrfg8ejkmcpqxot1uwisza345h769ybndrfg8ejkmcpqxot1u.idfon.net/c/k3x9q2mpz7",
            "http://127.0.0.1:8081/c/k3x9q2mpz7",
            "http://localhost:8080/c/k3x9q2mpz7",
        ] {
            assert!(target(other).unwrap_err().contains("read from"), "{other}");
        }
        for malformed in [
            "https://idfon.net/c/k3x9q2mpz",
            "https://idfon.net/c/k3x9q2mpz77",
            "https://idfon.net/c/k3x9q2mpzl",
            "https://idfon.net/c/k3x9q2mpz0",
            "https://idfon.net/c/k3x9q2mpz1",
            "https://idfon.net/c/k3x9q2mpzo",
            "https://idfon.net/c/k3x9q2mp%7a",
            "https://idfon.net/c/k3x9/2mpz7",
        ] {
            assert!(
                target(malformed).unwrap_err().contains("not well formed"),
                "{malformed}"
            );
        }
        for not_short in [
            "https://idfon.net/go/add/abc",
            "https://idfon.net/k3x9q2mpz7",
            "idfon://add/abc",
            "ftp://idfon.net/c/k3x9q2mpz7",
            "k3x9q2mpz7",
        ] {
            assert!(
                target(not_short).unwrap_err().contains("not a short link"),
                "{not_short}"
            );
        }
    }

    /// Resolving fetches `<origin>/c/<slug>` as JSON, returns a valid add
    /// link, and says plainly when the link is gone.
    #[tokio::test]
    async fn resolve_returns_the_add_link_and_validates_it() {
        fn answer(path: &str) -> (u16, serde_json::Value) {
            let card = idfon_protocol::ContactTicket {
                device_set: None,
                version: 1,
                account_id: "a".repeat(64),
                endpoint_id: "b".repeat(64),
                endpoint_addr: "{}".into(),
                label: Some("Don".into()),
                device_class: None,
                capabilities: vec![],
                share: None,
            };
            match path {
                "/c/k3x9q2mpz7" => (
                    200,
                    serde_json::json!({"link": idfon_protocol::vcf::contact_ticket_link(&card), "expires": 1_800_000_000u64}),
                ),
                "/c/bbbbbbbbbb" => (200, serde_json::json!({"link": "https://example.com/", "expires": 1})),
                "/c/cccccccccc" => (503, serde_json::json!({"error": "shutting down"})),
                _ => (404, serde_json::json!({"error": "not found"})),
            }
        }
        let (base, seen) = edge(answer).await;
        let origins = [origin_of(&base).unwrap()];
        let resolve = |slug: &str| {
            let request = request(
                "contact.resolve",
                serde_json::json!({"url": format!("{base}/c/{slug}")}),
            );
            let origins = origins.clone();
            async move { resolve_with(&request, &origins).await }
        };

        let result = ok(resolve("k3x9q2mpz7").await);
        let link = result["link"].as_str().unwrap();
        assert_eq!(
            idfon_protocol::vcf::add_link_from_str(link).unwrap().contact.account_id,
            "a".repeat(64)
        );
        assert_eq!(result["expires"], 1_800_000_000u64);
        let (path, ticket, accept, _) = seen.lock().unwrap()[0].clone();
        assert_eq!((path.as_str(), accept.as_str()), ("/c/k3x9q2mpz7", "application/json"));
        assert!(ticket.is_empty(), "no statement on a read");

        let error = failed(resolve("aaaaaaaaaa").await);
        assert_eq!(error.message, EXPIRED);

        let error = failed(resolve("bbbbbbbbbb").await);
        assert!(error.message.contains("without an add link"), "{}", error.message);

        let error = failed(resolve("cccccccccc").await);
        assert_eq!((error.code, error.retryable), (ErrorCode::PeerOffline, true));
        assert!(error.message.contains("shutting down"), "{}", error.message);

        let error = failed(
            resolve_with(
                &request(
                    "contact.resolve",
                    serde_json::json!({"url": "https://idfon.net/c/k3x9q2mpz7"}),
                ),
                &origins,
            )
            .await,
        );
        assert!(error.message.contains("read from"), "{}", error.message);
        assert_eq!(seen.lock().unwrap().len(), 4, "no fetch outside the allowed origins");

        let error = failed(resolve_with(&request("contact.resolve", serde_json::json!({})), &origins).await);
        assert!(error.message.contains("url is required"), "{}", error.message);
    }
}
