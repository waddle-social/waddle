//! Well-known endpoints for service discovery
//!
//! Implements:
//! - /.well-known/host-meta (XEP-0156) - XMPP connection discovery
//! - /.well-known/host-meta.json - JSON variant

use axum::extract::{Extension, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use std::sync::Arc;

use super::auth::AuthState;
use crate::server::tenant_routing::ResolvedTenant;

const XMPP_ALT_CONNECTIONS_WEBSOCKET_REL: &str = "urn:xmpp:alt-connections:websocket";

/// Create the well-known router
pub fn router(auth_state: Arc<AuthState>) -> Router {
    Router::new()
        .route("/.well-known/host-meta", get(host_meta_xml_handler))
        .route("/.well-known/host-meta.json", get(host_meta_json_handler))
        .with_state(auth_state)
}

/// GET /.well-known/host-meta
///
/// Returns XRD document for XMPP service discovery (XEP-0156).
/// Used by XMPP clients to discover WebSocket/BOSH endpoints.
async fn host_meta_xml_handler(
    State(state): State<Arc<AuthState>>,
    resolved: Option<Extension<ResolvedTenant>>,
) -> Response {
    // A multi-tenant request no tenant was resolved for is refused rather
    // than answered with the default tenant's endpoint.
    let tenant = match state.tenant_or_fallback(resolved) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let xml = host_meta_xml(&tenant.public_ws_url);

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/xrd+xml; charset=utf-8"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        xml,
    )
        .into_response()
}

fn host_meta_xml(websocket_url: &url::Url) -> String {
    const XRD_NS: &str = "http://docs.oasis-open.org/ns/xri/xrd-1.0";
    let mut xrd = xmpp_parsers::minidom::Element::builder("XRD", XRD_NS);
    if websocket_url.scheme() == "wss" {
        xrd = xrd.append(
            xmpp_parsers::minidom::Element::builder("Link", XRD_NS)
                .attr(
                    xmpp_parsers::minidom::rxml::xml_ncname!("rel").to_owned(),
                    XMPP_ALT_CONNECTIONS_WEBSOCKET_REL,
                )
                .attr(
                    xmpp_parsers::minidom::rxml::xml_ncname!("href").to_owned(),
                    websocket_url.as_str(),
                )
                .build(),
        );
    }
    crate::server::routes::websocket::element_to_xml(xrd.build())
}

/// GET /.well-known/host-meta.json
///
/// Returns JSON variant of host-meta for XMPP service discovery.
async fn host_meta_json_handler(
    State(state): State<Arc<AuthState>>,
    resolved: Option<Extension<ResolvedTenant>>,
) -> Response {
    // A multi-tenant request no tenant was resolved for is refused rather
    // than answered with the default tenant's endpoint.
    let tenant = match state.tenant_or_fallback(resolved) {
        Ok(tenant) => tenant,
        Err(error) => return error.into_response(),
    };
    let json = host_meta_json(&tenant.public_ws_url);

    (
        StatusCode::OK,
        [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        axum::Json(json),
    )
        .into_response()
}

fn host_meta_json(websocket_url: &url::Url) -> serde_json::Value {
    let links = (websocket_url.scheme() == "wss")
        .then(|| {
            serde_json::json!({
                "rel": XMPP_ALT_CONNECTIONS_WEBSOCKET_REL,
                "href": websocket_url.as_str()
            })
        })
        .into_iter()
        .collect::<Vec<_>>();
    serde_json::json!({ "links": links })
}

#[cfg(test)]
mod xep0156_host_meta_tests {
    use super::{host_meta_json, host_meta_xml, XMPP_ALT_CONNECTIONS_WEBSOCKET_REL};
    use std::str::FromStr;

    #[test]
    fn xep0156_consistency_uses_single_rel_identifier_constant() {
        assert_eq!(
            XMPP_ALT_CONNECTIONS_WEBSOCKET_REL,
            "urn:xmpp:alt-connections:websocket"
        );
    }

    #[test]
    fn host_meta_serialization_escapes_url_attributes() {
        let url =
            url::Url::parse("wss://xmpp.example.com/ws?one=1&two=2").expect("test WebSocket URL");
        let xml = host_meta_xml(&url);
        let xrd = xmpp_parsers::minidom::Element::from_str(&xml).expect("valid XRD XML");
        let link = xrd
            .get_child("Link", "http://docs.oasis-open.org/ns/xri/xrd-1.0")
            .expect("Link child");
        assert_eq!(link.attr("href"), Some(url.as_str()));
        assert!(xml.contains("&amp;"));
    }

    #[test]
    fn xep0156_never_advertises_a_plaintext_websocket_url() {
        let url = url::Url::parse("ws://xmpp.example.com/ws").expect("test WebSocket URL");
        let xml = host_meta_xml(&url);
        let xrd = xmpp_parsers::minidom::Element::from_str(&xml).expect("valid XRD XML");
        assert!(xrd
            .get_child("Link", "http://docs.oasis-open.org/ns/xri/xrd-1.0")
            .is_none());
        assert_eq!(host_meta_json(&url)["links"], serde_json::json!([]));
    }

    #[test]
    fn xep0156_advertises_the_exact_secure_websocket_url() {
        let url = url::Url::parse("wss://xmpp.waddle.social/ws").expect("production WebSocket URL");
        let xml = host_meta_xml(&url);
        let xrd = xmpp_parsers::minidom::Element::from_str(&xml).expect("valid XRD XML");
        let link = xrd
            .get_child("Link", "http://docs.oasis-open.org/ns/xri/xrd-1.0")
            .expect("secure Link child");
        assert_eq!(link.attr("href"), Some(url.as_str()));
        assert_eq!(host_meta_json(&url)["links"][0]["href"], url.as_str());
    }
}
