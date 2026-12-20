//! Hardened HTTP client and unified SSRF validation for media and API transfers.
//!
//! Every remote fetch (XEP-0363/0447 attachments, link preview images,
//! avatars, stickers, and GIPHY proxy thumbnails/GIFs) routes through
//! [`validate_transfer_url`] and [`transfer_client`], which re-validates every
//! redirect hop against scheme, credential, and local/private/CGNAT IP rules.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use reqwest::redirect::{Action, Attempt, Policy};
use thiserror::Error;
use url::{Host, Url};

pub const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UrlError {
    #[error("the URL is not valid")]
    InvalidUrl,
    #[error("the URL must use https")]
    InsecureScheme,
    #[error("the URL must not contain credentials")]
    HasCredentials,
    #[error("refusing to connect to a local or private network address")]
    PrivateAddress,
}

#[derive(Debug, Error)]
pub enum HttpError {
    #[error(transparent)]
    Url(#[from] UrlError),
    #[error("network request failed")]
    Transport,
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("response exceeded maximum allowed size")]
    TooLarge,
}

/// Build a `reqwest::Client` that never follows redirects (used for auth APIs and
/// XEP-0363 slot uploads so headers like `Authorization`/`Cookie` are never leaked cross-origin).
pub fn api_client() -> reqwest::Client {
    crate::install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .timeout(TRANSFER_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .unwrap_or_else(|error| panic!("failed to build API HTTP client: {error}"))
}

/// Dedicated no-redirect `reqwest::Client` for XEP-0363 HTTP Upload PUTs.
pub fn slot_upload_client() -> reqwest::Client {
    api_client()
}

/// Build the shared `reqwest::Client` for remote media transfers, re-checking
/// SSRF and scheme rules on every redirect hop up to [`MAX_REDIRECTS`].
pub fn transfer_client() -> reqwest::Client {
    crate::install_crypto_provider();
    let policy = Policy::custom(|attempt| check_redirect(attempt, false));
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .timeout(TRANSFER_TIMEOUT)
        .redirect(policy)
        .build()
        .unwrap_or_else(|error| panic!("failed to build transfer HTTP client: {error}"))
}

fn check_redirect(attempt: Attempt<'_>, allow_loopback_http: bool) -> Action {
    if attempt.previous().len() >= MAX_REDIRECTS {
        return attempt.error(UrlError::InvalidUrl);
    }
    match validate_url(attempt.url(), allow_loopback_http) {
        Ok(()) => attempt.follow(),
        Err(err) => attempt.error(err),
    }
}

/// Validate a remote media/preview/avatar/GIF transfer URL:
/// - `https` only,
/// - no username/password,
/// - host present and not a local, loopback, link-local, private, CGNAT,
///   multicast, or documentation IP address.
pub fn validate_transfer_url(url: &Url) -> Result<(), UrlError> {
    validate_url(url, false)
}

/// Validate a user-configured server origin URL (`https`, or `http` strictly on
/// loopback for local development).
pub fn validate_server_url(url: &Url) -> Result<(), UrlError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlError::HasCredentials);
    }
    let Some(host) = url.host() else {
        return Err(UrlError::InvalidUrl);
    };
    let loopback = is_loopback_host(&host);
    match url.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err(UrlError::InsecureScheme),
    }
}

/// Validate a LiveKit SFU WebSocket join URL (`wss`, or `ws` strictly on
/// loopback for local development), blocking credentials and private/local IPs.
pub fn validate_livekit_url(raw: &str) -> Result<Url, UrlError> {
    let url = Url::parse(raw).map_err(|_| UrlError::InvalidUrl)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlError::HasCredentials);
    }
    let Some(host) = url.host() else {
        return Err(UrlError::InvalidUrl);
    };
    let loopback = is_loopback_host(&host);
    match url.scheme() {
        "wss" if loopback => return Ok(url),
        "ws" if loopback => return Ok(url),
        "wss" => {}
        _ => return Err(UrlError::InsecureScheme),
    }
    if is_blocked_host(&host) {
        return Err(UrlError::PrivateAddress);
    }
    Ok(url)
}

/// Validate a URL before opening it in an external browser (`http` or `https`,
/// host present, no embedded credentials).
pub fn validate_browser_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(url)
}

