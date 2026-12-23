//! `idfon-gateway` — a reusable loopback HTTP gateway for `idfon://` resources.
//!
//! Apps embed this to expose account resources to an HTTP consumer (a WebView,
//! an MCP facade, a local tool) without committing to a process model. The
//! crate owns HTTP mechanics and address mapping; it does **not** own identity,
//! authorization policy, resource providers, or MCP semantics — those arrive as
//! a [`Backend`] and an [`Authorizer`]. Agents that would rather keep their own
//! IPC simply don't link it.
//!
//! Addressing (the virtual-host form is preferred — the path passes through
//! untouched, so a provider's own routes survive):
//!
//! ```text
//! idfon://<account>/<path>   <->   http://<account>.localhost:<port>/<path>
//!                                  http://127.0.0.1:<port>/<account>/<path>
//! ```
//!
//! Safety defaults: loopback bind, a required bearer token for any non-loopback
//! bind, `Host`/`Origin` validation (DNS-rebinding), and `..` rejection.

mod connections;
pub use connections::{client_key, public_source};
use connections::{reset, Moving, Places, Shares};

use futures_util::FutureExt as _;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use idfon_core::transport::IrohTransport;
use idfon_h3::H3Client;
use iroh::EndpointAddr;
use rustls::pki_types::pem::{self, PemObject as _};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

/// Upper bound on a single fetched resource body.
pub const MAX_RESOURCE_BYTES: usize = 8 * 1024 * 1024;

/// A response body: collected bytes or a stream (a file served from disk).
pub type ResponseBody = BoxBody<Bytes, std::io::Error>;

/// A collected body, boxed for [`ResponseBody`].
pub fn bytes_body(bytes: impl Into<Bytes>) -> ResponseBody {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed()
}

/// Collects a request body, refusing (413) at `limit` bytes. Local routes own
/// their own limits; a route that streams a large body reads frames itself.
pub async fn collect_limited(body: Incoming, limit: usize) -> Result<Bytes, StatusCode> {
    http_body_util::Limited::new(body, limit)
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
}

/// A fetched resource body.
#[derive(Debug, Clone)]
pub struct Resource {
    pub content_type: String,
    /// The bytes; dropping the last copy of them ends whatever a backend
    /// counts them against ([`IrohBackend::with_held_limit`]).
    pub body: Bytes,
}

/// Fetches a resource for an account, given the path after the account.
pub trait Backend: Send + Sync + 'static {
    fn fetch(
        &self,
        caller: &Caller,
        account: &str,
        path: &str,
    ) -> impl std::future::Future<Output = Result<Resource, GatewayError>> + Send;
}

/// Per-request authorization. The caller is the verified requester from
/// [`Authenticator`]; `account`/`path` are the request target.
pub trait Authorizer: Send + Sync + 'static {
    fn authorize(&self, caller: &Caller, account: &str, path: &str) -> bool;
}

/// Verified requester identity, produced by an [`Authenticator`]. `subject` is
/// empty for an unauthenticated (open, loopback-only) gateway.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub subject: String,
    /// Opaque caller credential (e.g. an `x-idfon-ticket` value) to forward to
    /// the peer over H3. `None` for bearer-token callers.
    pub ticket: Option<String>,
    /// Resource boundary carried by a gateway-issued, page-scoped credential.
    pub scope: Option<ResourceScope>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceScope {
    pub account: String,
    pub path_prefix: String,
}

impl ResourceScope {
    pub fn allows(&self, account: &str, path: &str) -> bool {
        self.account == account && safe_resource_path(path) && path.starts_with(&self.path_prefix)
    }
}

/// The containing directory that a page may load relative resources from.
pub fn resource_scope_path(path: &str) -> Option<String> {
    if !safe_resource_path(path) || !path.starts_with('/') {
        return None;
    }
    if path.ends_with('/') {
        return Some(path.to_owned());
    }
    let parent = path.rsplit_once('/')?.0;
    Some(if parent.is_empty() {
        "/".to_owned()
    } else {
        format!("{parent}/")
    })
}

fn safe_resource_path(path: &str) -> bool {
    if !path.starts_with('/') || path.contains('\\') || path.contains('?') || path.contains('#') {
        return false;
    }
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    if relative.is_empty() {
        return true;
    }
    let segments: Vec<_> = relative.split('/').collect();
    segments.iter().enumerate().all(|(index, segment)| {
        if segment.is_empty() {
            return index + 1 == segments.len() && path.ends_with('/');
        }
        let mut decoded = (*segment).to_owned();
        for _ in 0..8 {
            if matches!(decoded.as_str(), "." | "..") || decoded.contains('/') || decoded.contains('\\') {
                return false;
            }
            let next = percent_decode_path_segment(&decoded);
            if next == decoded {
                return true;
            }
            decoded = next;
        }
        false
    })
}

fn percent_decode_path_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let mut byte = [0u8];
            if hex::decode_to_slice(&bytes[index + 1..index + 3], &mut byte).is_ok() {
                decoded.push(byte[0]);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

impl Caller {
    pub fn anonymous() -> Self {
        Self::default()
    }
}

/// Verifies requester credentials from the HTTP request. Returning `None`
/// rejects the request (401). The default loopback gateway uses
/// [`StaticToken`]; a public edge verifies a signed token or capability ticket.
pub trait Authenticator: Send + Sync + 'static {
    fn authenticate(&self, headers: &HeaderMap, uri: &Uri) -> Option<Caller>;
}

/// A completed request, as seen by a [`RequestObserver`].
pub struct RequestEvent<'a> {
    pub method: &'a str,
    pub host: Option<&'a str>,
    pub path: &'a str,
    pub status: StatusCode,
    pub latency: Duration,
    /// Verified requester (`Caller.subject`); `None` before authentication.
    pub caller: Option<&'a str>,
    /// The resolved peer ref; `None` before it is known.
    pub account: Option<&'a str>,
}

/// Per-request logging/metrics. Called for every served request except the
/// health and metrics probes. An implementation lives on the edge; the
/// loopback gateway ignores it by default.
pub trait RequestObserver: Send + Sync + 'static {
    fn observe(&self, event: &RequestEvent<'_>);
    /// Prometheus text for [`Config::metrics_path`]; `None` disables the probe.
    fn render_metrics(&self) -> Option<String>;
}

/// A request served by the gateway process itself instead of being proxied to
/// the account's peer (the edge's `/_push/*` routes). Runs before requester
/// authentication and outside the [`Authorizer`] — the route owns its own
/// policy (e.g. the caller's capability ticket) and its own rate limiting.
/// Also runs before the Host/Origin (DNS-rebinding) check: that guard protects
/// *browser* consumers, while local routes are app-facing and validate a
/// signed credential instead (a browser cannot get one). Direct-IP LAN clients
/// are accepted here on purpose (donpark/idfon-legacy#53).
pub trait LocalRoute: Send + Sync + 'static {
    /// Whether this route serves `path` (the account-stripped path) for
    /// `method` and `account` (empty when the request names none).
    fn matches(&self, method: &http::Method, account: &str, path: &str) -> bool;
    /// Serves the request. `account` is the resolved ref (empty when the
    /// request names none); `body` is the raw request stream, so the route owns
    /// its own size limit (use [`collect_limited`] for a bounded body).
    fn handle(
        &self,
        method: &Method,
        account: &str,
        path: &str,
        headers: &HeaderMap,
        uri: &Uri,
        body: Incoming,
    ) -> Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send + '_>>;
    /// [`handle`](Self::handle) with the client's IP address: the TCP peer,
    /// `None` when the listener can't say. The gateway calls this one; a
    /// route that limits per client (the edge's `/c/<slug>` lookups)
    /// overrides it. The default ignores the address.
    #[allow(clippy::too_many_arguments)] // `handle`'s, plus the client
    fn handle_from(
        &self,
        client: Option<IpAddr>,
        method: &Method,
        account: &str,
        path: &str,
        headers: &HeaderMap,
        uri: &Uri,
        body: Incoming,
    ) -> Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send + '_>> {
        let _ = client;
        self.handle(method, account, path, headers, uri, body)
    }
}

/// HTML for error responses a browser asked for. When a request's `Accept`
/// names `text/html` and the response is a plain-text error (the gateway's own,
/// or a local route's), the body is swapped for [`ErrorPage::html`]; status and
/// other headers stay. Apps, the CLI and scripts don't send `Accept:
/// text/html`, so they keep the plain-text body.
pub trait ErrorPage: Send + Sync + 'static {
    /// The page for `status`, or `None` to keep the plain-text body.
    fn html(&self, status: StatusCode) -> Option<String>;
}

/// The loopback gateway's shared-secret bearer token.
pub struct StaticToken(String);

impl StaticToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }
}

impl Authenticator for StaticToken {
    fn authenticate(&self, headers: &HeaderMap, uri: &Uri) -> Option<Caller> {
        if bearer(headers).is_some_and(|presented| constant_time_eq(presented.as_bytes(), self.0.as_bytes())) {
            return Some(Caller {
                subject: "local".to_owned(),
                ticket: None,
                scope: None,
            });
        }
        let presented = cookie_value(headers, "idfon_gateway").or_else(|| query_token(uri))?;
        let scope = verify_scoped_token(&self.0, &presented)?;
        Some(Caller {
            subject: "local".to_owned(),
            ticket: None,
            scope: Some(scope),
        })
    }
}

/// Issues a short-lived credential that is valid only for one account and one
/// resource directory. The gateway master token never needs to enter a page.
pub fn issue_scoped_token(secret: &str, account: &str, path_prefix: &str, expires_at: u64) -> Option<String> {
    if account.is_empty() || !path_prefix.ends_with('/') || !safe_resource_path(path_prefix) {
        return None;
    }
    let account = hex::encode(account);
    let path = hex::encode(path_prefix);
    let payload = format!("v1.{expires_at}.{account}.{path}");
    let key = *blake3::hash(secret.as_bytes()).as_bytes();
    let signature = blake3::keyed_hash(&key, payload.as_bytes());
    Some(format!("{payload}.{}", hex::encode(signature.as_bytes())))
}

fn verify_scoped_token(secret: &str, token: &str) -> Option<ResourceScope> {
    if token.len() > 8192 {
        return None;
    }
    let mut fields = token.split('.');
    if fields.next()? != "v1" {
        return None;
    }
    let expiry = fields.next()?.parse::<u64>().ok()?;
    let account_hex = fields.next()?;
    let path_hex = fields.next()?;
    let signature_hex = fields.next()?;
    if fields.next().is_some() || expiry <= now_seconds() {
        return None;
    }
    let payload = format!("v1.{expiry}.{account_hex}.{path_hex}");
    let key = *blake3::hash(secret.as_bytes()).as_bytes();
    let expected = hex::encode(blake3::keyed_hash(&key, payload.as_bytes()).as_bytes());
    if !constant_time_eq(signature_hex.as_bytes(), expected.as_bytes()) {
        return None;
    }
    let account = String::from_utf8(hex::decode(account_hex).ok()?).ok()?;
    let path_prefix = String::from_utf8(hex::decode(path_hex).ok()?).ok()?;
    if account.is_empty() || !path_prefix.ends_with('/') || !safe_resource_path(&path_prefix) {
        return None;
    }
    Some(ResourceScope { account, path_prefix })
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("unknown account {0}")]
    UnknownAccount(String),
    #[error("resource not found: {0}")]
    NotFound(String),
    #[error("refused: {0}")]
    Forbidden(String),
    #[error("backend: {0}")]
    Backend(String),
    /// The backend holds as many answers as it may; trying again helps.
    #[error("too many answers held at once")]
    Busy,
}

