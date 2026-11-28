//! XEP-0156 home-server discovery for the web sign-in screen.
//!
//! The rules live in `waddle_xmpp_client::xep::xep0156`, shared with the
//! native apps; the page performs the two host-meta GETs with `fetch` and
//! hands the bodies back to [`WaddleHomeServerLookup::resolve`].

use waddle_xmpp_client::{HomeServerInputError, HomeServerLookup, HomeServerSource};
use wasm_bindgen::prelude::{wasm_bindgen, JsValue};

/// A validated sign-in input: a domain, an address (JID) or a server URL.
#[wasm_bindgen]
pub struct WaddleHomeServerLookup {
    inner: HomeServerLookup,
}

#[wasm_bindgen]
impl WaddleHomeServerLookup {
    /// Validate what was typed on the sign-in screen.
    ///
    /// # Errors
    ///
    /// Throws an `Error` whose message is `empty`, `invalid` or
    /// `insecure_scheme` when the input names no usable server.
    #[wasm_bindgen(constructor)]
    pub fn new(input: &str) -> Result<WaddleHomeServerLookup, JsValue> {
        HomeServerLookup::parse(input)
            .map(|inner| Self { inner })
            .map_err(|error| js_sys::Error::new(input_error_code(error)).into())
    }

    /// The domain whose host-meta is consulted.
    #[wasm_bindgen(getter)]
    pub fn domain(&self) -> String {
        self.inner.domain().to_owned()
    }

    /// URL of `/.well-known/host-meta.json` on that domain.
    #[wasm_bindgen(getter, js_name = hostMetaJsonUrl)]
    pub fn host_meta_json_url(&self) -> String {
        self.inner.host_meta_json_url().into()
    }

    /// URL of `/.well-known/host-meta` on that domain.
    #[wasm_bindgen(getter, js_name = hostMetaXrdUrl)]
    pub fn host_meta_xrd_url(&self) -> String {
        self.inner.host_meta_xrd_url().into()
    }

    /// Pick the server from the bodies of the host-meta documents that
    /// answered with a success status (`undefined` for the others).
    pub fn resolve(
        &self,
        host_meta_json: Option<String>,
        host_meta_xrd: Option<String>,
    ) -> WaddleDiscoveredHomeServer {
        let discovered = self
            .inner
            .resolve(host_meta_json.as_deref(), host_meta_xrd.as_deref());
        WaddleDiscoveredHomeServer {
            origin: discovered.origin_string(),
            websocket_url: discovered.websocket_url.map(String::from),
            source: source_code(discovered.source),
        }
    }
}

/// The server a lookup settled on.
#[wasm_bindgen]
pub struct WaddleDiscoveredHomeServer {
    origin: String,
    websocket_url: Option<String>,
    source: &'static str,
}

#[wasm_bindgen]
impl WaddleDiscoveredHomeServer {
    /// Origin of the server's HTTP API, `https://host[:port]` with no
    /// trailing slash.
    #[wasm_bindgen(getter)]
    pub fn origin(&self) -> String {
        self.origin.clone()
    }

    /// The advertised WebSocket endpoint, when host-meta named one.
    #[wasm_bindgen(getter, js_name = websocketUrl)]
    pub fn websocket_url(&self) -> Option<String> {
        self.websocket_url.clone()
    }

    /// `host_meta_json`, `host_meta_xrd` or `domain` (no usable host-meta).
    #[wasm_bindgen(getter)]
    pub fn source(&self) -> String {
        self.source.to_owned()
    }
}

fn input_error_code(error: HomeServerInputError) -> &'static str {
    match error {
        HomeServerInputError::Empty => "empty",
        HomeServerInputError::InsecureScheme => "insecure_scheme",
        _ => "invalid",
    }
}

fn source_code(source: HomeServerSource) -> &'static str {
    match source {
        HomeServerSource::HostMetaJson => "host_meta_json",
        HomeServerSource::HostMetaXrd => "host_meta_xrd",
        _ => "domain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_errors_and_sources_have_stable_codes() {
        assert_eq!(input_error_code(HomeServerInputError::Empty), "empty");
        assert_eq!(input_error_code(HomeServerInputError::Invalid), "invalid");
        assert_eq!(
            input_error_code(HomeServerInputError::InsecureScheme),
            "insecure_scheme"
        );
        assert_eq!(
            source_code(HomeServerSource::HostMetaJson),
            "host_meta_json"
        );
        assert_eq!(source_code(HomeServerSource::HostMetaXrd), "host_meta_xrd");
        assert_eq!(source_code(HomeServerSource::Domain), "domain");
    }

    #[test]
    fn resolves_through_the_shared_rules() {
        let lookup = HomeServerLookup::parse("rawkode.chat").expect("domain");
        let lookup = WaddleHomeServerLookup { inner: lookup };
        assert_eq!(
            lookup.host_meta_json_url(),
            "https://rawkode.chat/.well-known/host-meta.json"
        );
        let discovered = lookup.resolve(
            None,
            Some(
                "<XRD xmlns='http://docs.oasis-open.org/ns/xri/xrd-1.0'>\
                 <Link rel='urn:xmpp:alt-connections:websocket' href='wss://waddle.rawkode.chat/ws'/>\
                 </XRD>"
                    .to_owned(),
            ),
        );
        assert_eq!(discovered.origin(), "https://waddle.rawkode.chat");
        assert_eq!(
            discovered.websocket_url().as_deref(),
            Some("wss://waddle.rawkode.chat/ws")
        );
        assert_eq!(discovered.source(), "host_meta_xrd");
    }
}
