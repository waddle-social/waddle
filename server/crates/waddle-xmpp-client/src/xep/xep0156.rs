//! XEP-0156: Discovering Alternative XMPP Connection Methods (client side).
//!
//! Turns what a person types on a sign-in screen into the origin of their
//! Waddle server. A tenant's XMPP domain (`rawkode.chat`) is often served
//! from another host (`waddle.rawkode.chat`), so the domain's host-meta
//! names the WebSocket endpoint and the server's HTTP API lives at that
//! endpoint's origin.
//!
//! The module is sans-IO: [`HomeServerLookup::parse`] validates the input
//! and names the two host-meta documents to fetch, and
//! [`HomeServerLookup::resolve`] picks the server from whatever the platform
//! fetched. Every client shares the same rules; only the HTTP GETs are
//! platform code.
//!
//! Accepted input: a domain (`rawkode.chat`, `localhost:8443`), an address
//! (`alice@rawkode.chat`, any JID) or a URL (`https://waddle.rawkode.chat`).
//! Cleartext `http` is accepted for loopback hosts only.

use std::str::FromStr;

use jid::Jid;
use minidom::Element;
use serde::Deserialize;
use url::{Host, Url};

/// XRD namespace of the `/.well-known/host-meta` document (RFC 6415).
pub const NS_XRD: &str = "http://docs.oasis-open.org/ns/xri/xrd-1.0";

/// Link relation of an RFC 7395 WebSocket endpoint (XEP-0156 §3).
pub const ALT_CONNECTIONS_WEBSOCKET_REL: &str = "urn:xmpp:alt-connections:websocket";

/// Path of the XRD host-meta document.
pub const HOST_META_XRD_PATH: &str = "/.well-known/host-meta";

/// Path of the JSON (JRD) host-meta document.
pub const HOST_META_JSON_PATH: &str = "/.well-known/host-meta.json";

/// Why typed sign-in input names no server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HomeServerInputError {
    /// Nothing was typed.
    #[error("enter a domain, address or server URL")]
    Empty,
    /// The input is not a domain, JID or http(s) URL.
    #[error("not a domain, address or server URL")]
    Invalid,
    /// `http` was typed for a host that is not loopback.
    #[error("only https servers are supported")]
    InsecureScheme,
}

/// Where [`HomeServerLookup::resolve`] found the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HomeServerSource {
    /// A WebSocket link in `/.well-known/host-meta.json`.
    HostMetaJson,
    /// A WebSocket link in `/.well-known/host-meta`.
    HostMetaXrd,
    /// No usable host-meta: the typed domain itself.
    Domain,
}

/// The server a lookup settled on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHomeServer {
    /// Origin of the server's HTTP API (`https://host[:port]`).
    pub origin: Url,
    /// The advertised WebSocket endpoint, when host-meta named one.
    pub websocket_url: Option<Url>,
    /// Which document (if any) named the server.
    pub source: HomeServerSource,
}

impl DiscoveredHomeServer {
    /// [`Self::origin`] serialized without a trailing slash, the form the
    /// HTTP API base is stored and compared in.
    #[must_use]
    pub fn origin_string(&self) -> String {
        self.origin.origin().ascii_serialization()
    }
}

/// A validated sign-in input, ready for host-meta discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeServerLookup {
    domain: String,
    origin: Url,
}

impl HomeServerLookup {
    /// Validate a domain, JID or URL typed on a sign-in screen.
    ///
    /// # Errors
    ///
    /// [`HomeServerInputError`] when the input names no usable server.
    pub fn parse(input: &str) -> Result<Self, HomeServerInputError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(HomeServerInputError::Empty);
        }
        if trimmed.contains("://") {
            return Self::from_url(Url::parse(trimmed).map_err(|_| HomeServerInputError::Invalid)?);
        }
        if trimmed.contains('@') {
            let jid = Jid::new(trimmed).map_err(|_| HomeServerInputError::Invalid)?;
            let url = Url::parse(&format!("https://{}", jid.domain()))
                .map_err(|_| HomeServerInputError::Invalid)?;
            return Self::from_url(url);
        }
        let url =
            Url::parse(&format!("https://{trimmed}")).map_err(|_| HomeServerInputError::Invalid)?;
        Self::from_url(url)
    }

    fn from_url(url: Url) -> Result<Self, HomeServerInputError> {
        let host = url.host().ok_or(HomeServerInputError::Invalid)?;
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(&host) => {}
            "http" => return Err(HomeServerInputError::InsecureScheme),
            _ => return Err(HomeServerInputError::Invalid),
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(HomeServerInputError::Invalid);
        }
        let domain = host.to_string();
        let origin = Url::parse(&url.origin().ascii_serialization())
            .map_err(|_| HomeServerInputError::Invalid)?;
        Ok(Self { domain, origin })
    }

    /// The domain whose host-meta is consulted (`rawkode.chat` for
    /// `alice@rawkode.chat`).
    #[must_use]
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// URL of the JSON host-meta document to GET.
    #[must_use]
    pub fn host_meta_json_url(&self) -> Url {
        let mut url = self.origin.clone();
        url.set_path(HOST_META_JSON_PATH);
        url
    }

    /// URL of the XRD host-meta document to GET.
    #[must_use]
    pub fn host_meta_xrd_url(&self) -> Url {
        let mut url = self.origin.clone();
        url.set_path(HOST_META_XRD_PATH);
        url
    }

    /// Pick the server from the fetched host-meta bodies.
    ///
    /// Pass the body of each document that answered with a success status,
    /// `None` otherwise. The JSON document wins over the XRD one; the first
    /// secure (`wss`) WebSocket link in it names the server, whose HTTP API
    /// is served from the same host and port. Without such a link the typed
    /// domain itself is the server.
    #[must_use]
    pub fn resolve(
        &self,
        host_meta_json: Option<&str>,
        host_meta_xrd: Option<&str>,
    ) -> DiscoveredHomeServer {
        let advertised = host_meta_json
            .and_then(websocket_link_from_json)
            .map(|url| (url, HomeServerSource::HostMetaJson))
            .or_else(|| {
                host_meta_xrd
                    .and_then(websocket_link_from_xrd)
                    .map(|url| (url, HomeServerSource::HostMetaXrd))
            })
            .and_then(|(websocket_url, source)| {
                let origin = websocket_origin(&websocket_url)?;
                Some(DiscoveredHomeServer {
                    origin,
                    websocket_url: Some(websocket_url),
                    source,
                })
            });
        advertised.unwrap_or_else(|| DiscoveredHomeServer {
            origin: self.origin.clone(),
            websocket_url: None,
            source: HomeServerSource::Domain,
        })
    }
}