fn validate_url(url: &Url, allow_loopback_http: bool) -> Result<(), UrlError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlError::HasCredentials);
    }
    let Some(host) = url.host() else {
        return Err(UrlError::InvalidUrl);
    };
    let loopback = is_loopback_host(&host);
    match url.scheme() {
        "https" => {}
        "http" if allow_loopback_http && loopback => return Ok(()),
        _ => return Err(UrlError::InsecureScheme),
    }
    if is_blocked_host(&host) {
        return Err(UrlError::PrivateAddress);
    }
    Ok(())
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn is_blocked_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
        }
        Host::Ipv4(ip) => is_blocked_ipv4(*ip),
        Host::Ipv6(ip) => is_blocked_ipv6(*ip),
    }
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // CGNAT 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && (18..=19).contains(&octets[1]))
        // Future/reserved 240.0.0.0/4
        || octets[0] >= 240
}

fn is_blocked_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local fc00::/7
        || (segments[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segments[0] & 0xffc0) == 0xfe80
        // Documentation 2001:db8::/32
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
}

/// Fetch bytes from a validated remote URL up to `max_bytes`, never logging
/// the raw `reqwest::Error` (which can carry URLs/query tokens).
pub async fn fetch_bytes_limited(
    client: &reqwest::Client,
    url: &Url,
    max_bytes: usize,
) -> Result<Vec<u8>, HttpError> {
    validate_transfer_url(url)?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|_| HttpError::Transport)?;
    let status = response.status();
    if !status.is_success() {
        return Err(HttpError::Status(status.as_u16()));
    }
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(HttpError::TooLarge);
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HttpError::Transport)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HttpError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Format an `IpAddr` check helper for tests and callers.
#[cfg(test)]
pub(crate) fn is_blocked_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_blocked_ip, validate_browser_url, validate_livekit_url, validate_server_url,
        validate_transfer_url, UrlError,
    };
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use url::Url;

    #[test]
    fn transfer_url_blocks_private_and_insecure_targets() {
        for raw in [
            "http://example.com/a.png",
            "https://user:pass@example.com/a.png",
            "https://127.0.0.1/a.png",
            "https://10.0.0.1/a.png",
            "https://192.168.1.5/a.png",
            "https://169.254.169.254/latest/meta-data",
            "https://100.64.0.1/a.png",
            "https://[::1]/a.png",
            "https://[fc00::1]/a.png",
            "https://[fe80::1]/a.png",
            "https://[::ffff:127.0.0.1]/a.png",
            "https://localhost/a.png",
            "https://service.local/a.png",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(
                validate_transfer_url(&url).is_err(),
                "expected error: {raw}"
            );
        }

        let ok = Url::parse("https://cdn.waddle.social/media/123.png").unwrap();
        assert_eq!(validate_transfer_url(&ok), Ok(()));
    }

    #[test]
    fn server_url_allows_loopback_http_only() {
        assert_eq!(
            validate_server_url(&Url::parse("http://localhost:3000").unwrap()),
            Ok(())
        );
        assert_eq!(
            validate_server_url(&Url::parse("http://127.0.0.1:8080").unwrap()),
            Ok(())
        );
        assert_eq!(
            validate_server_url(&Url::parse("http://waddle.social").unwrap()),
            Err(UrlError::InsecureScheme)
        );
    }

    #[test]
    fn browser_url_requires_http_or_https_without_credentials() {
        assert!(validate_browser_url("https://waddle.social").is_some());
        assert!(validate_browser_url("http://localhost:3000").is_some());
        assert!(validate_browser_url("javascript:alert(1)").is_none());
        assert!(validate_browser_url("file:///etc/passwd").is_none());
        assert!(validate_browser_url("https://user:pw@example.com").is_none());
    }

    #[test]
    fn livekit_url_requires_wss_and_blocks_private_addresses() {
        assert!(validate_livekit_url("wss://livekit.waddle.social").is_ok());
        assert!(validate_livekit_url("ws://localhost:7880").is_ok());
        assert!(validate_livekit_url("wss://127.0.0.1:7443").is_ok());
        assert_eq!(
            validate_livekit_url("ws://livekit.waddle.social"),
            Err(UrlError::InsecureScheme)
        );
        assert_eq!(
            validate_livekit_url("wss://10.0.0.5:7443"),
            Err(UrlError::PrivateAddress)
        );
        assert_eq!(
            validate_livekit_url("wss://user:pw@livekit.waddle.social"),
            Err(UrlError::HasCredentials)
        );
    }

    #[test]
    fn ip_blocklist_covers_cgnat_and_v4_mapped_v6() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::new(
            0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001
        ))));
    }
}