/// TLS termination for the gateway's HTTP listener (PEM cert chain + private
/// key). `None` serves plain HTTP.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// What is wrong with the server, if anything ([`Config::health`]).
pub type HealthCheck = Arc<dyn Fn() -> Option<&'static str> + Send + Sync>;

/// Gateway configuration. `auth` is required for a non-loopback bind.
#[derive(Clone)]
pub struct Config {
    pub bind: SocketAddr,
    /// Verifies the requester. `None` is an open gateway, allowed only on
    /// loopback.
    pub auth: Option<Arc<dyn Authenticator>>,
    /// When set, `<ref>.<origin_domain>` is accepted as a virtual host in
    /// addition to loopback and `*.localhost` (e.g. `idfon.net`).
    pub origin_domain: Option<String>,
    /// Require browser Host/Origin authorities to use this listener's port and
    /// scheme. Intended for embedded loopback gateways, not reverse-proxied edges.
    pub strict_origin: bool,
    /// Serve HTTPS with this cert/key. `None` serves plain HTTP (the loopback
    /// case; a public edge should set it or terminate TLS in front).
    pub tls: Option<TlsConfig>,
    /// When set, `GET <path>` returns `200 ok` before auth/host checks, for
    /// health probes.
    pub health_path: Option<String>,
    /// Asked at each health probe: what is wrong (a few fixed words, since
    /// anyone may ask), answered as a 503, or `None` for `ok`.
    pub health: Option<HealthCheck>,
    /// When set, `GET <path>` (after auth) returns [`RequestObserver::render_metrics`].
    pub metrics_path: Option<String>,
    /// Per-request observer for logging/metrics. `None` disables both.
    pub observer: Option<Arc<dyn RequestObserver>>,
    /// Add `nosniff`, `Referrer-Policy`, and a framing CSP to every response
    /// (plus HSTS when `tls` is set). Default on.
    pub security_headers: bool,
    /// Routes served by the process itself (not proxied). See [`LocalRoute`].
    pub local_routes: Vec<Arc<dyn LocalRoute>>,
    /// Browser-facing pages for errors. See [`ErrorPage`]. `None` keeps every
    /// error plain text.
    pub error_page: Option<Arc<dyn ErrorPage>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: ([127, 0, 0, 1], 0).into(),
            auth: None,
            origin_domain: None,
            strict_origin: false,
            tls: None,
            health_path: None,
            health: None,
            metrics_path: None,
            observer: None,
            security_headers: true,
            local_routes: Vec::new(),
            error_page: None,
        }
    }
}

/// A running gateway. Dropping it aborts the accept loop.
pub struct GatewayHandle {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl GatewayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Resolves when the accept loop has ended, with the reason. The loop
    /// retries accept errors and never returns, so this means it panicked or
    /// was aborted: nothing is listening any more, and a server should exit
    /// (and be restarted) rather than live on deaf.
    pub async fn stopped(&mut self) -> std::io::Error {
        match (&mut self.task).await {
            Ok(()) => std::io::Error::other("the gateway accept loop ended"),
            Err(error) => std::io::Error::other(format!("the gateway accept loop ended: {error}")),
        }
    }

    /// Stops accepting new connections. In-flight requests are not aborted.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        // The doc promises dropping aborts the accept loop; detaching the
        // JoinHandle would leave the listener task running.
        self.task.abort();
    }
}

/// How long a client may take over the TLS handshake before the connection is
/// dropped; without it a peer that connects and sends nothing holds a task
/// and a socket for ever.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at once, so a flood cannot grow the process without
/// bound. Past it [`MAX_WAITING`] more wait for one to end.
const MAX_CONNECTIONS: usize = 4096;
/// Accepted connections waiting for their turn; the rest are refused. The
/// loop goes on accepting, or a full server would not answer its own health
/// probe.
const MAX_WAITING: usize = 1024;
/// What one public address may hold of both (an IPv4 address, or an IPv6
/// /64): an eighth of the places. Many phones share an address behind a
/// carrier's or an office's NAT, and each holds a handful of connections for
/// seconds; no one address needs them all.
const MAX_CLIENT_CONNECTIONS: usize = 512;
/// Places on top of those for this machine and its private network: the
/// health probe.
const LOCAL_CONNECTIONS: usize = 64;
/// How long a client may acknowledge nothing of what is written to it before
/// the connection ends. Long: a phone that lost its network for 40 s sees the
/// next retransmission only after another 40, and the apps' own requests give
/// up after a minute without a byte.
const WRITE_STALL: Duration = Duration::from_secs(120);
/// The pause after a failed `accept` (out of file descriptors, a connection
/// reset in the backlog) before trying again.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The accept loop's limits (security review M11); tests shorten them.
#[derive(Clone, Copy)]
struct AcceptLimits {
    handshake_timeout: Duration,
    shares: Shares,
    write_stall: Duration,
    retry_delay: Duration,
}

impl Default for AcceptLimits {
    fn default() -> Self {
        Self {
            handshake_timeout: TLS_HANDSHAKE_TIMEOUT,
            shares: Shares {
                serving: MAX_CONNECTIONS,
                waiting: MAX_WAITING,
                per_client: MAX_CLIENT_CONNECTIONS,
                local: LOCAL_CONNECTIONS,
            },
            write_stall: WRITE_STALL,
            retry_delay: ACCEPT_RETRY_DELAY,
        }
    }
}

/// Where connections come from, and from whom: the TCP listener, or a failing
/// one in tests.
trait Accept: Send + 'static {
    fn accept(&mut self) -> impl Future<Output = std::io::Result<(TcpStream, IpAddr)>> + Send;
}

impl Accept for TcpListener {
    async fn accept(&mut self) -> std::io::Result<(TcpStream, IpAddr)> {
        TcpListener::accept(self)
            .await
            .map(|(stream, peer)| (stream, peer.ip()))
    }
}

/// Binds the loopback listener and serves until the handle is dropped/aborted.
pub async fn serve<B, A>(config: Config, backend: B, authorizer: A) -> std::io::Result<GatewayHandle>
where
    B: Backend,
    A: Authorizer,
{
    if !config.bind.ip().is_loopback() && config.auth.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "an authenticator is required for a non-loopback bind",
        ));
    }
    let listener = TcpListener::bind(config.bind).await?;
    let addr = listener.local_addr()?;
    serve_on(listener, addr, config, backend, authorizer, AcceptLimits::default())
}

fn serve_on<L, B, A>(
    listener: L,
    addr: SocketAddr,
    config: Config,
    backend: B,
    authorizer: A,
    limits: AcceptLimits,
) -> std::io::Result<GatewayHandle>
where
    L: Accept,
    B: Backend,
    A: Authorizer,
{
    let tls = config
        .tls
        .as_ref()
        .map(load_tls)
        .transpose()?
        .map(|tls| TlsAcceptor::from(Arc::new(tls)));
    let strict_origin = config
        .strict_origin
        .then_some((addr.port(), if config.tls.is_some() { "https" } else { "http" }));
    let shared = Arc::new(Shared {
        backend,
        authorizer,
        auth: config.auth,
        origin_domain: config.origin_domain,
        strict_origin,
        health_path: config.health_path,
        health: config.health,
        metrics_path: config.metrics_path,
        observer: config.observer,
        security_headers: config.security_headers,
        local_routes: config.local_routes,
        error_page: config.error_page,
        tls: config.tls.is_some(),
    });
    let task = tokio::spawn(accept_loop(listener, tls, shared, limits));
    Ok(GatewayHandle { addr, task })
}

/// Accepts connections for as long as the task lives. It never returns: the
/// process outlives this loop, so ending it on an accept error (as it once
/// did, on the first `EMFILE`) leaves a server that looks up and answers
/// nothing.
async fn accept_loop<L, B, A>(
    mut listener: L,
    tls: Option<TlsAcceptor>,
    shared: Arc<Shared<B, A>>,
    limits: AcceptLimits,
) where
    L: Accept,
    B: Backend,
    A: Authorizer,
{
    let places = Places::new(limits.shares);
    let mut refused = Refused::default();
    loop {
        let (stream, client) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("[idfon.gateway] accept failed, retrying: {error}");
                tokio::time::sleep(limits.retry_delay).await;
                continue;
            }
        };
        let client = Some(client.to_canonical());
        let Some(place) = places.take(client) else {
            reset(&stream);
            refused.count();
            continue;
        };
        let shared = shared.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _place = place.turn().await;
            let stream = Moving::new(stream, limits.write_stall);
            match tls {
                Some(acceptor) => {
                    if let Ok(Ok(stream)) =
                        tokio::time::timeout(limits.handshake_timeout, acceptor.accept(stream)).await
                    {
                        let _ = serve_connection(TokioIo::new(stream), shared, client).await;
                    }
                }
                None => {
                    let _ = serve_connection(TokioIo::new(stream), shared, client).await;
                }
            }
        });
    }
}

/// Refused connections, logged as a count at most once a minute: the first
/// one at once, then what came since. No address: a log says that the limit
/// was met, not by whom.
#[derive(Default)]
struct Refused {
    count: u64,
    logged: Option<Instant>,
}