fn is_loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// A secure WebSocket URL, or `None` for any other scheme: host-meta is
/// fetched over https, so a cleartext endpoint is never followed.
fn secure_websocket_url(href: &str) -> Option<Url> {
    let url = Url::parse(href).ok()?;
    (url.scheme() == "wss" && url.host().is_some()).then_some(url)
}

/// `https://host[:port]` of a `wss://host[:port]/…` endpoint.
fn websocket_origin(websocket_url: &Url) -> Option<Url> {
    let mut origin = websocket_url.clone();
    origin.set_scheme("https").ok()?;
    Url::parse(&origin.origin().ascii_serialization()).ok()
}

#[derive(Deserialize)]
struct HostMetaJson {
    #[serde(default)]
    links: Vec<HostMetaJsonLink>,
}

#[derive(Deserialize)]
struct HostMetaJsonLink {
    #[serde(default)]
    rel: Option<String>,
    #[serde(default)]
    href: Option<String>,
}

/// The first secure WebSocket link of a JSON host-meta document.
#[must_use]
pub fn websocket_link_from_json(body: &str) -> Option<Url> {
    let document: HostMetaJson = serde_json::from_str(body).ok()?;
    document
        .links
        .iter()
        .filter(|link| link.rel.as_deref() == Some(ALT_CONNECTIONS_WEBSOCKET_REL))
        .find_map(|link| link.href.as_deref().and_then(secure_websocket_url))
}

