//! GIF search through the Waddle web app's `/api/giphy` proxy.
//!
//! The proxy holds the GIPHY key; this client never sees it. It answers
//! `{"data": [{id, title, images: {fixed_height_small: {url}, original:
//! {url}}}]}` with 200, 503 when no key is configured, 429 when rate
//! limited and 502 when GIPHY fails, the last three with `{"error": …}`.
//! The Apple client reads exactly this. A picked GIF is sent as its
//! original's address in the message body, as the web app does.
//!
//! The proxy is part of a tenant's web app, which may live on another host
//! than the XMPP server the account signs in to. The account's session
//! (`/api/auth/session`) names it as `gif_proxy_origin`; without one, the
//! account's own server is asked (see [`proxy_origin`]).

use std::time::Duration;

use serde_json::Value;
use url::Url;

use crate::auth::device::{ServerUrl, SessionId};

pub const DEFAULT_LIMIT: u32 = 24;
const MAX_LIMIT: u32 = 50;
const MAX_QUERY_CHARS: usize = 100;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const UNAVAILABLE: &str = "GIF search is unavailable right now.";
const RATE_LIMITED: &str = "Too many GIF searches. Try again shortly.";

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gif {
    pub id: String,
    pub title: String,
    /// The small rendition for the picker grid.
    pub preview: Url,
    /// The full GIF that gets shared.
    pub original: Url,
}

/// What a search produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Results(Vec<Gif>),
    /// The proxy has no GIPHY key.
    NotConfigured,
    Unavailable(String),
}

/// The proxy's origin for an account: the session's advertised
/// `gif_proxy_origin` when it is a usable origin (https, or http on
/// loopback, as for a server address), else the account's own server.
pub fn proxy_origin(server: &ServerUrl, advertised: Option<&str>) -> Url {
    advertised
        .map(str::trim)
        // An origin names its scheme; a bare host is not one.
        .filter(|raw| raw.contains("://"))
        .and_then(|raw| ServerUrl::parse(raw).ok())
        .unwrap_or_else(|| server.clone())
        .as_url()
        .clone()
}

/// `<server>/api/auth/session?session_id=…`: the account's session, which
/// may name the proxy's origin.
fn session_url(server: &ServerUrl, session_id: &str) -> Url {
    let mut url = server.as_url().clone();
    url.set_path("api/auth/session");
    url.query_pairs_mut().append_pair("session_id", session_id);
    url
}

/// The proxy's origin from a session answer; `None` when the body is not a
/// session object.
fn origin_from_session(server: &ServerUrl, body: &[u8]) -> Option<Url> {
    let session: Value = serde_json::from_slice(body).ok()?;
    let session = session.as_object()?;
    Some(proxy_origin(
        server,
        session.get("gif_proxy_origin").and_then(Value::as_str),
    ))
}

fn http_client(timeout: Duration) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Waddle-Linux/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

/// Ask the account's server for its session and pick the proxy's origin
/// from it. `None` when the server could not be asked or did not answer
/// with the session; the caller falls back to the server's own origin.
pub async fn session_proxy_origin(server: &ServerUrl, session_id: &SessionId) -> Option<Url> {
    let client = http_client(Duration::from_secs(5))?;
    let response = client
        .get(session_url(server, session_id.expose()))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.bytes().await.ok()?;
    if body.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    origin_from_session(server, &body)
}

/// `<base>/api/giphy?limit=N&q=…`. An empty query asks for trending GIFs
/// and leaves out `q`.
pub fn request_url(base: &Url, query: &str, limit: u32) -> Url {
    let mut url = base.clone();
    url.set_path("api/giphy");
    let limit = limit.clamp(1, MAX_LIMIT);
    let query: String = query.trim().chars().take(MAX_QUERY_CHARS).collect();
    let query = query.trim();
    let mut encoded = format!("limit={limit}");
    if !query.is_empty() {
        // `+` is only ever a space here: a literal one is `%2B`.
        let value = url::form_urlencoded::byte_serialize(query.as_bytes())
            .collect::<String>()
            .replace('+', "%20");
        encoded.push_str("&q=");
        encoded.push_str(&value);
    }
    url.set_query(Some(&encoded));
    url
}