impl Refused {
    fn count(&mut self) {
        self.count += 1;
        if self
            .logged
            .is_some_and(|logged| logged.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        eprintln!(
            "[idfon.gateway] refused {} connection(s): one address held its share, or every place was taken",
            self.count
        );
        self.count = 0;
        self.logged = Some(Instant::now());
    }
}

struct Shared<B, A> {
    backend: B,
    authorizer: A,
    auth: Option<Arc<dyn Authenticator>>,
    origin_domain: Option<String>,
    strict_origin: Option<(u16, &'static str)>,
    health_path: Option<String>,
    health: Option<HealthCheck>,
    metrics_path: Option<String>,
    observer: Option<Arc<dyn RequestObserver>>,
    security_headers: bool,
    local_routes: Vec<Arc<dyn LocalRoute>>,
    error_page: Option<Arc<dyn ErrorPage>>,
    tls: bool,
}

/// Serves one accepted connection (plain or TLS-wrapped) with HTTP/1.
/// `client` is the peer's IP address, for local routes.
async fn serve_connection<I, B, A>(io: I, shared: Arc<Shared<B, A>>, client: Option<IpAddr>) -> Result<(), hyper::Error>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    B: Backend,
    A: Authorizer,
{
    let service = service_fn(move |request| {
        let shared = shared.clone();
        async move {
            let mut response = handle(shared.clone(), request, client).await;
            if shared.security_headers {
                add_security_headers(&mut response, shared.tls);
            }
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    // A client must finish its request head promptly (slowloris).
    hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .serve_connection(io, service)
        .await
}

/// Defense-in-depth response headers. HSTS only over TLS (browsers ignore it
/// on plain HTTP); the framing CSP blocks embedding without restricting the
/// resource's own scripts/styles.
fn add_security_headers(response: &mut Response<ResponseBody>, tls: bool) {
    let headers = response.headers_mut();
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'; base-uri 'self'; object-src 'none'"),
    );
    if tls {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
}

/// Loads the PEM cert chain + private key into a rustls server config that
/// re-reads the files when either changes, so a rotated certificate is served
/// without restarting the edge.
fn load_tls(config: &TlsConfig) -> std::io::Result<rustls::ServerConfig> {
    // Fail fast on an unusable cert/key, then hand handshakes to the resolver.
    // Both `ring` and `aws-lc-rs` end up enabled in this dependency graph, so
    // rustls cannot pick a process-default provider. Choose one explicitly.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let resolver = Arc::new(ReloadingCert::new(config.clone())?);
    Ok(rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_no_client_auth()
        .with_cert_resolver(resolver))
}

/// Parses the cert/key pair from disk (the startup and reload path).
fn certified_key(config: &TlsConfig) -> std::io::Result<CertifiedKey> {
    let certs = CertificateDer::pem_file_iter(&config.cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(pem_error)?;
    let key = PrivateKeyDer::from_pem_file(&config.key).map_err(|e| match e {
        pem::Error::NoItemsFound => {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "no private key in the TLS key file")
        }
        e => pem_error(e),
    })?;
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    CertifiedKey::from_der(certs, key, &provider).map_err(std::io::Error::other)
}

/// A PEM read error as io::Error, keeping a file error's own kind.
fn pem_error(e: pem::Error) -> std::io::Error {
    match e {
        pem::Error::Io(e) => e,
        e => std::io::Error::other(e),
    }
}

/// The newest mtime of the cert/key files; the reload trigger.
fn cert_modified_at(config: &TlsConfig) -> Option<SystemTime> {
    let cert = std::fs::metadata(&config.cert).and_then(|m| m.modified()).ok()?;
    let key = std::fs::metadata(&config.key).and_then(|m| m.modified()).ok()?;
    Some(cert.max(key))
}

/// A rustls cert resolver that re-reads the cert/key from disk when either file
/// changes. A reload that fails keeps serving the last good key, so a
/// half-written rotated certificate never breaks TLS.
struct ReloadingCert {
    config: TlsConfig,
    cached: Mutex<Option<(SystemTime, Arc<CertifiedKey>)>>,
}

impl ReloadingCert {
    fn new(config: TlsConfig) -> std::io::Result<Self> {
        let key = Arc::new(certified_key(&config)?);
        let at = cert_modified_at(&config).unwrap_or(SystemTime::UNIX_EPOCH);
        Ok(Self {
            config,
            cached: Mutex::new(Some((at, key))),
        })
    }

    fn load(&self) -> Option<Arc<CertifiedKey>> {
        let cached = self.cached.lock().ok()?.clone();
        let newest = cert_modified_at(&self.config);
        if let (Some((at, key)), Some(newest)) = (&cached, newest) {
            if *at == newest {
                return Some(key.clone());
            }
        }
        match certified_key(&self.config) {
            Ok(key) => {
                let key = Arc::new(key);
                let at = newest.unwrap_or_else(SystemTime::now);
                if let Ok(mut cache) = self.cached.lock() {
                    *cache = Some((at, key.clone()));
                }
                Some(key)
            }
            Err(_) => cached.map(|(_, key)| key),
        }
    }
}

impl std::fmt::Debug for ReloadingCert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReloadingCert")
            .field("cert", &self.config.cert)
            .field("key", &self.config.key)
            .finish()
    }
}

impl ResolvesServerCert for ReloadingCert {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.load()
    }
}

async fn handle<B: Backend, A: Authorizer>(
    shared: Arc<Shared<B, A>>,
    request: Request<Incoming>,
    client: Option<IpAddr>,
) -> Response<ResponseBody> {
    let started = Instant::now();
    let method = request.method().clone();
    let uri = request.uri().clone();
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let probe = shared.health_path.as_deref() == Some(uri.path()) || shared.metrics_path.as_deref() == Some(uri.path());
    let wants_html = accepts_html(request.headers());
    let (response, caller, account) = handle_inner(shared.clone(), request, &uri, client).await;
    let response = match shared.error_page.as_deref() {
        Some(pages) if wants_html => browser_error(pages, response),
        _ => response,
    };
    if !probe {
        if let Some(observer) = shared.observer.as_deref() {
            observer.observe(&RequestEvent {
                method: method.as_str(),
                host: host.as_deref(),
                path: uri.path(),
                status: response.status(),
                latency: started.elapsed(),
                caller: caller.as_deref(),
                account: account.as_deref(),
            });
        }
    }
    response
}

/// Returns `(response, caller subject, account)` so the caller can observe the
/// request with the identity/target it resolved.
async fn handle_inner<B: Backend, A: Authorizer>(
    shared: Arc<Shared<B, A>>,
    request: Request<Incoming>,
    uri: &Uri,
    client: Option<IpAddr>,
) -> (Response<ResponseBody>, Option<String>, Option<String>) {
    // Local routes run before requester authentication and the method gate:
    // they own their policy (see [`LocalRoute`]).
    if !shared.local_routes.is_empty() {
        let headers = request.headers().clone();
        let (account, path) = target(uri, &headers, shared.origin_domain.as_deref())
            .unwrap_or_else(|| (String::new(), uri.path().to_owned()));
        if let Some(route) = shared
            .local_routes
            .iter()
            .find(|route| route.matches(request.method(), &account, &path))
        {
            let method = request.method().clone();
            // C22: a panicking route must answer, not kill the connection —
            // an abort mid-request leaves the client with a bare -1005
            // "network connection was lost" and no access-log line (the C19
            // debugging trap). Catch it, 500, and log.
            let response = match std::panic::AssertUnwindSafe(route.handle_from(
                client,
                &method,
                &account,
                &path,
                &headers,
                uri,
                request.into_body(),
            ))
            .catch_unwind()
            .await
            {
                Ok(response) => response,
                Err(_) => {
                    eprintln!(
                        "[idfon.gateway] local route panicked; answering 500 (method={method} account={account} path={path})"
                    );
                    plain(StatusCode::INTERNAL_SERVER_ERROR, "route panicked")
                }
            };
            return (response, None, Some(account));
        }
    }
    if request.method() != http::Method::GET {
        return (plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"), None, None);
    }
    let headers = request.headers();
    if shared.health_path.as_deref() == Some(uri.path()) {
        let response = match shared.health.as_ref().and_then(|health| health()) {
            None => plain(StatusCode::OK, "ok"),
            Some(trouble) => plain(StatusCode::SERVICE_UNAVAILABLE, trouble),
        };
        return (response, None, None);
    }
    if !hosts_allowed(headers, shared.origin_domain.as_deref(), shared.strict_origin) {
        return (plain(StatusCode::FORBIDDEN, "host not allowed"), None, None);
    }
    let caller = match &shared.auth {
        Some(auth) => match auth.authenticate(headers, uri) {
            Some(caller) => caller,
            None => {
                return (
                    plain(StatusCode::UNAUTHORIZED, "missing or invalid credentials"),
                    None,
                    None,
                )
            }
        },
        None => Caller::anonymous(),
    };
    if shared.metrics_path.as_deref() == Some(uri.path()) {
        let subject = caller.subject.clone();
        let body = shared
            .observer
            .as_deref()
            .and_then(|observer| observer.render_metrics());
        return match body {
            Some(text) => (plain_metrics(&text), Some(subject), None),
            None => (plain(StatusCode::NOT_FOUND, "not found"), Some(subject), None),
        };
    }
    let subject = caller.subject.clone();
    let Some((account, path)) = target(uri, headers, shared.origin_domain.as_deref()) else {
        return (plain(StatusCode::BAD_REQUEST, "missing account"), Some(subject), None);
    };
    if path.split('/').any(|segment| segment == "..") {
        return (
            plain(StatusCode::BAD_REQUEST, "invalid path"),
            Some(subject),
            Some(account),
        );
    }
    if !shared.authorizer.authorize(&caller, &account, &path) {
        return (
            plain(StatusCode::FORBIDDEN, "not authorized"),
            Some(subject),
            Some(account),
        );
    }
    let response = match shared.backend.fetch(&caller, &account, &path).await {
        Ok(resource) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, resource.content_type)
            .body(bytes_body(resource.body))
            .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response error")),
        Err(GatewayError::UnknownAccount(account)) => {
            plain(StatusCode::NOT_FOUND, &format!("unknown account: {account}"))
        }
        Err(GatewayError::NotFound(path)) => {
            plain(StatusCode::NOT_FOUND, &format!("peer has no such resource: {path}"))
        }
        Err(GatewayError::Forbidden(message)) => plain(StatusCode::FORBIDDEN, &format!("peer refused: {message}")),
        Err(GatewayError::Backend(message)) => {
            // The detail (transport errors, peer statuses) is for the log,
            // not for whoever sent the request.
            eprintln!("[idfon.gateway] backend error (account={account}): {message}");
            plain(StatusCode::BAD_GATEWAY, "peer unavailable")
        }
        Err(GatewayError::Busy) => {
            let mut response = plain(StatusCode::SERVICE_UNAVAILABLE, "busy; try again in a few seconds");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            response
        }
    };
    (response, Some(subject), Some(account))
}

/// Prometheus text exposition (the probe body, not an app response).
fn plain_metrics(body: &str) -> Response<ResponseBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
        .body(bytes_body(body.to_owned()))
        .expect("static response builds")
}

fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

/// Swaps a plain-text error's body for the [`ErrorPage`] HTML, keeping the
/// status and every other header (e.g. `Retry-After`).
fn browser_error(pages: &dyn ErrorPage, response: Response<ResponseBody>) -> Response<ResponseBody> {
    let status = response.status();
    let plain_text = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    if !(status.is_client_error() || status.is_server_error()) || !plain_text {
        return response;
    }
    let Some(html) = pages.html(status) else {
        return response;
    };
    let (mut parts, _) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Response::from_parts(parts, bytes_body(html))
}

fn plain(status: StatusCode, body: &str) -> Response<ResponseBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(bytes_body(body.to_owned()))
        .expect("static response builds")
}

/// True when `Host` (and, if present, `Origin`) names a loopback authority, a
/// `*.localhost` name, or `*.<origin_domain>`. Blocks DNS-rebinding from a
/// foreign web origin.
fn hosts_allowed(headers: &HeaderMap, origin_domain: Option<&str>, strict_origin: Option<(u16, &str)>) -> bool {
    let request_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|authority| host_without_port(authority).to_owned());
    let host_ok = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|authority| {
            request_host
                .as_deref()
                .is_some_and(|host| allowed_host(host, origin_domain))
                && strict_origin.is_none_or(|(port, _)| authority_port(authority) == Some(port))
        });
    let origin_ok = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => Uri::try_from(origin).ok().is_some_and(|uri| {
            uri.host().is_some_and(|host| {
                allowed_host(host, origin_domain)
                    && strict_origin.is_none_or(|(port, scheme)| {
                        uri.scheme_str() == Some(scheme)
                            && effective_port(&uri) == Some(port)
                            && request_host
                                .as_deref()
                                .is_some_and(|request_host| request_host.eq_ignore_ascii_case(host))
                    })
            })
        }),
    };
    host_ok && origin_ok
}

fn authority_port(authority: &str) -> Option<u16> {
    Uri::try_from(format!("http://{authority}"))
        .ok()
        .and_then(|uri| uri.port_u16())
        .or_else(|| {
            authority
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse::<u16>().ok())
                .filter(|_| authority.starts_with('['))
        })
}

fn effective_port(uri: &Uri) -> Option<u16> {
    uri.port_u16().or_else(|| match uri.scheme_str()? {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    })
}

fn allowed_host(host: &str, origin_domain: Option<&str>) -> bool {
    if host == "127.0.0.1" || host == "localhost" || host == "::1" || host.ends_with(".localhost") {
        return true;
    }
    match origin_domain {
        Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
        None => false,
    }
}

fn host_without_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &rest[..end];
        }
    }
    host.split(':').next().unwrap_or(host)
}

