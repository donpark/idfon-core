//! End-to-end proof of the H3 backend: a peer hosts an axum router, and the
//! gateway's default backend fetches a resource from it over `idfon/http3/1`.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use axum::{http::header, routing::get, Router};
use idfon_core::transport::{IrohTransport, TransportError};
use idfon_gateway::{AccountResolver, Backend, Caller, GatewayError, IrohBackend};
use idfon_h3::serve_router;
use idfon_protocol::MessageAck;
use iroh::EndpointAddr;

/// Maps the single test account to a known peer; everything else is unknown.
struct OnePeer(EndpointAddr);

impl AccountResolver for OnePeer {
    fn resolve(&self, account: &str) -> Option<EndpointAddr> {
        (account == "acct").then(|| self.0.clone())
    }
}

#[tokio::test]
async fn fetches_a_resource_from_a_peer_over_h3() {
    // Direct on loopback: tests never use a public relay.
    idfon_core::relay::set_parameter_override(idfon_core::relay::RelayConfig::disabled());
    let server = Arc::new(
        IrohTransport::builder()
            .secret_key([11; 32])
            .bind()
            .await
            .expect("server binds"),
    );
    let transport = IrohTransport::builder()
        .secret_key([12; 32])
        .bind()
        .await
        .expect("client binds");
    let _ = tokio::time::timeout(Duration::from_secs(5), idfon_core::relay::dialable(server.endpoint())).await;

    let app = Router::new().route(
        "/readme",
        get(|| async { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], "hello over h3") }),
    );
    let _h3 = serve_router(&server, app);

    // Inbound H3 connections are dispatched by the transport's accept loop.
    let accept_transport = Arc::clone(&server);
    let accept = tokio::spawn(async move {
        let _ = accept_transport
            .serve(|_| async {
                Err::<MessageAck, TransportError>(TransportError::Failed(
                    "message path unused in h3 backend test".into(),
                ))
            })
            .await;
    });

    // Loopback, not the LAN address: a firewall drops that for a new test binary.
    let port = server.endpoint().bound_sockets()[0].port();
    let peer = EndpointAddr::new(server.endpoint().id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
    let backend = IrohBackend::new(&transport, OnePeer(peer.clone())).expect("backend builds");

    let resource = backend
        .fetch(&Caller::anonymous(), "acct", "/readme")
        .await
        .expect("fetches");
    assert_eq!(resource.content_type, "text/plain; charset=utf-8");
    assert_eq!(resource.body, b"hello over h3"[..]);

    // Two of these answers are more than it may hold at once.
    let limited = IrohBackend::new(&transport, OnePeer(peer))
        .expect("backend builds")
        .with_held_limit(20);
    let caller = Caller::anonymous();
    let first = limited.fetch(&caller, "acct", "/readme").await.expect("fetches");
    assert!(matches!(
        limited.fetch(&caller, "acct", "/readme").await,
        Err(GatewayError::Busy)
    ));
    drop(first);
    assert!(limited.fetch(&caller, "acct", "/readme").await.is_ok());

    // Unknown accounts never reach the peer.
    assert!(matches!(
        backend.fetch(&Caller::anonymous(), "nope", "/readme").await,
        Err(GatewayError::UnknownAccount(_))
    ));

    accept.abort();
    drop(_h3);
    server.endpoint().close().await;
    transport.endpoint().close().await;
}