fn https(value: Option<&Value>) -> Option<Url> {
    let url = Url::parse(value?.as_str()?).ok()?;
    (url.scheme() == "https" && url.host_str().is_some()).then_some(url)
}

/// An entry with any malformed field is skipped, not fatal to the page.
fn gif(entry: &Value) -> Option<Gif> {
    let images = entry.get("images")?;
    Some(Gif {
        id: entry.get("id")?.as_str()?.to_string(),
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        preview: https(images.get("fixed_height_small")?.get("url"))?,
        original: https(images.get("original")?.get("url"))?,
    })
}

/// Classify the proxy's answer.
pub fn classify(status: u16, body: &[u8]) -> Outcome {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let unavailable = || Outcome::Unavailable(UNAVAILABLE.to_string());
    match status {
        200 => match parsed.as_ref().and_then(|value| value.get("data")) {
            Some(Value::Array(entries)) => {
                Outcome::Results(entries.iter().filter_map(gif).collect())
            }
            _ => unavailable(),
        },
        503 => Outcome::NotConfigured,
        429 => Outcome::Unavailable(RATE_LIMITED.to_string()),
        _ => parsed
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty() && message.chars().count() <= 200)
            .map_or_else(unavailable, |message| {
                Outcome::Unavailable(message.to_string())
            }),
    }
}