/// Resolves the request target: `account` + `path`.
///
/// A domain edge is **subdomain-only**: the path form (`/<ref>/<path>`) gives
/// every peer the same origin, so cookies and web storage leak across peers.
/// The path form is accepted only when no `origin_domain` is configured (raw-IP
/// / localhost / dev edges, where wildcard DNS/TLS is unavailable).
fn target(uri: &Uri, headers: &HeaderMap, origin_domain: Option<&str>) -> Option<(String, String)> {
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(host_without_port)
    {
        if let Some(account) = virtual_host_account(host, origin_domain) {
            return Some((account, uri.path().to_owned()));
        }
    }
    if origin_domain.is_some() {
        return None;
    }
    let mut segments = uri.path().trim_start_matches('/').splitn(2, '/');
    let account = segments.next().filter(|s| !s.is_empty())?.to_owned();
    let path = match segments.next() {
        Some(rest) if !rest.is_empty() => format!("/{rest}"),
        _ => "/".to_owned(),
    };
    Some((account, path))
}

/// The account named by a virtual host (`<account>.localhost` or
/// `<account>.<origin_domain>`), if any.
fn virtual_host_account(host: &str, origin_domain: Option<&str>) -> Option<String> {
    if let Some(account) = host.strip_suffix(".localhost").filter(|a| !a.is_empty()) {
        return Some(account.to_owned());
    }
    if let Some(domain) = origin_domain {
        if let Some(account) = host.strip_suffix(&format!(".{domain}")).filter(|a| !a.is_empty()) {
            return Some(account.to_owned());
        }
    }
    None
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_owned)
}

fn query_token(uri: &Uri) -> Option<String> {
    uri.query().and_then(|query| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "token").then(|| value.to_owned())
        })
    })
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(header::COOKIE)?.to_str().ok()?.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then(|| value.trim().to_owned())
    })
}

/// Length-independent comparison, so token checks don't leak length/prefix.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Resolves an `idfon://` account ref to a dialable peer.
///
/// Ref resolution needs the peer store, which the gateway does not own, so the
/// embedder supplies this. `account` is whatever the HTTP request named — the
/// derived `blake3(account_id)` handle in the canonical case, but any ref the
/// embedder chooses to accept (account id, endpoint id, alias, name). Returning
/// `None` yields 404.
pub trait AccountResolver: Send + Sync + 'static {
    fn resolve(&self, account: &str) -> Option<EndpointAddr>;
}

/// Default backend: fetch a resource from a peer over HTTP/3.
///
/// The peer hosts an axum router with [`idfon_h3::serve_router`]; this issues a
/// `GET <path>` over [`idfon_h3::ALPN`] and returns the response body.
pub struct IrohBackend {
    client: H3Client,
    resolver: Arc<dyn AccountResolver>,
    cache: ResolveCache,
    /// Bytes of answers that may be held at once; `None` is no limit.
    held: Option<Arc<Semaphore>>,
}

/// How long a resolver answer is reused before the peer store is read again.
const RESOLVE_TTL: Duration = Duration::from_secs(30);
/// How long a client may take to send its request head.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a peer may take to answer a proxied request, body included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

impl IrohBackend {
    pub fn new(transport: &IrohTransport, resolver: impl AccountResolver) -> Result<Self, GatewayError> {
        Ok(Self {
            client: H3Client::new(transport).map_err(|error| GatewayError::Backend(error.to_string()))?,
            resolver: Arc::new(resolver),
            cache: ResolveCache::new(RESOLVE_TTL),
            held: None,
        })
    }

    /// Holds at most `bytes` of answers at once, each counted from its first
    /// byte until the last has been written to whoever asked; past it a fetch
    /// is [`GatewayError::Busy`] (a 503). For a server anyone may ask: an
    /// answer is collected whole before it is sent, so without a limit the
    /// slowest readers decide how much memory it takes. By bytes and not by
    /// number, so requests that wait for an absent peer use up nothing.
    pub fn with_held_limit(mut self, bytes: usize) -> Self {
        self.held = Some(Arc::new(Semaphore::new(bytes)));
        self
    }
}

impl Backend for IrohBackend {
    async fn fetch(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        // A peer that never finishes must not hold the request (and its task)
        // forever.
        tokio::time::timeout(FETCH_TIMEOUT, self.fetch_inner(caller, account, path))
            .await
            .unwrap_or_else(|_| Err(GatewayError::Backend("peer timed out".to_owned())))
    }
}

impl IrohBackend {
    async fn fetch_inner(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        let addr = self
            .cache
            .resolve(account, self.resolver.as_ref())
            .ok_or_else(|| GatewayError::UnknownAccount(account.to_owned()))?;
        // Direct addresses change over time; the client refreshes its known set.
        self.client.add_address(&addr);
        let mut request = self.client.get(&addr, path);
        // Forward the caller's credential so the peer can authorize the issuer
        // rather than this transport peer (P3 transparent edge).
        if let Some(ticket) = &caller.ticket {
            request = request.header("x-idfon-ticket", ticket.clone());
        }
        let response = request
            .send()
            .await
            .map_err(|error| GatewayError::Backend(error.to_string()))?;
        if response.status == StatusCode::NOT_FOUND {
            return Err(GatewayError::NotFound(path.to_owned()));
        }
        if response.status == StatusCode::FORBIDDEN {
            return Err(GatewayError::Forbidden(path.to_owned()));
        }
        if !response.status.is_success() {
            return Err(GatewayError::Backend(format!("peer returned {}", response.status)));
        }
        let content_type = response
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let body = capped_body(response.bytes_stream(), self.held.as_ref()).await?;
        Ok(Resource { content_type, body })
    }
}

/// A collected body and the part of the held limit it uses, for as long as
/// any of its bytes wait to be sent.
struct HeldBody {
    bytes: Vec<u8>,
    _held: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for HeldBody {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Reads a body with a running cap: whoever answers must not make us buffer
/// an unbounded body before its size is checked. `held` is what all bodies
/// together may use ([`IrohBackend::with_held_limit`]).
async fn capped_body<B, E>(
    stream: impl futures_util::Stream<Item = Result<B, E>>,
    held: Option<&Arc<Semaphore>>,
) -> Result<Bytes, GatewayError>
where
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut stream = std::pin::pin!(stream);
    let mut body = Vec::new();
    let mut permit: Option<OwnedSemaphorePermit> = None;
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|error| GatewayError::Backend(error.to_string()))?;
        let chunk = chunk.as_ref();
        if body.len() + chunk.len() > MAX_RESOURCE_BYTES {
            return Err(GatewayError::Backend("resource too large".to_owned()));
        }
        if let Some(held) = held {
            // At most MAX_RESOURCE_BYTES, so the length fits.
            let more = held
                .clone()
                .try_acquire_many_owned(chunk.len() as u32)
                .map_err(|_| GatewayError::Busy)?;
            match &mut permit {
                Some(permit) => permit.merge(more),
                None => permit = Some(more),
            }
        }
        body.extend_from_slice(chunk);
    }
    Ok(match permit {
        Some(held) => Bytes::from_owner(HeldBody {
            bytes: body,
            _held: held,
        }),
        None => body.into(),
    })
}

/// Answers [`ResolveCache`] holds at once.
const MAX_RESOLVED: usize = 10_000;

/// Caches a resolver's `EndpointAddr` answers for a short TTL so the peer store
/// is not re-read on every request. A miss re-resolves; `None` is not cached.
struct ResolveCache {
    ttl: Duration,
    // carried-state: scope=cache, ends=resolve() re-resolves an entry older than its ttl (RESOLVE_TTL, 30 s);
    // past MAX_RESOLVED the lapsed ones go, and if none lapsed, all
    entries: Mutex<HashMap<String, (EndpointAddr, Instant)>>,
}

impl ResolveCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn resolve(&self, account: &str, resolver: &dyn AccountResolver) -> Option<EndpointAddr> {
        let now = Instant::now();
        if let Ok(entries) = self.entries.lock() {
            if let Some((addr, at)) = entries.get(account) {
                if now.duration_since(*at) < self.ttl {
                    return Some(addr.clone());
                }
            }
        }
        let addr = resolver.resolve(account)?;
        if let Ok(mut entries) = self.entries.lock() {
            // On an open edge every ref anyone asks for is an account.
            if entries.len() >= MAX_RESOLVED && !entries.contains_key(account) {
                entries.retain(|_, (_, at)| now.duration_since(*at) < self.ttl);
                if entries.len() >= MAX_RESOLVED {
                    entries.clear();
                }
            }
            entries.insert(account.to_owned(), (addr.clone(), now));
        }
        Some(addr)
    }
}

/// Direct-first routing: try `primary`; on a transport failure, try `secondary`.
/// Definitive answers (`NotFound`, `UnknownAccount`) are returned as-is, so a
/// peer's 404 is not retried through the edge.
pub struct FallbackBackend<P, S> {
    primary: P,
    secondary: S,
}

impl<P, S> FallbackBackend<P, S> {
    pub fn new(primary: P, secondary: S) -> Self {
        Self { primary, secondary }
    }
}

impl<P: Backend, S: Backend> Backend for FallbackBackend<P, S> {
    async fn fetch(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        match self.primary.fetch(caller, account, path).await {
            Ok(resource) => Ok(resource),
            Err(GatewayError::Backend(direct)) => match self.secondary.fetch(caller, account, path).await {
                Ok(resource) => Ok(resource),
                Err(secondary) => Err(GatewayError::Backend(format!("direct: {direct}; edge: {secondary}"))),
            },
            Err(other) => Err(other),
        }
    }
}

/// Fetches through the public edge: `GET <base>/<ref><path>` with an opaque
/// auth header (bearer token or capability ticket). The last-resort leg of
/// direct-first routing.
pub struct EdgeBackend {
    base: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
}

impl EdgeBackend {
    pub fn new(base: impl Into<String>, headers: Vec<(String, String)>) -> Result<Self, GatewayError> {
        // A read timeout, not one for the whole answer: a slow link may take
        // its time, an edge that went silent may not hold the page.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|error| GatewayError::Backend(error.to_string()))?;
        Ok(Self::with_client(base, headers, client))
    }

    pub fn with_client(base: impl Into<String>, headers: Vec<(String, String)>, client: reqwest::Client) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_owned(),
            headers,
            client,
        }
    }
}

impl Backend for EdgeBackend {
    async fn fetch(&self, caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
        let url = format!("{}/{}{}", self.base, account, path);
        let mut request = self.client.get(&url);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        if let Some(ticket) = &caller.ticket {
            request = request.header("x-idfon-ticket", ticket.clone());
        }
        let response = request
            .send()
            .await
            .map_err(|error| GatewayError::Backend(error.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(GatewayError::NotFound(path.to_owned()));
        }
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Err(GatewayError::Forbidden(path.to_owned()));
        }
        if !response.status().is_success() {
            return Err(GatewayError::Backend(format!("edge returned {}", response.status())));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let body = capped_body(response.bytes_stream(), None).await?;
        Ok(Resource { content_type, body })
    }
}

/// Notes allocation sizes for the stress tests (crates/idfon-stress).
#[cfg(test)]
#[global_allocator]
static METER: idfon_stress::Meter = idfon_stress::Meter;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    struct Static(HashMap<(String, String), Vec<u8>>);

    impl Backend for Static {
        async fn fetch(&self, _caller: &Caller, account: &str, path: &str) -> Result<Resource, GatewayError> {
            self.0
                .get(&(account.to_owned(), path.to_owned()))
                .map(|body| Resource {
                    content_type: "text/plain".to_owned(),
                    body: body.clone().into(),
                })
                .ok_or_else(|| GatewayError::NotFound(path.to_owned()))
        }
    }

    struct PublicOnly;

    impl Authorizer for PublicOnly {
        fn authorize(&self, _caller: &Caller, account: &str, path: &str) -> bool {
            account == "acct" && path.starts_with("/public")
        }
    }

