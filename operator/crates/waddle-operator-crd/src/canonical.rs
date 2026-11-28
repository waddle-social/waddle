//! Canonical-form checks shared with the Waddle server's tenant manifest parser.
//!
//! The server refuses a whole `/etc/waddle/tenants` reload when one manifest
//! fails to parse, so the operator must never project a value the server
//! would reject. These helpers apply the same rules the server applies:
//! `CanonicalDomain::parse_canonical` (IDNA2008 / UTS #46 with STD3 rules,
//! hyphen checks and DNS length limits) for domains, and `parse_localpart`
//! (Nodeprep must leave the text unchanged) for owner localparts.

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

/// Whether `text` is an XMPP localpart in canonical form: Nodeprep accepts it
/// and leaves it byte-for-byte unchanged (the server's `parse_localpart`).
#[must_use]
pub fn is_canonical_localpart(text: &str) -> bool {
    jid::NodePart::new(text).is_ok_and(|part| part.as_str() == text)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn canonical_localparts_match_the_server_rules() {
        for good in ["rawkode", "icepuma", "randax", "first.last", "user-1"] {
            assert!(is_canonical_localpart(good), "{good} must be accepted");
        }
        for bad in ["", "Rawkode", "a@b", "a/b", "straße", " rawkode", "a b"] {
            assert!(!is_canonical_localpart(bad), "{bad:?} must be rejected");
        }
    }
}
