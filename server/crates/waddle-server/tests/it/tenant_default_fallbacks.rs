//! A multi-tenant server never serves an upgrade, a stream or a request as
//! its default tenant for want of a tenant of its own.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::server::tenant_routing::resolve_tenant_host;
use waddle_server::test_support::{router, websocket_state_with_tenants};

fn tenant(tenant_id: &str, host: &str) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins: vec![format!("admin@{tenant_id}")],
        placement_mode: None,
        hostnames: vec![host.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: TenantFederationSpec::default(),
        rooms: None,
        ..Default::default()
    }
}

/// The status line of the answer to a WebSocket upgrade for `host`.
async fn upgrade_status(app: axum::Router, host: &str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener address");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: xmpp\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write upgrade");
    let mut buffer = vec![0u8; 512];
    let read = stream.read(&mut buffer).await.expect("read status");
    task.abort();
    String::from_utf8_lossy(&buffer[..read])
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn an_upgrade_no_tenant_was_resolved_for_is_refused_not_served_as_the_default() {
    let state = websocket_state_with_tenants(&[
        tenant("example.com", "example.com"),
        tenant("rawkode.chat", "waddle.rawkode.chat"),
    ])
    .await;
    // The router without the strict `Host` routing production mounts it
    // under: the upgrade carries no resolved tenant.
    let unrouted = router(Arc::clone(&state));
    assert!(
        upgrade_status(unrouted, "waddle.rawkode.chat")
            .await
            .contains("421"),
        "an unresolved upgrade must be refused with 421"
    );

    let resolver = Arc::clone(&state.deps.app_state.tenant_resolver);
    let routed = router(state).layer(axum::middleware::from_fn_with_state(
        Arc::clone(&resolver),
        resolve_tenant_host,
    ));
    assert!(
        upgrade_status(routed, "unknown.example")
            .await
            .contains("421"),
        "an upgrade at no tenant's host must be refused with 421"
    );
}