    /// Verifies a plain `x-subject` header, so the caller-context plumbing is
    /// observable end to end.
    struct SubjectAuth;

    impl Authenticator for SubjectAuth {
        fn authenticate(&self, headers: &HeaderMap, _uri: &Uri) -> Option<Caller> {
            headers
                .get("x-subject")
                .and_then(|value| value.to_str().ok())
                .map(|subject| Caller {
                    subject: subject.to_owned(),
                    ticket: None,
                    scope: None,
                })
        }
    }

    struct SubjectAlice;

    impl Authorizer for SubjectAlice {
        fn authorize(&self, caller: &Caller, _account: &str, _path: &str) -> bool {
            caller.subject == "alice"
        }
    }

    /// One observed request: (path, status, caller, account).
    type Observed = (String, u16, Option<String>, Option<String>);

    #[derive(Default)]
    struct TestObserver {
        events: Mutex<Vec<Observed>>,
    }

    impl RequestObserver for TestObserver {
        fn observe(&self, event: &RequestEvent<'_>) {
            self.events.lock().unwrap().push((
                event.path.to_owned(),
                event.status.as_u16(),
                event.caller.map(str::to_owned),
                event.account.map(str::to_owned),
            ));
        }

        fn render_metrics(&self) -> Option<String> {
            Some("idfon_test_total 1\n".to_owned())
        }
    }

    async fn gateway() -> GatewayHandle {
        let mut map = HashMap::new();
        map.insert(
            ("acct".to_owned(), "/public/readme.txt".to_owned()),
            b"hello resource".to_vec(),
        );
        serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds")
    }

    /// Minimal HTTP/1.1 client: enough to assert status + body without a dep.
    async fn get(addr: SocketAddr, path: &str, host: &str, token: Option<&str>, origin: Option<&str>) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(origin) = origin {
            request.push_str(&format!("Origin: {origin}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw);
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    /// Answers with the client address the gateway handed it.
    struct EchoClient;

    impl LocalRoute for EchoClient {
        fn matches(&self, _method: &Method, _account: &str, path: &str) -> bool {
            path == "/whoami"
        }

        fn handle(
            &self,
            _method: &Method,
            _account: &str,
            _path: &str,
            _headers: &HeaderMap,
            _uri: &Uri,
            _body: Incoming,
        ) -> Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send + '_>> {
            Box::pin(async { plain(StatusCode::OK, "no client") })
        }

        fn handle_from(
            &self,
            client: Option<IpAddr>,
            _method: &Method,
            _account: &str,
            _path: &str,
            _headers: &HeaderMap,
            _uri: &Uri,
            _body: Incoming,
        ) -> Pin<Box<dyn Future<Output = Response<ResponseBody>> + Send + '_>> {
            let body = client.map_or("none".to_owned(), |ip| ip.to_string());
            Box::pin(async move { plain(StatusCode::OK, &body) })
        }
    }

    #[tokio::test]
    async fn local_routes_see_the_client_address() {
        let handle = serve(
            Config {
                local_routes: vec![Arc::new(EchoClient)],
                ..Config::default()
            },
            Static(HashMap::new()),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let (status, body) = get(handle.local_addr(), "/acct/whoami", "127.0.0.1", None, None).await;
        assert_eq!(status, 200);
        assert_eq!(body, "127.0.0.1");
        handle.shutdown();
    }

    #[tokio::test]
    async fn serves_an_authorized_resource_and_rejects_everything_else() {
        let handle = gateway().await;
        let addr = handle.local_addr();
        let token = Some("s3cret");

        // Virtual-host addressing: the path passes through untouched.
        let (status, body) = get(addr, "/public/readme.txt", "acct.localhost", token, None).await;
        assert_eq!(status, 200);
        assert_eq!(body, "hello resource");

        // Path-based addressing is also accepted.
        let (status, body) = get(addr, "/acct/public/readme.txt", "127.0.0.1", token, None).await;
        assert_eq!(status, 200);
        assert_eq!(body, "hello resource");

        // Authorizer denies.
        let (status, _) = get(addr, "/private/x", "acct.localhost", token, None).await;
        assert_eq!(status, 403);

        // Missing token.
        let (status, _) = get(addr, "/public/readme.txt", "acct.localhost", None, None).await;
        assert_eq!(status, 401);

        // Foreign web origin (DNS rebinding).
        let (status, _) = get(
            addr,
            "/public/readme.txt",
            "acct.localhost",
            token,
            Some("https://evil.example"),
        )
        .await;
        assert_eq!(status, 403);

        // Traversal.
        let (status, _) = get(addr, "/acct/../secret", "127.0.0.1", token, None).await;
        assert_eq!(status, 400);

        handle.shutdown();
    }

    struct Pages;

    impl ErrorPage for Pages {
        fn html(&self, status: StatusCode) -> Option<String> {
            (status != StatusCode::FORBIDDEN).then(|| format!("<h1>{}</h1>", status.as_u16()))
        }
    }

    async fn get_accepting(
        addr: SocketAddr,
        path: &str,
        host: &str,
        token: Option<&str>,
        accept: &str,
    ) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: {accept}\r\nConnection: close\r\n");
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        (status, text)
    }

    #[tokio::test]
    async fn browsers_get_the_error_page_and_clients_keep_plain_text() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/public/x".to_owned()), b"x".to_vec());
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                error_page: Some(Arc::new(Pages)),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();
        let browser = "text/html,application/xhtml+xml,*/*;q=0.8";

        let (status, raw) = get_accepting(addr, "/public/x", "acct.localhost", None, browser).await;
        assert_eq!(status, 401);
        assert!(raw.contains("<h1>401</h1>"), "{raw}");
        assert!(raw.to_ascii_lowercase().contains("content-type: text/html"), "{raw}");
        assert!(!raw.contains("missing or invalid credentials"), "{raw}");

        // Not a browser: the plain-text body stays.
        let (status, raw) = get_accepting(addr, "/public/x", "acct.localhost", None, "*/*").await;
        assert_eq!(status, 401);
        assert!(raw.ends_with("missing or invalid credentials"), "{raw}");

        // The page may decline a status (here 403): plain text stays.
        let (status, raw) = get_accepting(addr, "/private", "acct.localhost", Some("s3cret"), browser).await;
        assert_eq!(status, 403);
        assert!(raw.ends_with("not authorized"), "{raw}");

        // Success responses are never touched.
        let (status, raw) = get_accepting(addr, "/public/x", "acct.localhost", Some("s3cret"), browser).await;
        assert_eq!(status, 200);
        assert!(raw.ends_with("\r\n\r\nx"), "{raw}");

        handle.shutdown();
    }

    #[tokio::test]
    async fn refuses_a_non_loopback_bind_without_a_token() {
        let mut map = HashMap::new();
        map.insert(("a".to_owned(), "/".to_owned()), b"x".to_vec());
        let result = serve(
            Config {
                bind: "0.0.0.0:0".parse().unwrap(),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn carries_the_verified_caller_to_the_authorizer() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/".to_owned()), b"hi".to_vec());
        let handle = serve(
            Config {
                auth: Some(Arc::new(SubjectAuth)),
                ..Config::default()
            },
            Static(map),
            SubjectAlice,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();

        // Authenticator rejects (no subject header).
        let (status, _) = get(addr, "/acct/", "127.0.0.1", None, None).await;
        assert_eq!(status, 401);

        // Verified, but not alice.
        let (status, _) = get_with(addr, "/acct/", "127.0.0.1", &[("x-subject", "bob")]).await;
        assert_eq!(status, 403);

        // Verified as alice.
        let (status, body) = get_with(addr, "/acct/", "127.0.0.1", &[("x-subject", "alice")]).await;
        assert_eq!(status, 200);
        assert_eq!(body, "hi");
        handle.shutdown();
    }

    #[tokio::test]
    async fn observes_requests_and_serves_authenticated_metrics() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/public/readme.txt".to_owned()), b"hi".to_vec());
        let observer = Arc::new(TestObserver::default());
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                health_path: Some("/healthz".to_owned()),
                metrics_path: Some("/metrics".to_owned()),
                observer: Some(observer.clone()),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();

        let (status, body) = get(addr, "/acct/public/readme.txt", "127.0.0.1", Some("s3cret"), None).await;
        assert_eq!((status, body.as_str()), (200, "hi"));
        let (status, _) = get(addr, "/acct/private/x", "127.0.0.1", Some("s3cret"), None).await;
        assert_eq!(status, 403);
        // Health is a probe: served before auth and not observed.
        let (status, _) = get(addr, "/healthz", "127.0.0.1", None, None).await;
        assert_eq!(status, 200);

        {
            let events = observer.events.lock().unwrap();
            assert_eq!(events.len(), 2, "resource + denied observed, health not");
            assert_eq!(events[0].0, "/acct/public/readme.txt");
            assert_eq!(events[0].1, 200);
            assert_eq!(events[0].2.as_deref(), Some("local"));
            assert_eq!(events[0].3.as_deref(), Some("acct"));
            assert_eq!(events[1].1, 403);
        }

        // Metrics is gated by auth and is itself a probe (not counted).
        let (status, _) = get(addr, "/metrics", "127.0.0.1", None, None).await;
        assert_eq!(status, 401);
        let (status, body) = get(addr, "/metrics", "127.0.0.1", Some("s3cret"), None).await;
        assert_eq!(status, 200);
        assert!(body.starts_with("idfon_test_total 1"));
        assert_eq!(observer.events.lock().unwrap().len(), 2, "metrics not observed");

        handle.shutdown();
    }

    #[test]
    fn page_credentials_are_peer_and_directory_scoped() {
        let prefix = resource_scope_path("/fs/charts/index.html").unwrap();
        assert_eq!(prefix, "/fs/charts/");
        assert_eq!(resource_scope_path("/index.html").as_deref(), Some("/"));
        assert_eq!(resource_scope_path("/fs/charts/").as_deref(), Some("/fs/charts/"));
        assert!(resource_scope_path("/fs/../secret.html").is_none());
        assert!(resource_scope_path("/fs/%2e%2e/secret.html").is_none());
        assert!(resource_scope_path("/fs/%252e%252e/secret.html").is_none());
        assert!(resource_scope_path("/fs%2fprivate/index.html").is_none());

        let token = issue_scoped_token("master", "peer-a", &prefix, now_seconds() + 60).unwrap();
        let auth = StaticToken::new("master");
        let query_uri: Uri = "/?token=master".parse().unwrap();
        assert!(auth.authenticate(&HeaderMap::new(), &query_uri).is_none());
        let scoped_query: Uri = format!("/?token={token}").parse().unwrap();
        assert!(auth.authenticate(&HeaderMap::new(), &scoped_query).is_some());
        let scope = verify_scoped_token("master", &token).unwrap();
        assert!(scope.allows("peer-a", "/fs/charts/index.html"));
        assert!(scope.allows("peer-a", "/fs/charts/data.json"));
        assert!(!scope.allows("peer-b", "/fs/charts/data.json"));
        assert!(!scope.allows("peer-a", "/fs/private/secret.txt"));
        assert!(!scope.allows("peer-a", "/fs/charts/../private"));
        assert!(!scope.allows("peer-a", "/fs/charts/%2e%2e/private"));
        let tampered = format!(
            "{}{}",
            &token[..token.len() - 1],
            if token.ends_with('0') { '1' } else { '0' }
        );
        assert!(verify_scoped_token("master", &tampered).is_none());
        assert!(verify_scoped_token("wrong", &token).is_none());
        let expired = issue_scoped_token("master", "peer-a", &prefix, now_seconds().saturating_sub(1)).unwrap();
        assert!(verify_scoped_token("master", &expired).is_none());
    }

    #[tokio::test]
    async fn strict_origin_rejects_alternate_ports() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/public/".to_owned()), b"hi".to_vec());
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                strict_origin: true,
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();
        let host = format!("acct.localhost:{}", addr.port());
        let origin = format!("http://{host}");
        let (status, _) = get(addr, "/public/", &host, Some("s3cret"), Some(&origin)).await;
        assert_eq!(status, 200);
        let (status, _) = get(
            addr,
            "/public/",
            &format!("acct.localhost:{}", addr.port() + 1),
            Some("s3cret"),
            Some(&origin),
        )
        .await;
        assert_eq!(status, 403, "Host port must match the listener");
        let (status, _) = get(
            addr,
            "/public/",
            &host,
            Some("s3cret"),
            Some(&format!("http://acct.localhost:{}", addr.port() + 1)),
        )
        .await;
        assert_eq!(status, 403, "Origin port must match the listener");
        let (status, _) = get(
            addr,
            "/public/",
            &host,
            Some("s3cret"),
            Some(&format!("http://other.localhost:{}", addr.port())),
        )
        .await;
        assert_eq!(status, 403, "Origin host must match Host");
        handle.shutdown();
    }

    #[tokio::test]
    async fn domain_edge_rejects_the_path_form() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/public/readme.txt".to_owned()), b"hi".to_vec());
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                origin_domain: Some("idfon.net".to_owned()),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();
        let token = Some("s3cret");

        // The subdomain form works.
        let (status, body) = get(addr, "/public/readme.txt", "acct.idfon.net", token, None).await;
        assert_eq!((status, body.as_str()), (200, "hi"));

        // The path form must not: it would give every peer one origin, leaking
        // cookies/storage across peers.
        let (status, _) = get(addr, "/acct/public/readme.txt", "idfon.net", token, None).await;
        assert_ne!(status, 200, "path form must be rejected on a domain edge");
    }

