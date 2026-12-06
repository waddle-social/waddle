//! Canonical-form checks shared with the Waddle server's tenant manifest parser.
//!
//! The server refuses a whole `/etc/waddle/tenants` reload when one manifest
//! fails to parse, so the operator must never project a value the server
//! would reject. These helpers apply the same rules the server applies:
//! `CanonicalDomain::parse_canonical` (IDNA2008 / UTS #46 with STD3 rules,
//! hyphen checks and DNS length limits) for domains, and `parse_localpart`
//! (Nodeprep must leave the text unchanged) for the localparts of admin JIDs.

use std::net::IpAddr;

use idna::uts46::{AsciiDenyList, DnsLength, Hyphens, Uts46};

/// Component subdomain labels the server derives under every tenant's XMPP
/// domain (`muc.<tenantId>`, `spaces.<tenantId>`, ...).
pub const TENANT_COMPONENT_PREFIXES: &[&str] = &[
    "muc",
    "spaces",
    "upload",
    "push",
    "community",
    "extensions",
    "calls",
];

/// The component subdomain labels that take part in S2S (RFC 6120): a tenant's S2S
/// certificate names its `tenantId` and each `<label>.<tenantId>`. The other
/// components of [`TENANT_COMPONENT_PREFIXES`] are reached over HTTPS or by the
/// tenant's own clients, never by a peer server.
pub const TENANT_S2S_COMPONENT_PREFIXES: &[&str] = &["muc", "spaces"];

/// Whether `text` is a DNS name the server accepts unchanged as a canonical
/// domain: lowercase A-label text, no trailing dot, not an IP literal, valid
/// under UTS #46 (STD3, hyphen checks, DNS lengths) and stable under the
/// `jid` domainpart parser.
#[must_use]
pub fn is_canonical_dns_name(text: &str) -> bool {
    if text.is_empty() || text.ends_with('.') || text.parse::<IpAddr>().is_ok() {
        return false;
    }
    let Ok(ascii) = Uts46::new().to_ascii(
        text.as_bytes(),
        AsciiDenyList::STD3,
        Hyphens::Check,
        DnsLength::Verify,
    ) else {
        return false;
    };
    if ascii != text {
        return false;
    }
    let (_, unicode) =
        Uts46::new().to_unicode(text.as_bytes(), AsciiDenyList::STD3, Hyphens::Check);
    if unicode.is_err() {
        return false;
    }
    jid::DomainPart::new(text).is_ok_and(|part| part.as_str() == text)
}

/// Whether `text` is a domain the server accepts as a federation trusted home:
/// a canonical DNS name (see [`is_canonical_dns_name`]) that is fully
/// qualified (the server's `DomainKind::Dns`): at least two labels, and a
/// final label that is not a number, which a resolver or URL parser would read
/// as an IPv4 address (`127.1`, `0x7f.1`, `10.0.0.1`).
#[must_use]
pub fn is_canonical_federation_domain(text: &str) -> bool {
    if !is_canonical_dns_name(text) || !text.contains('.') {
        return false;
    }
    let last = text.rsplit('.').next().unwrap_or(text);
    let decimal = !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit());
    let hex = last
        .strip_prefix("0x")
        .or_else(|| last.strip_prefix("0X"))
        .is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()));
    !decimal && !hex
}

/// Whether `text` is an XMPP localpart in canonical form: Nodeprep accepts it
/// and leaves it byte-for-byte unchanged (the server's `parse_localpart`).
#[must_use]
pub fn is_canonical_localpart(text: &str) -> bool {
    jid::NodePart::new(text).is_ok_and(|part| part.as_str() == text)
}

/// Split `text` into the localpart and domain of a canonical bare JID
/// (`local@domain`): a canonical localpart ([`is_canonical_localpart`]) and a
/// canonical DNS domain ([`is_canonical_dns_name`]), nothing else. A resource
/// (`/res`), a missing localpart, a trailing dot or any text the server's
/// identity profile would rewrite yields `None`, so the text is the account's
/// exact identity.
#[must_use]
pub fn split_canonical_bare_jid(text: &str) -> Option<(&str, &str)> {
    let (local, domain) = text.split_once('@')?;
    (!text.contains('/') && is_canonical_localpart(local) && is_canonical_dns_name(domain))
        .then_some((local, domain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_bare_jids_are_exact_local_at_domain() {
        for good in ["rawkode@waddle.social", "a1@example.waddle.social"] {
            assert!(split_canonical_bare_jid(good).is_some(), "{good}");
        }
        for bad in [
            "",
            "rawkode",
            "@waddle.social",
            "Rawkode@waddle.social",
            "rawkode@Waddle.Social",
            "rawkode@waddle.social.",
            "rawkode@waddle.social/res",
            "rawkode/res@waddle.social",
            "a@b@waddle.social",
            "rawkode@127.0.0.1",
        ] {
            assert!(split_canonical_bare_jid(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn canonical_dns_names_match_the_server_rules() {
        for good in [
            "waddle.social",
            "example.waddle.social",
            "waddle.rawkode.chat",
            "xn--bcher-kva.example",
            "a1.b2",
        ] {
            assert!(is_canonical_dns_name(good), "{good} must be accepted");
        }
        for bad in [
            "",
            "Waddle.Social",
            "waddle.social.",
            "127.0.0.1",
            "ab--cd.example",
            "xn--zz.example",
            "-lead.example",
            "under_score.example",
            "bücher.example",
            &format!("{}.example", "a".repeat(64)),
        ] {
            assert!(!is_canonical_dns_name(bad), "{bad} must be rejected");
        }
    }

    #[test]
    fn federation_domains_must_be_fully_qualified_dns_names() {
        for good in ["remote.example", "xn--bcher-kva.example", "a.b.example"] {
            assert!(is_canonical_federation_domain(good), "{good} must pass");
        }
        for bad in [
            "localhost",
            "remote",
            "Remote.Example",
            "remote.example.",
            "127.0.0.1",
            "127.1",
            "0x7f.1",
            "example.0x7f000001",
            "example.123",
            "bücher.example",
            "[::1]",
            "",
        ] {
            assert!(!is_canonical_federation_domain(bad), "{bad:?} must fail");
        }
    }

    #[test]
    fn canonical_localparts_match_the_server_rules() {
        for good in ["rawkode", "icepuma", "randax", "first.last", "user-1"] {
            assert!(is_canonical_localpart(good), "{good} must be accepted");
        }
        for bad in ["", "Rawkode", "a@b", "a/b", "straße", " rawkode", "a b"] {
            assert!(!is_canonical_localpart(bad), "{bad:?} must be rejected");
        }
    }
}
