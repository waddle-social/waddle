//! `urn:waddle:call-token:0`: a party of a live 1:1 call asks its own server
//! for a fresh LiveKit join token (#3721).
//!
//! A 1:1 token is minted only when the server forwards Jingle
//! `session-initiate` or `session-accept` (XEP-0166 §6.2, §6.3); no other
//! Jingle action carries a credential. When a client leaves LiveKit without
//! ending the session, as a page reload does, the server revokes the tokens it
//! issued to that identity, so the client can no longer rejoin with the one it
//! cached. This request gets it a replacement without renegotiating with the
//! peer.
//!
//! ```xml
//! <iq type='set' to='example.com' id='r1'>
//!   <refresh xmlns='urn:waddle:call-token:0' sid='c0123' peer='bob@example.com/web'/>
//! </iq>
//! ```
//!
//! The result carries the issued `urn:waddle:transports:livekit:0` transport,
//! the same element the server puts in a forwarded `session-accept`.

use jid::FullJid;
use minidom::rxml::xml_ncname;
use minidom::Element;
use thiserror::Error;
use xmpp_parsers::jingle::SessionId;

/// Namespace of the call token refresh request.
pub const NS_WADDLE_CALL_TOKEN: &str = "urn:waddle:call-token:0";

/// Element name of the request payload.
const REFRESH: &str = "refresh";

/// A request for a fresh join token for the 1:1 Jingle session `sid` with
/// `peer`, sent by one of its two parties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTokenRefresh {
    /// The Jingle session the token is for.
    pub sid: SessionId,
    /// The other party of the session, as the full JID it negotiated with.
    pub peer: FullJid,
}

/// Why an element is not a [`CallTokenRefresh`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CallTokenRefreshParseError {
    /// The element is not `<refresh xmlns='urn:waddle:call-token:0'/>`.
    #[error("not a call token refresh request")]
    NotRefresh,
    /// The `sid` attribute is missing or empty.
    #[error("call token refresh needs a sid")]
    MissingSid,
    /// The `peer` attribute is missing or not a full JID.
    #[error("call token refresh needs the peer's full JID")]
    InvalidPeer,
}

impl CallTokenRefresh {
    /// Whether `element` is a call token refresh request, well formed or not.
    #[must_use]
    pub fn is_refresh(element: &Element) -> bool {
        element.is(REFRESH, NS_WADDLE_CALL_TOKEN)
    }
}

impl TryFrom<&Element> for CallTokenRefresh {
    type Error = CallTokenRefreshParseError;

    fn try_from(element: &Element) -> Result<Self, Self::Error> {
        if !Self::is_refresh(element) {
            return Err(CallTokenRefreshParseError::NotRefresh);
        }
        let sid = element
            .attr("sid")
            .filter(|sid| !sid.is_empty())
            .ok_or(CallTokenRefreshParseError::MissingSid)?;
        let peer = element
            .attr("peer")
            .and_then(|peer| peer.parse::<FullJid>().ok())
            .ok_or(CallTokenRefreshParseError::InvalidPeer)?;
        Ok(Self {
            sid: SessionId(sid.to_owned()),
            peer,
        })
    }
}

impl From<&CallTokenRefresh> for Element {
    fn from(request: &CallTokenRefresh) -> Self {
        Element::builder(REFRESH, NS_WADDLE_CALL_TOKEN)
            .attr(xml_ncname!("sid").to_owned(), request.sid.0.as_str())
            .attr(xml_ncname!("peer").to_owned(), request.peer.as_str())
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> CallTokenRefresh {
        CallTokenRefresh {
            sid: SessionId("c0123".to_owned()),
            peer: "bob@example.com/web".parse().expect("full jid"),
        }
    }

    #[test]
    fn a_request_reads_back_as_written() {
        let element = Element::from(&request());
        assert_eq!(
            String::from(&element),
            "<refresh xmlns='urn:waddle:call-token:0' peer='bob@example.com/web' sid='c0123'/>"
        );
        assert_eq!(CallTokenRefresh::try_from(&element), Ok(request()));
    }

    #[test]
    fn a_bare_peer_is_refused() {
        let element: Element =
            "<refresh xmlns='urn:waddle:call-token:0' sid='c0123' peer='bob@example.com'/>"
                .parse()
                .expect("xml");
        assert_eq!(
            CallTokenRefresh::try_from(&element),
            Err(CallTokenRefreshParseError::InvalidPeer)
        );
    }

    #[test]
    fn an_empty_sid_is_refused() {
        let element: Element =
            "<refresh xmlns='urn:waddle:call-token:0' sid='' peer='bob@example.com/web'/>"
                .parse()
                .expect("xml");
        assert_eq!(
            CallTokenRefresh::try_from(&element),
            Err(CallTokenRefreshParseError::MissingSid)
        );
    }

    #[test]
    fn another_namespace_is_not_a_request() {
        let element: Element =
            "<refresh xmlns='urn:example' sid='c0123' peer='bob@example.com/web'/>"
                .parse()
                .expect("xml");
        assert!(!CallTokenRefresh::is_refresh(&element));
        assert_eq!(
            CallTokenRefresh::try_from(&element),
            Err(CallTokenRefreshParseError::NotRefresh)
        );
    }
}