    #[tokio::test]
    async fn accepts_the_edge_origin_domain() {
        let mut map = HashMap::new();
        map.insert(("acct".to_owned(), "/public/readme.txt".to_owned()), b"hi".to_vec());
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                origin_domain: Some("idfon.net".to_owned()),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();
        let token = Some("s3cret");

        // <ref>.idfon.net virtual host resolves the account.
        let (status, body) = get(addr, "/public/readme.txt", "acct.idfon.net", token, None).await;
        assert_eq!(status, 200);
        assert_eq!(body, "hi");

        // A matching Origin is accepted; a foreign one is not.
        let (status, _) = get(
            addr,
            "/public/readme.txt",
            "acct.idfon.net",
            token,
            Some("https://acct.idfon.net"),
        )
        .await;
        assert_eq!(status, 200);
        let (status, _) = get(
            addr,
            "/public/readme.txt",
            "acct.idfon.net",
            token,
            Some("https://evil.example"),
        )
        .await;
        assert_eq!(status, 403);

        // A host outside the configured domain is still rejected.
        let (status, _) = get(addr, "/public/readme.txt", "acct.evil.example", token, None).await;
        assert_eq!(status, 403);

        handle.shutdown();
    }

    /// HTTP GET with arbitrary extra headers.
    async fn get_with(addr: SocketAddr, path: &str, host: &str, extra: &[(&str, &str)]) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for (name, value) in extra {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.expect("read");
        let text = String::from_utf8_lossy(&raw);
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_owned())
            .unwrap_or_default();
        (status, body)
    }

    struct CountingResolver {
        calls: std::sync::atomic::AtomicUsize,
        addr: EndpointAddr,
    }

    impl AccountResolver for CountingResolver {
        fn resolve(&self, account: &str) -> Option<EndpointAddr> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            (account == "acct").then(|| self.addr.clone())
        }
    }

    #[test]
    fn resolve_cache_serves_within_ttl_and_skips_misses() {
        let addr = EndpointAddr::new(iroh::SecretKey::from_bytes(&[7u8; 32]).public());
        let resolver = CountingResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
            addr,
        };
        let cache = ResolveCache::new(Duration::from_secs(60));

        assert!(cache.resolve("acct", &resolver).is_some());
        assert!(cache.resolve("acct", &resolver).is_some());
        assert_eq!(
            resolver.calls.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the second hit is served from the cache"
        );

        // Unknown refs are not cached.
        assert!(cache.resolve("nope", &resolver).is_none());
        assert!(cache.resolve("nope", &resolver).is_none());
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::Relaxed), 3);
    }

    /// The cache kept an address for every ref ever asked for, and on an open
    /// edge anyone can ask for any number of made-up ones.
    #[test]
    fn resolve_cache_is_bounded() {
        struct Everyone(EndpointAddr);
        impl AccountResolver for Everyone {
            fn resolve(&self, _account: &str) -> Option<EndpointAddr> {
                Some(self.0.clone())
            }
        }
        let resolver = Everyone(EndpointAddr::new(iroh::SecretKey::from_bytes(&[7u8; 32]).public()));
        let cache = ResolveCache::new(Duration::from_secs(60));
        for n in 0..MAX_RESOLVED * 2 + 5 {
            assert!(cache.resolve(&format!("ref-{n}"), &resolver).is_some());
        }
        assert!(cache.entries.lock().unwrap().len() <= MAX_RESOLVED);
    }

    struct FailBackend;

    impl Backend for FailBackend {
        async fn fetch(&self, _caller: &Caller, _account: &str, _path: &str) -> Result<Resource, GatewayError> {
            Err(GatewayError::Backend("direct transport failed".to_owned()))
        }
    }

    #[tokio::test]
    async fn fallback_tries_the_secondary_only_on_transport_failure() {
        let mut primary = HashMap::new();
        primary.insert(("acct".to_owned(), "/x".to_owned()), b"direct".to_vec());
        let mut secondary = HashMap::new();
        secondary.insert(("acct".to_owned(), "/x".to_owned()), b"edge".to_vec());

        // Primary succeeds: the secondary is never consulted.
        let backend = FallbackBackend::new(Static(primary), Static(HashMap::new()));
        assert_eq!(
            backend.fetch(&Caller::anonymous(), "acct", "/x").await.unwrap().body,
            b"direct"[..]
        );

        // Primary transport failure: the secondary serves.
        let backend = FallbackBackend::new(FailBackend, Static(secondary));
        assert_eq!(
            backend.fetch(&Caller::anonymous(), "acct", "/x").await.unwrap().body,
            b"edge"[..]
        );

        // A definitive primary 404 is not retried through the secondary.
        let backend = FallbackBackend::new(Static(HashMap::new()), FailBackend);
        assert!(matches!(
            backend.fetch(&Caller::anonymous(), "acct", "/x").await,
            Err(GatewayError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn edge_backend_fetches_through_a_gateway() {
        let mut map = HashMap::new();
        map.insert(
            ("acct".to_owned(), "/public/readme.txt".to_owned()),
            b"via edge".to_vec(),
        );
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("tok"))),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");

        let backend = EdgeBackend::new(
            format!("http://{}", handle.local_addr()),
            vec![("Authorization".to_owned(), "Bearer tok".to_owned())],
        )
        .expect("backend builds");
        let resource = backend
            .fetch(&Caller::anonymous(), "acct", "/public/readme.txt")
            .await
            .expect("fetches");
        assert_eq!(resource.body, b"via edge"[..]);

        // A peer's explicit refusal stays a Forbidden, not a generic backend
        // error, so a client can tell "denied" from "transport failed".
        assert!(matches!(
            backend.fetch(&Caller::anonymous(), "acct", "/private/x").await,
            Err(GatewayError::Forbidden(_))
        ));

        // The edge enforces its auth; a missing credential is a backend error.
        let unauthenticated = EdgeBackend::new(format!("http://{}", handle.local_addr()), vec![]).unwrap();
        assert!(matches!(
            unauthenticated
                .fetch(&Caller::anonymous(), "acct", "/public/readme.txt")
                .await,
            Err(GatewayError::Backend(_))
        ));

        handle.shutdown();
    }

    // Throwaway self-signed localhost cert/key for the TLS test only.
    const TEST_CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIDBjCCAe6gAwIBAgIUJwjjiqFWM9QftAcJGMI/keSP1zAwDQYJKoZIhvcNAQEL\nBQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTAwNzE4NDQxOFoYDzIxMjYw\nOTEzMTg0NDE4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEB\nAQUAA4IBDwAwggEKAoIBAQCz4P/Pr9In6Gbqt7Xk9GMlEvS9b95bKHjwd2IRydju\nCLXBwiotoOLandPED0iiehLJktnelsClFETszGh40mmsOIoX4DOVin1CqrV6pH5U\nmX8vjhKNoRN2WnVBz7tEGbNGaFQl2qvHwzvLHe6Lif3feB5mirBNOMOb3qHKO83b\nCOyDdTNQ8XFQ1OBgzd36aPBusTRIccPoPbQt4ZmZbAYmZ+vpl3q+2BLFHRPcURjO\n4gZbKT6TWDorl5z3pkTaPbQ2xQ7qxBZzripek61fPaXFScgKxByAD2ilv+qHahiF\nX6Es+JQ49BXzfsFI6cUV1x9SBCnzxeywzMJMBCp3jXYHAgMBAAGjTjBMMB0GA1Ud\nDgQWBBR9vfFbO8cxxGppa9N0GMLAvne/4TAPBgNVHRMBAf8EBTADAQH/MBoGA1Ud\nEQQTMBGCCWxvY2FsaG9zdIcEfwAAATANBgkqhkiG9w0BAQsFAAOCAQEAJJPmLa0F\nsPl5K7QbyQ9LCKe6kw5UkSvHY3wipoZDIykVIhPBoPeGr+uKjtfGS8vKQ+olpeLS\na0zN/MCP83arhSv4186jj39KX7MPFOpDs/i3X3sZWZnKbXjYZPe+xR4nS8xl9Z5V\n/SPFg5eGJeolXV8hUOCxABwFTWw5SDyZCT01dYzJb2PQDMxbt64FVdkBMey8YpG3\nOmgQEmf3eF6cKRMMlTrenWufRajk6iBEpmF1dg+OtGrpYfciEzuGghwxLKCZMY4M\nrdo21Z4idz9R6qNA5qmtBjmtYsPbHkikvQEf6biKIim78TlFjysuTCCGwCvxFndP\n8bpmxClB2xrKUg==\n-----END CERTIFICATE-----\n";
    const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCz4P/Pr9In6Gbq\nt7Xk9GMlEvS9b95bKHjwd2IRydjuCLXBwiotoOLandPED0iiehLJktnelsClFETs\nzGh40mmsOIoX4DOVin1CqrV6pH5UmX8vjhKNoRN2WnVBz7tEGbNGaFQl2qvHwzvL\nHe6Lif3feB5mirBNOMOb3qHKO83bCOyDdTNQ8XFQ1OBgzd36aPBusTRIccPoPbQt\n4ZmZbAYmZ+vpl3q+2BLFHRPcURjO4gZbKT6TWDorl5z3pkTaPbQ2xQ7qxBZzripe\nk61fPaXFScgKxByAD2ilv+qHahiFX6Es+JQ49BXzfsFI6cUV1x9SBCnzxeywzMJM\nBCp3jXYHAgMBAAECggEAGJ2jVEAa0dRHdTpzvWPGR5YLAPuUocPtnPaxaH7HXXe6\nq8vO6tSYBtPPXYa76WQsOwKKJyBZN54I+qDUcShWRresCi1n0cCUeLGUyTZGhXxF\n//OAzXnsCGfDoSB035Jmyq1PSqjclic9AQRVFypooBK3kk/LZZ3tguCaImtBtgYM\n7T3gH6aR9VlOHAOVMA4gjmuiUClpiIUXLgVwFH8QcLI6E6DR/IIdu9Xlc/SP5Lkq\nTZQMnaiManYAT89MScVn84WNY97u1zgIox9nnmDt8Vr4fBjD5TKphbuwtxc0DSNf\nucVxUYsW69BwLS2EiGdcQVs2aN4X4Y7SXmLmXKtIoQKBgQDy0XLDgItM/fncy3CG\n5gQkkCpe0zpi/TkqKqmR0Jf6VfpbvvhIeUu1jnixnPTkHcC1OhLLPEgFFViMY9Ut\nUFy/FrIpmzUqB+3PuxFY5KeCxk+JXo479mfY2wjlVRPbMJ9dHsbfl+ZCmBUnJnLA\nqiLbzH1Q9F9Ewa3MFLLUS9kO4QKBgQC9pNsxL9/SxlakCVIPM3g0DgThBi/HvJng\noJD1GqWFSp8fZFPDwLp/yDNIZ6LFkyvSCvhUqcte3H09p4JdJFrveb7ruJ7uTO1U\nbQRJGIkGkm0DDk9srWBLX8DP/wfd9GMvxUIv+DsnsbEbH4w/jXX9Xh9H+c5ksYuE\nni8TiC8p5wKBgGz2Qjqq11fgbJyBCmjulRNXQjw1K3E6UsmyRU+yvFBQ/rzm8IGN\nNMUvPsftOBOZql1oxwA+d88YKhktv37LHiN96ssy4+ONlVDvkDREv0q29QAe11Lf\nGvC8Mby/td5ZbloaMoIppuFhX7Sm0z3T2zqpA98tGgc/pl77Nth/hNLhAoGAPpxf\n9aRNrCPpVOzy16vxgpYiTDyjp7j/wKaiVRnADfquAEo6UYWezTNGox/8IGjPbeBL\nToBkcWQwQRu9sYygLTIvs1lXt2tUa6w2Xv+ntbDAJuMhm8q94QSy/ri/WyslWA8z\nI+07coZ6526J+i11B/p8L2ItHxdy7YzgE/3BPH8CgYA1n88J7KuMtvr2E7STB97E\nz2DVuTW6F/4qVL+W20Nq2y9RiYHghKNkkg/o/hIeKe3RIxIr5oz9mkFKDB4kMX0d\nUFVtUDNk38bK5lZpYjD6rofmFtoTOeM7f+T0LOPmLAeX78Fd3U/qJJ3vT4K42MZs\nLM6YOpxFZLwnEmDMr2WEfQ==\n-----END PRIVATE KEY-----\n";
    /// A P-256 cert with a SEC1 `EC PRIVATE KEY`, the shape acme.sh `ec-256`
    /// writes for the edge. Self-signed, test-only.
    const TEST_EC_CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIBejCCASCgAwIBAgIUBQ0zzgnLwahYdboA170Ws1vGLFEwCgYIKoZIzj0EAwIw\nFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIxNjAwMzczOFoYDzIxMjYxMTIy\nMDAzNzM4WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO\nPQMBBwNCAASsj4aUACsENjT6lG82PSeah6j1OAI1knRz7vVKre2efCn6zezREBut\n2YBJA9RvEq/bowTmbPWto6q4xC1i+OLpo04wTDAdBgNVHQ4EFgQUMaprUn7ZnuS0\nLbNztNiUc5HGK4owDwYDVR0TAQH/BAUwAwEB/zAaBgNVHREEEzARgglsb2NhbGhv\nc3SHBH8AAAEwCgYIKoZIzj0EAwIDSAAwRQIgfWFB5c4uS6cS8g2xrO1635QGLRgo\nt320qXFa8lPLe+UCIQCAB0TnvGaNzPQEN/r4e6aZbixVOsfO9bt+SpHCMT2okQ==\n-----END CERTIFICATE-----\n";
    const TEST_EC_KEY: &str = "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIJAVID3BXH/kyaXlwDkiTpif3hIWz42jSjPPpl+lxN9noAoGCCqGSM49\nAwEHoUQDQgAErI+GlAArBDY0+pRvNj0nmoeo9TgCNZJ0c+71Sq3tnnwp+s3s0RAb\nrdmASQPUbxKv26ME5mz1raOquMQtYvji6Q==\n-----END EC PRIVATE KEY-----\n";

    #[tokio::test]
    async fn serves_https_and_health_checks() {
        let dir = std::env::temp_dir().join(format!("idfon-gw-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();

        let mut map = HashMap::new();
        map.insert(
            ("acct".to_owned(), "/public/readme.txt".to_owned()),
            b"tls resource".to_vec(),
        );
        let handle = serve(
            Config {
                auth: Some(Arc::new(StaticToken::new("s3cret"))),
                tls: Some(TlsConfig { cert, key }),
                health_path: Some("/healthz".to_owned()),
                ..Config::default()
            },
            Static(map),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();

        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client builds");

        // Health bypasses auth over TLS.
        let response = client
            .get(format!("https://{addr}/healthz"))
            .send()
            .await
            .expect("health request");
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "ok");

        // A resource needs the token.
        let response = client
            .get(format!("https://{addr}/acct/public/readme.txt"))
            .bearer_auth("s3cret")
            .send()
            .await
            .expect("resource request");
        assert_eq!(response.status(), 200);
        // Security headers ride every response; HSTS only over TLS.
        let headers = response.headers().clone();
        assert_eq!(
            headers.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(headers.get("content-security-policy").is_some());
        assert!(headers.get("strict-transport-security").is_some());
        assert_eq!(response.text().await.unwrap(), "tls resource");

        let response = client
            .get(format!("https://{addr}/acct/public/readme.txt"))
            .send()
            .await
            .expect("unauthenticated request");
        assert_eq!(response.status(), 401);

        // Plain HTTP against the TLS port never gets an HTTP response.
        let (status, _) = get(addr, "/acct/public/readme.txt", "127.0.0.1", Some("s3cret"), None).await;
        assert_eq!(status, 0);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reloading_cert_reloads_on_change_and_keeps_the_last_good_key() {
        let dir = std::env::temp_dir().join(format!("idfon-gw-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();

        let resolver = ReloadingCert::new(TlsConfig {
            cert: cert.clone(),
            key: key.clone(),
        })
        .expect("initial cert loads");
        let first = resolver.load().expect("initial key");
        // Unchanged files are served from the cache.
        let again = resolver.load().expect("cached key");
        assert!(Arc::ptr_eq(&first, &again), "unchanged files stay cached");

        // A newer mtime invalidates the cache and re-reads from disk.
        let later = SystemTime::now() + Duration::from_secs(30);
        std::fs::File::options()
            .write(true)
            .open(&key)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let reloaded = resolver.load().expect("reloaded key");
        assert!(!Arc::ptr_eq(&first, &reloaded), "mtime change invalidates the cache");

        // A half-written rotated key must not drop TLS: keep the last good key.
        std::fs::write(&key, "-----BEGIN PRIVATE KEY-----\nnot a key\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&key)
            .unwrap()
            .set_modified(later + Duration::from_secs(30))
            .unwrap();
        let fallback = resolver.load().expect("fallback key");
        assert!(
            Arc::ptr_eq(&reloaded, &fallback),
            "a failed reload keeps the last good key"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn certified_key_reads_a_sec1_ec_key_and_names_a_missing_key() {
        let dir = std::env::temp_dir().join(format!("idfon-gw-pem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = TlsConfig {
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        };
        std::fs::write(&config.cert, TEST_EC_CERT).unwrap();
        std::fs::write(&config.key, TEST_EC_KEY).unwrap();
        certified_key(&config).expect("a SEC1 EC key loads");

        // A key file with no key in it (certs only) says so.
        std::fs::write(&config.key, TEST_EC_CERT).unwrap();
        let error = certified_key(&config).expect_err("no key");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "no private key in the TLS key file");

        // A missing file keeps its NotFound.
        std::fs::remove_file(&config.key).unwrap();
        let error = certified_key(&config).expect_err("missing key file");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// A listener whose first accepts fail, as they do when the process is
    /// out of file descriptors. `from` stands in for the address of its first
    /// connections, one each; the rest have their own.
    struct Flaky {
        inner: TcpListener,
        failures: usize,
        from: Vec<IpAddr>,
    }

    impl Accept for Flaky {
        async fn accept(&mut self) -> std::io::Result<(TcpStream, IpAddr)> {
            if self.failures > 0 {
                self.failures -= 1;
                return Err(std::io::Error::other("too many open files"));
            }
            let (stream, peer) = Accept::accept(&mut self.inner).await?;
            let from = if self.from.is_empty() {
                peer
            } else {
                self.from.remove(0)
            };
            Ok((stream, from))
        }
    }

    async fn gateway_with(tls: Option<TlsConfig>, failures: usize, limits: AcceptLimits) -> GatewayHandle {
        gateway_of(Static(HashMap::new()), tls, failures, limits, Vec::new()).await
    }

    async fn gateway_of(
        backend: impl Backend,
        tls: Option<TlsConfig>,
        failures: usize,
        limits: AcceptLimits,
        from: Vec<IpAddr>,
    ) -> GatewayHandle {
        let inner = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let addr = inner.local_addr().expect("addr");
        let config = Config {
            tls,
            health_path: Some("/healthz".to_owned()),
            ..Config::default()
        };
        serve_on(
            Flaky { inner, failures, from },
            addr,
            config,
            backend,
            PublicOnly,
            limits,
        )
        .expect("gateway starts")
    }

    fn quick_limits() -> AcceptLimits {
        AcceptLimits {
            handshake_timeout: Duration::from_millis(200),
            shares: Shares {
                serving: 8,
                waiting: 8,
                per_client: 8,
                local: 0,
            },
            write_stall: Duration::from_secs(5),
            retry_delay: Duration::from_millis(5),
        }
    }

    fn with_shares(change: impl FnOnce(&mut Shares)) -> AcceptLimits {
        let mut limits = quick_limits();
        change(&mut limits.shares);
        limits
    }

    /// Security review M11: the loop ended on the first accept error while
    /// the process lived on, deaf.
    #[tokio::test]
    async fn an_accept_error_does_not_end_the_accept_loop() {
        let handle = gateway_with(None, 3, quick_limits()).await;
        let health = tokio::time::timeout(
            Duration::from_secs(5),
            get(handle.local_addr(), "/healthz", "127.0.0.1", None, None),
        )
        .await
        .expect("the gateway still answers after failed accepts");
        assert_eq!(health.0, 200);
        handle.shutdown();
    }

    #[tokio::test]
    async fn a_stalled_tls_handshake_is_dropped() {
        let dir = std::env::temp_dir().join(format!("idfon-gw-stall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();
        let handle = gateway_with(Some(TlsConfig { cert, key }), 0, quick_limits()).await;

        // Connects and never sends a ClientHello.
        let mut silent = TcpStream::connect(handle.local_addr()).await.expect("connect");
        let mut byte = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(5), silent.read(&mut byte))
            .await
            .expect("the gateway drops a client that never starts the handshake");
        assert!(matches!(closed, Ok(0) | Err(_)), "closed, not answered");

        handle.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn connections_past_the_cap_wait_for_a_slot() {
        let limits = with_shares(|shares| shares.serving = 1);
        let handle = gateway_with(None, 0, limits).await;
        let addr = handle.local_addr();

        // One idle connection holds the only slot. The health request below
        // proves it was accepted: the kernel completes a connect on its own.
        let idle = TcpStream::connect(addr).await.expect("connect");
        let waiting = tokio::spawn(async move { get(addr, "/healthz", "127.0.0.1", None, None).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "a second connection is not served past the cap");

        drop(idle);
        let health = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("served once the slot frees")
            .expect("request task");
        assert_eq!(health.0, 200);
        handle.shutdown();
    }

    /// Whether a new connection is closed at once, not answered or left to
    /// wait. The reset can arrive before `connect` returns.
    async fn refused(addr: SocketAddr) -> bool {
        let Ok(mut stream) = TcpStream::connect(addr).await else {
            return true;
        };
        let mut byte = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte)).await;
        matches!(closed, Ok(Ok(0) | Err(_)))
    }

    #[tokio::test]
    async fn an_address_with_its_share_is_refused_and_others_are_served() {
        let limits = with_shares(|shares| shares.per_client = 1);
        let crowd: IpAddr = "203.0.113.9".parse().unwrap();
        let handle = gateway_of(
            Static(HashMap::new()),
            None,
            0,
            limits,
            vec![crowd, crowd, "203.0.113.10".parse().unwrap()],
        )
        .await;
        let addr = handle.local_addr();

        let _idle = TcpStream::connect(addr).await.expect("connect");
        assert!(refused(addr).await, "the address holds its share");

        let other = get(addr, "/healthz", "127.0.0.1", None, None).await;
        assert_eq!(other.0, 200, "another address is served");
        handle.shutdown();
    }

    /// However full the server is, the health probe of its own machine gets
    /// an answer.
    #[tokio::test]
    async fn a_full_server_answers_its_own_machine() {
        let limits = with_shares(|shares| (shares.serving, shares.waiting, shares.local) = (1, 1, 1));
        let from = (1..=3).map(|last| IpAddr::from([203, 0, 113, last])).collect();
        let handle = gateway_of(Static(HashMap::new()), None, 0, limits, from).await;
        let addr = handle.local_addr();
        let _served = TcpStream::connect(addr).await.expect("connect");
        let _waits = TcpStream::connect(addr).await.expect("connect");
        assert!(refused(addr).await, "past the queue it is refused");

        let health = tokio::time::timeout(Duration::from_secs(5), get(addr, "/healthz", "127.0.0.1", None, None))
            .await
            .expect("answered at once");
        assert_eq!(health.0, 200);
        handle.shutdown();
    }

    #[tokio::test]
    async fn the_health_probe_says_what_is_wrong() {
        let trouble: Arc<Mutex<Option<&'static str>>> = Arc::default();
        let health = Arc::clone(&trouble);
        let handle = serve(
            Config {
                health_path: Some("/healthz".to_owned()),
                health: Some(Arc::new(move || *health.lock().unwrap())),
                ..Config::default()
            },
            Static(HashMap::new()),
            PublicOnly,
        )
        .await
        .expect("gateway binds");
        let addr = handle.local_addr();
        let probe = || get(addr, "/healthz", "127.0.0.1", None, None);
        assert_eq!(probe().await, (200, "ok".to_owned()));
        *trouble.lock().unwrap() = Some("state not saved");
        assert_eq!(probe().await, (503, "state not saved".to_owned()));
        *trouble.lock().unwrap() = None;
        assert_eq!(probe().await.0, 200);
        handle.shutdown();
    }

    /// A body of the largest size, more than the kernel takes for a client
    /// that does not read.
    fn large() -> Static {
        Static(HashMap::from([(
            ("acct".to_owned(), "/public/large".to_owned()),
            vec![7u8; MAX_RESOURCE_BYTES],
        )]))
    }

    async fn ask(addr: SocketAddr, path: &str) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .expect("request");
        stream
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_is_dropped_and_a_slow_one_is_not() {
        let limits = AcceptLimits {
            write_stall: Duration::from_millis(600),
            ..with_shares(|shares| shares.serving = 1)
        };
        let handle = gateway_of(large(), None, 0, limits, Vec::new()).await;
        let addr = handle.local_addr();

        // Takes several times the limit, and never as long as it without a read.
        let started = Instant::now();
        let mut slow = ask(addr, "/acct/public/large").await;
        let mut buffer = vec![0u8; 256 * 1024];
        let mut taken = 0;
        loop {
            match slow.read(&mut buffer).await.expect("a slow reader is not cut off") {
                0 => break,
                read => taken += read,
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        assert!(taken > MAX_RESOURCE_BYTES, "the whole answer");
        assert!(started.elapsed() > 2 * limits.write_stall, "slow enough to tell");

        // Holds the only place until it is dropped.
        let mut stuck = ask(addr, "/acct/public/large").await;
        let health = tokio::time::timeout(Duration::from_secs(10), get(addr, "/healthz", "127.0.0.1", None, None))
            .await
            .expect("the stalled client's place is free again");
        assert_eq!(health.0, 200);
        let mut rest = Vec::new();
        let _ = stuck.read_to_end(&mut rest).await;
        assert!(rest.len() < MAX_RESOURCE_BYTES, "it was cut off");
        handle.shutdown();
    }

    /// Answers after `0`, as a long poll does.
    struct Late(Duration);

    impl Backend for Late {
        async fn fetch(&self, _: &Caller, _: &str, _: &str) -> Result<Resource, GatewayError> {
            tokio::time::sleep(self.0).await;
            Ok(Resource {
                content_type: "text/plain".to_owned(),
                body: Bytes::from_static(b"late"),
            })
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_long_in_coming_is_not_a_stall() {
        let limits = AcceptLimits {
            write_stall: Duration::from_millis(100),
            ..quick_limits()
        };
        let handle = gateway_of(Late(6 * limits.write_stall), None, 0, limits, Vec::new()).await;
        let late = get(handle.local_addr(), "/acct/public/x", "127.0.0.1", None, None).await;
        assert_eq!(late, (200, "late".to_owned()));
        handle.shutdown();
    }

    /// The peer backend's body collection under a held limit.
    struct Held(Arc<Semaphore>);

    impl Backend for Held {
        async fn fetch(&self, _: &Caller, _: &str, _: &str) -> Result<Resource, GatewayError> {
            let chunks = (0..MAX_RESOURCE_BYTES / 65536).map(|_| Ok::<_, std::io::Error>([7u8; 65536]));
            let body = capped_body(futures_util::stream::iter(chunks), Some(&self.0)).await?;
            Ok(Resource {
                content_type: "text/plain".to_owned(),
                body,
            })
        }
    }

    /// An answer counts until its reader has taken it, not until it is
    /// handed to the connection: over TLS, as the edge serves, and without.
    #[tokio::test]
    async fn answers_past_the_held_limit_are_busy_until_one_is_sent() {
        let dir = std::env::temp_dir().join(format!("idfon-gw-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("client builds");

        for (scheme, tls) in [("http", None), ("https", Some(TlsConfig { cert, key }))] {
            let held = Arc::new(Semaphore::new(MAX_RESOURCE_BYTES + 65536));
            let handle = gateway_of(Held(Arc::clone(&held)), tls, 0, quick_limits(), Vec::new()).await;
            let url = format!("{scheme}://{}/acct/public/x", handle.local_addr());
            let ask = || async { client.get(&url).send().await.expect("answered") };

            let first = ask().await;
            assert_eq!(first.status(), 200);
            let second = ask().await;
            assert_eq!(second.status(), 503, "{scheme}: the first is still being sent");
            assert_eq!(second.headers()[header::RETRY_AFTER], "5");
            assert_eq!(held.available_permits(), 65536, "a refused answer holds nothing");

            assert_eq!(first.bytes().await.expect("the answer").len(), MAX_RESOURCE_BYTES);
            let third = ask().await;
            assert_eq!(third.status(), 200, "{scheme}: served once the first was sent");
            assert_eq!(third.bytes().await.expect("the answer").len(), MAX_RESOURCE_BYTES);
            handle.shutdown();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stopped_reports_the_end_of_the_accept_loop() {
        let mut handle = gateway_with(None, 0, quick_limits()).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), handle.stopped())
                .await
                .is_err(),
            "a running gateway is not stopped"
        );
        handle.task.abort();
        let error = tokio::time::timeout(Duration::from_secs(5), handle.stopped())
            .await
            .expect("stopped resolves once the loop is gone");
        assert!(error.to_string().contains("accept loop ended"));
    }

    /// Any request line and headers (crates/idfon-stress): they name one of
    /// our hosts and a target, or nothing.
    #[test]
    fn any_request_target() {
        let samples = [
            "acct.localhost:8080",
            "acct.example.net",
            "[::1]:8080",
            "http://acct.localhost:8080",
            "/acct/public/a%2e/b.html?token=v1.2.3&x=1",
            "a=b; idfon=v1.9.61.2f.00",
            "Bearer v1.9.61.2f.00",
        ];
        idfon_stress::text("request targets", &samples, |text| {
            if let Ok(value) = HeaderValue::from_str(text) {
                let mut headers = HeaderMap::new();
                for name in [header::HOST, header::ORIGIN, header::COOKIE, header::AUTHORIZATION] {
                    headers.insert(name, value.clone());
                }
                for strict in [None, Some((8080, "http"))] {
                    let allowed = hosts_allowed(&headers, Some("example.net"), strict);
                    assert!(!allowed || text.contains("local") || text.contains("example.net") || text.contains("1"));
                }
                bearer(&headers);
                cookie_value(&headers, "idfon");
                target(&Uri::from_static("/x"), &headers, Some("example.net"));
            }
            if let Ok(uri) = text.parse::<Uri>() {
                query_token(&uri);
                effective_port(&uri);
                if let Some((account, path)) = target(&uri, &HeaderMap::new(), None) {
                    assert!(!account.is_empty() && path.starts_with('/'));
                }
            }
        });
    }

    /// Any path under a page's scope, and any page token
    /// (crates/idfon-stress): neither leaves the directory it was issued for.
    #[test]
    fn any_page_scope() {
        let paths = [
            "/public/site/a.html",
            "/public/site/%2e%2e/b",
            "/public/%252e%252e/x/",
            "/",
        ];
        let scope = ResourceScope {
            account: "acct".into(),
            path_prefix: "/public/site/".into(),
        };
        idfon_stress::text("page scopes", &paths, |path| {
            if scope.allows("acct", path) {
                let mut decoded = path.to_owned();
                for _ in 0..8 {
                    decoded = percent_decode_path_segment(&decoded);
                }
                assert!(decoded.starts_with("/public/site/"));
                assert!(!decoded.split('/').any(|part| part == ".."), "{decoded}");
            }
            if let Some(scope) = resource_scope_path(path) {
                assert!(path.starts_with(&scope) && scope.ends_with('/'));
            }
        });
        let token = issue_scoped_token("secret", "acct", "/public/site/", u64::MAX).unwrap();
        let signed = token.split('.').skip(2).collect::<Vec<_>>();
        assert!(verify_scoped_token("secret", &token).is_some());
        idfon_stress::text("page tokens", &[&token], |text| {
            if let Some(scope) = verify_scoped_token("secret", text) {
                assert_eq!(
                    (scope.account.as_str(), scope.path_prefix.as_str()),
                    ("acct", "/public/site/")
                );
                // The time may be written another way ("09"), nothing else.
                assert_eq!(text.split('.').skip(2).collect::<Vec<_>>(), signed);
                let time = text.split('.').nth(1).and_then(|time| time.parse::<u64>().ok());
                assert_eq!(time, Some(u64::MAX));
            }
        });
    }
}
