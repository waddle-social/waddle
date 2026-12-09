//! RFC 5122 `xmpp:` URIs of a bare JID, as XEP-0372 mention references
//! carry them.
//!
//! A localpart may hold `?`, `#` or `%` (RFC 7622), which in a URI would
//! start a query or fragment or an escape, so the localpart is
//! percent-encoded. Reading reverses that: cut at the first raw `?` / `#`,
//! then decode.

use jid::{BareJid, Jid};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// What `encodeURIComponent` escapes: every client encodes alike.
const LOCALPART: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// The `xmpp:` URI of `jid`, its localpart percent-encoded.
#[must_use]
pub fn xmpp_uri(jid: &BareJid) -> String {
    match jid.node() {
        Some(node) => format!(
            "xmpp:{}@{}",
            utf8_percent_encode(node.as_str(), LOCALPART),
            jid.domain()
        ),
        None => format!("xmpp:{}", jid.domain()),
    }
}

/// The bare JID an `xmpp:` URI names, ignoring any resource, query or
/// fragment; `None` when it names none.
#[must_use]
pub fn bare_jid_of_xmpp_uri(uri: &str) -> Option<BareJid> {
    let raw = uri.strip_prefix("xmpp:")?.split(['?', '#']).next()?.trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = percent_decode_str(raw).decode_utf8().ok()?;
    decoded.parse::<Jid>().ok().map(|jid| jid.to_bare())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jid(value: &str) -> BareJid {
        value.parse().unwrap()
    }

    #[test]
    fn a_localpart_with_uri_delimiters_round_trips() {
        for value in [
            "issue#42@waddle.test",
            "what?@waddle.test",
            "100%@waddle.test",
            "jürgen@waddle.test",
        ] {
            let uri = xmpp_uri(&jid(value));
            assert!(!uri["xmpp:".len()..].contains(['?', '#']), "{uri}");
            assert_eq!(bare_jid_of_xmpp_uri(&uri), Some(jid(value)), "{uri}");
        }
        assert_eq!(
            xmpp_uri(&jid("alice@waddle.test")),
            "xmpp:alice@waddle.test"
        );
        assert_eq!(
            xmpp_uri(&jid("issue#42@waddle.test")),
            "xmpp:issue%2342@waddle.test"
        );
    }

    #[test]
    fn reads_the_bare_jid_past_resource_query_and_fragment() {
        let alice = Some(jid("alice@waddle.test"));
        assert_eq!(bare_jid_of_xmpp_uri("xmpp:alice@waddle.test/web"), alice);
        assert_eq!(
            bare_jid_of_xmpp_uri("xmpp:alice@waddle.test?message;body=hi"),
            alice
        );
        assert_eq!(bare_jid_of_xmpp_uri("xmpp:alice@waddle.test#top"), alice);
        assert_eq!(
            bare_jid_of_xmpp_uri("xmpp:j%C3%BCrgen@waddle.test"),
            Some(jid("jürgen@waddle.test"))
        );
        assert_eq!(bare_jid_of_xmpp_uri("xmpp:"), None);
        assert_eq!(bare_jid_of_xmpp_uri("https://waddle.test"), None);
    }
}
