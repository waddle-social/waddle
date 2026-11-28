//! XEP-0156 home-server discovery for the native sign-in screens.
//!
//! The rules live in `waddle_xmpp_client::xep::xep0156`; this facade only
//! carries them across the FFI boundary. The app performs the two host-meta
//! GETs with its own HTTP stack and hands the bodies back to
//! [`WaddleHomeServerLookup::resolve`].

use std::sync::Arc;

use waddle_xmpp_client::{HomeServerInputError, HomeServerLookup, HomeServerSource};

/// Why typed sign-in input names no server.
#[derive(uniffi::Error, thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaddleHomeServerInputError {
    /// Nothing was typed.
    #[error("enter a domain, address or server URL")]
    Empty,
    /// Not a domain, address (JID) or http(s) URL.
    #[error("not a domain, address or server URL")]
    Invalid,
    /// `http` for a host that is not loopback.
    #[error("only https servers are supported")]
    InsecureScheme,
}

impl From<HomeServerInputError> for WaddleHomeServerInputError {
    fn from(error: HomeServerInputError) -> Self {
        match error {
            HomeServerInputError::Empty => Self::Empty,
            HomeServerInputError::InsecureScheme => Self::InsecureScheme,
            _ => Self::Invalid,
        }
    }
}

/// Which document named the server.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaddleHomeServerSource {
    /// `/.well-known/host-meta.json`.
    HostMetaJson,
    /// `/.well-known/host-meta` (XRD).
    HostMetaXrd,
    /// No usable host-meta: the typed domain itself.
    Domain,
}

impl From<HomeServerSource> for WaddleHomeServerSource {
    fn from(source: HomeServerSource) -> Self {
        match source {
            HomeServerSource::HostMetaJson => Self::HostMetaJson,
            HomeServerSource::HostMetaXrd => Self::HostMetaXrd,
            _ => Self::Domain,
        }
    }
}

/// The server a lookup settled on.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct WaddleDiscoveredHomeServer {
    /// Origin of the server's HTTP API, `https://host[:port]` with no
    /// trailing slash.
    pub origin: String,
    /// The advertised WebSocket endpoint, when host-meta named one.
    pub websocket_url: Option<String>,
    pub source: WaddleHomeServerSource,
}

/// A validated sign-in input: a domain, an address (JID) or a server URL.
#[derive(uniffi::Object, Debug)]
pub struct WaddleHomeServerLookup {
    inner: HomeServerLookup,
}

#[uniffi::export]
impl WaddleHomeServerLookup {
    /// Validate what was typed on the sign-in screen.
    ///
    /// # Errors
    ///
    /// [`WaddleHomeServerInputError`] when the input names no usable server.
    #[uniffi::constructor]
    pub fn new(input: String) -> Result<Arc<Self>, WaddleHomeServerInputError> {
        let inner = HomeServerLookup::parse(&input)?;
        Ok(Arc::new(Self { inner }))
    }

    /// The domain whose host-meta is consulted.
    pub fn domain(&self) -> String {
        self.inner.domain().to_owned()
    }

    /// URL of `/.well-known/host-meta.json` on that domain.
    pub fn host_meta_json_url(&self) -> String {
        self.inner.host_meta_json_url().into()
    }

    /// URL of `/.well-known/host-meta` on that domain.
    pub fn host_meta_xrd_url(&self) -> String {
        self.inner.host_meta_xrd_url().into()
    }

    /// Pick the server from the bodies of the host-meta documents that
    /// answered with a success status (`None` for the others).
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
            source: discovered.source.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_a_tenant_domain_through_json_host_meta() {
        let lookup = WaddleHomeServerLookup::new("alice@rawkode.chat".into()).expect("address");
        assert_eq!(lookup.domain(), "rawkode.chat");
        assert_eq!(
            lookup.host_meta_json_url(),
            "https://rawkode.chat/.well-known/host-meta.json"
        );
        assert_eq!(
            lookup.host_meta_xrd_url(),
            "https://rawkode.chat/.well-known/host-meta"
        );
        let discovered = lookup.resolve(
            Some(
                r#"{"links":[{"rel":"urn:xmpp:alt-connections:websocket","href":"wss://waddle.rawkode.chat/ws"}]}"#
                    .into(),
            ),
            None,
        );
        assert_eq!(
            discovered,
            WaddleDiscoveredHomeServer {
                origin: "https://waddle.rawkode.chat".into(),
                websocket_url: Some("wss://waddle.rawkode.chat/ws".into()),
                source: WaddleHomeServerSource::HostMetaJson,
            }
        );
    }

    #[test]
    fn falls_back_to_the_domain_and_maps_input_errors() {
        let lookup = WaddleHomeServerLookup::new("waddle.example".into()).expect("domain");
        let discovered = lookup.resolve(None, None);
        assert_eq!(discovered.origin, "https://waddle.example");
        assert_eq!(discovered.source, WaddleHomeServerSource::Domain);

        assert_eq!(
            WaddleHomeServerLookup::new(" ".into()).unwrap_err(),
            WaddleHomeServerInputError::Empty
        );
        assert_eq!(
            WaddleHomeServerLookup::new("http://waddle.example".into()).unwrap_err(),
            WaddleHomeServerInputError::InsecureScheme
        );
        assert_eq!(
            WaddleHomeServerLookup::new("ftp://waddle.example".into()).unwrap_err(),
            WaddleHomeServerInputError::Invalid
        );
    }
}