/// Search (or, for an empty query, list trending GIFs).
pub async fn search(base: Url, query: String) -> Outcome {
    let unavailable = || Outcome::Unavailable(UNAVAILABLE.to_string());
    let Some(client) = http_client(Duration::from_secs(15)) else {
        return unavailable();
    };
    let Ok(mut response) = client
        .get(request_url(&base, &query, DEFAULT_LIMIT))
        .send()
        .await
    else {
        return unavailable();
    };
    let status = response.status().as_u16();
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_RESPONSE_BYTES => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return unavailable(),
        }
    }
    classify(status, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, preview: &str, original: &str) -> String {
        format!(
            r#"{{"id":"{id}","title":"T {id}","images":{{"fixed_height_small":{{"url":"{preview}"}},"original":{{"url":"{original}"}}}}}}"#
        )
    }

    fn server() -> ServerUrl {
        ServerUrl::parse("https://waddle.rawkode.chat").unwrap()
    }

    #[test]
    fn requests_match_the_apple_client() {
        let base = Url::parse("https://rawkode.chat").unwrap();
        assert_eq!(
            request_url(&base, "", 24).as_str(),
            "https://rawkode.chat/api/giphy?limit=24"
        );
        assert_eq!(
            request_url(&base, "  happy cat ", 24).as_str(),
            "https://rawkode.chat/api/giphy?limit=24&q=happy%20cat"
        );
        assert_eq!(
            request_url(&base, "c++ & a=b #1", 24).as_str(),
            "https://rawkode.chat/api/giphy?limit=24&q=c%2B%2B%20%26%20a%3Db%20%231"
        );
        let other = Url::parse("https://example.test").unwrap();
        assert_eq!(
            request_url(&other, "", 0).as_str(),
            "https://example.test/api/giphy?limit=1"
        );
        assert_eq!(
            request_url(&other, "", 500).as_str(),
            "https://example.test/api/giphy?limit=50"
        );
        let long = request_url(&other, &"a".repeat(300), 10);
        assert_eq!(
            long.as_str(),
            format!(
                "https://example.test/api/giphy?limit=10&q={}",
                "a".repeat(100)
            )
        );
    }

    #[test]
    fn the_advertised_origin_is_used() {
        assert_eq!(
            proxy_origin(&server(), Some("https://rawkode.chat")).as_str(),
            "https://rawkode.chat/"
        );
        assert_eq!(
            proxy_origin(&server(), Some(" https://rawkode.chat/ignored?x=1 ")).as_str(),
            "https://rawkode.chat/"
        );
        assert_eq!(
            proxy_origin(&server(), Some("http://localhost:4321")).as_str(),
            "http://localhost:4321/"
        );
    }

    #[test]
    fn an_absent_or_invalid_origin_falls_back_to_the_server() {
        let fallback = "https://waddle.rawkode.chat/";
        for advertised in [
            None,
            Some(""),
            Some("   "),
            Some("rawkode.chat"),
            Some("http://rawkode.chat"),
            Some("ftp://rawkode.chat"),
            Some("https://user:pass@rawkode.chat"),
            Some("https://"),
        ] {
            assert_eq!(
                proxy_origin(&server(), advertised).as_str(),
                fallback,
                "{advertised:?}"
            );
        }
    }

    #[test]
    fn the_session_names_the_origin() {
        assert_eq!(
            session_url(&server(), "a b&c").as_str(),
            "https://waddle.rawkode.chat/api/auth/session?session_id=a+b%26c"
        );
        assert_eq!(
            origin_from_session(
                &server(),
                br#"{"session_id":"s","gif_proxy_origin":"https://rawkode.chat"}"#
            )
            .map(String::from),
            Some("https://rawkode.chat/".to_string())
        );
        assert_eq!(
            origin_from_session(&server(), br#"{"session_id":"s"}"#).map(String::from),
            Some("https://waddle.rawkode.chat/".to_string())
        );
        assert_eq!(
            origin_from_session(&server(), br#"{"gif_proxy_origin":42}"#).map(String::from),
            Some("https://waddle.rawkode.chat/".to_string())
        );
        assert_eq!(origin_from_session(&server(), b"<html>"), None);
        assert_eq!(origin_from_session(&server(), b"[]"), None);
    }

    #[test]
    fn results_skip_malformed_entries() {
        let body = format!(
            r#"{{"data":[{},{},{},{{"id":"x"}}]}}"#,
            entry(
                "a",
                "https://media.giphy.com/a/s.gif",
                "https://media.giphy.com/a/g.gif"
            ),
            entry(
                "b",
                "http://media.giphy.com/b/s.gif",
                "https://media.giphy.com/b/g.gif"
            ),
            entry(
                "c",
                "https://media.giphy.com/c/s.gif",
                "https://media.giphy.com/c/g.gif"
            ),
        );
        let Outcome::Results(gifs) = classify(200, body.as_bytes()) else {
            panic!("results");
        };
        assert_eq!(gifs.len(), 2);
        assert_eq!(gifs[0].id, "a");
        assert_eq!(gifs[0].title, "T a");
        assert_eq!(gifs[0].original.as_str(), "https://media.giphy.com/a/g.gif");
        assert_eq!(gifs[1].id, "c");
    }

    #[test]
    fn statuses_map_to_outcomes() {
        let unavailable = Outcome::Unavailable(UNAVAILABLE.into());
        assert_eq!(
            classify(200, br#"{"data":[]}"#),
            Outcome::Results(Vec::new())
        );
        assert_eq!(classify(200, br"{}"), unavailable);
        assert_eq!(classify(200, b"nope"), unavailable);
        assert_eq!(
            classify(503, br#"{"error":"no key"}"#),
            Outcome::NotConfigured
        );
        assert_eq!(
            classify(429, b"{}"),
            Outcome::Unavailable(RATE_LIMITED.into())
        );
        assert_eq!(
            classify(502, br#"{"error":"Giphy failed"}"#),
            Outcome::Unavailable("Giphy failed".into())
        );
        assert_eq!(classify(500, b"<html>"), unavailable);
    }
}