/// The first secure WebSocket link of an XRD host-meta document.
#[must_use]
pub fn websocket_link_from_xrd(body: &str) -> Option<Url> {
    let xrd = Element::from_str(body.trim()).ok()?;
    if !xrd.is("XRD", NS_XRD) {
        return None;
    }
    xrd.children()
        .filter(|link| link.is("Link", NS_XRD))
        .filter(|link| link.attr("rel") == Some(ALT_CONNECTIONS_WEBSOCKET_REL))
        .find_map(|link| link.attr("href").and_then(secure_websocket_url))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(input: &str) -> HomeServerLookup {
        HomeServerLookup::parse(input).expect("valid sign-in input")
    }

    fn json_links(href: &str) -> String {
        serde_json::json!({
            "links": [{ "rel": ALT_CONNECTIONS_WEBSOCKET_REL, "href": href }]
        })
        .to_string()
    }

    fn xrd_links(href: &str) -> String {
        let xrd = Element::builder("XRD", NS_XRD)
            .append(
                Element::builder("Link", NS_XRD)
                    .attr(
                        minidom::rxml::xml_ncname!("rel").to_owned(),
                        ALT_CONNECTIONS_WEBSOCKET_REL,
                    )
                    .attr(minidom::rxml::xml_ncname!("href").to_owned(), href)
                    .build(),
            )
            .build();
        String::from(&xrd)
    }

    #[test]
    fn a_bare_domain_is_looked_up_over_https() {
        let lookup = lookup(" rawkode.chat ");
        assert_eq!(lookup.domain(), "rawkode.chat");
        assert_eq!(
            lookup.host_meta_json_url().as_str(),
            "https://rawkode.chat/.well-known/host-meta.json"
        );
        assert_eq!(
            lookup.host_meta_xrd_url().as_str(),
            "https://rawkode.chat/.well-known/host-meta"
        );
    }

    #[test]
    fn an_address_is_looked_up_on_its_domain() {
        for input in ["alice@rawkode.chat", "alice@rawkode.chat/phone"] {
            let lookup = lookup(input);
            assert_eq!(lookup.domain(), "rawkode.chat");
            assert_eq!(
                lookup.host_meta_json_url().as_str(),
                "https://rawkode.chat/.well-known/host-meta.json"
            );
        }
    }

    #[test]
    fn a_url_keeps_its_port_and_drops_its_path() {
        let lookup = lookup("https://Waddle.Example:8443/some/path?q=1#frag");
        assert_eq!(lookup.domain(), "waddle.example");
        assert_eq!(
            lookup.host_meta_json_url().as_str(),
            "https://waddle.example:8443/.well-known/host-meta.json"
        );
        assert_eq!(
            lookup.resolve(None, None).origin_string(),
            "https://waddle.example:8443"
        );
    }

    #[test]
    fn cleartext_is_accepted_for_loopback_only() {
        for input in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            let lookup = lookup(input);
            assert_eq!(lookup.host_meta_json_url().scheme(), "http");
        }
        assert_eq!(
            HomeServerLookup::parse("http://waddle.example"),
            Err(HomeServerInputError::InsecureScheme)
        );
    }

    #[test]
    fn unusable_input_is_rejected() {
        assert_eq!(
            HomeServerLookup::parse("   "),
            Err(HomeServerInputError::Empty)
        );
        for input in [
            "wss://waddle.example/ws",
            "ftp://waddle.example",
            "https://user:pass@waddle.example",
            "@rawkode.chat",
            "alice@",
            "not a domain",
        ] {
            assert_eq!(
                HomeServerLookup::parse(input),
                Err(HomeServerInputError::Invalid),
                "{input}"
            );
        }
    }

    #[test]
    fn json_host_meta_names_the_server_origin() {
        let discovered = lookup("rawkode.chat").resolve(
            Some(&json_links("wss://waddle.rawkode.chat/ws")),
            Some(&xrd_links("wss://other.example/ws")),
        );
        assert_eq!(discovered.origin_string(), "https://waddle.rawkode.chat");
        assert_eq!(
            discovered.websocket_url.as_ref().map(Url::as_str),
            Some("wss://waddle.rawkode.chat/ws")
        );
        assert_eq!(discovered.source, HomeServerSource::HostMetaJson);
    }

    #[test]
    fn xrd_host_meta_is_used_when_json_names_nothing() {
        let discovered = lookup("alice@rawkode.chat").resolve(
            Some("{\"links\":[]}"),
            Some(&xrd_links("wss://waddle.rawkode.chat:8443/ws")),
        );
        assert_eq!(
            discovered.origin_string(),
            "https://waddle.rawkode.chat:8443"
        );
        assert_eq!(discovered.source, HomeServerSource::HostMetaXrd);
    }

    #[test]
    fn xrd_with_a_declaration_and_other_links_is_parsed() {
        let body = "<?xml version='1.0' encoding='utf-8'?>\n\
            <XRD xmlns='http://docs.oasis-open.org/ns/xri/xrd-1.0'>\
            <Link rel='urn:xmpp:alt-connections:xbosh' href='https://bosh.example/http-bind'/>\
            <Link rel='urn:xmpp:alt-connections:websocket' href='wss://xmpp.waddle.social/ws'/>\
            </XRD>";
        assert_eq!(
            websocket_link_from_xrd(body).as_ref().map(Url::as_str),
            Some("wss://xmpp.waddle.social/ws")
        );
    }

    #[test]
    fn cleartext_and_foreign_links_are_ignored() {
        let lookup = lookup("rawkode.chat");
        let body = serde_json::json!({
            "links": [
                { "rel": ALT_CONNECTIONS_WEBSOCKET_REL, "href": "ws://plain.example/ws" },
                { "rel": "urn:xmpp:alt-connections:xbosh", "href": "wss://bosh.example/ws" },
                { "rel": ALT_CONNECTIONS_WEBSOCKET_REL, "href": "wss://waddle.rawkode.chat/ws" }
            ]
        })
        .to_string();
        assert_eq!(
            lookup.resolve(Some(&body), None).origin_string(),
            "https://waddle.rawkode.chat"
        );
        let discovered = lookup.resolve(Some(&json_links("ws://plain.example/ws")), None);
        assert_eq!(discovered.source, HomeServerSource::Domain);
    }

    #[test]
    fn the_domain_itself_is_the_fallback() {
        let lookup = lookup("waddle.example");
        for (json, xrd) in [
            (None, None),
            (Some("<!doctype html><html></html>"), Some("not xml")),
            (Some("{\"links\":\"nope\"}"), Some("<other xmlns='urn:x'/>")),
        ] {
            let discovered = lookup.resolve(json, xrd);
            assert_eq!(discovered.origin_string(), "https://waddle.example");
            assert_eq!(discovered.websocket_url, None);
            assert_eq!(discovered.source, HomeServerSource::Domain);
        }
    }
}
