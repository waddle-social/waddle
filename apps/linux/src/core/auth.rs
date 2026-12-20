//! RFC 8628 device-flow sign-in and XEP-0156 server discovery.

use std::fmt;
use std::time::Duration;

use jid::BareJid;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;
use waddle_xmpp_client_ffi::{WaddleHomeServerInputError, WaddleHomeServerLookup};

use super::http::validate_server_url;

const HOST_META_TIMEOUT: Duration = Duration::from_secs(10);

/// Normalized server origin (`https`, or `http` strictly on loopback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerUrl(Url);

impl ServerUrl {
    /// Resolve domain, JID, or URL via XEP-0156 host-meta discovery.
    pub async fn discover(http: &reqwest::Client, input: &str) -> Result<Self, DeviceAuthError> {
        let lookup =
            WaddleHomeServerLookup::new(input.to_owned()).map_err(|error| match error {
                WaddleHomeServerInputError::InsecureScheme => DeviceAuthError::InsecureServerUrl,
                WaddleHomeServerInputError::Empty | WaddleHomeServerInputError::Invalid => {
                    DeviceAuthError::InvalidServerUrl
                }
            })?;
        let (json, xrd) = tokio::join!(
            host_meta(http, lookup.host_meta_json_url()),
            host_meta(http, lookup.host_meta_xrd_url()),
        );
        Self::parse(&lookup.resolve(json, xrd).origin)
    }

    pub fn parse(input: &str) -> Result<Self, DeviceAuthError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(DeviceAuthError::InvalidServerUrl);
        }
        let candidate = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let url = Url::parse(&candidate).map_err(|_| DeviceAuthError::InvalidServerUrl)?;
        validate_server_url(&url).map_err(|err| match err {
            super::http::UrlError::InsecureScheme => DeviceAuthError::InsecureServerUrl,
            _ => DeviceAuthError::InvalidServerUrl,
        })?;
        let origin = url.origin().ascii_serialization();
        Url::parse(&origin)
            .map(Self)
            .map_err(|_| DeviceAuthError::InvalidServerUrl)
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn endpoint(&self, path: &str) -> Url {
        let mut url = self.0.clone();
        url.set_path(path);
        url
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str().trim_end_matches('/'))
    }
}

/// Sign-in provider offered by a Waddle server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Provider {
    pub id: String,
    pub display_name: String,
}

/// Active RFC 8628 device grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    device_code: DeviceCode,
    pub user_code: String,
    pub verification_url: Url,
    pub interval: Duration,
    pub expires_in: Duration,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct DeviceCode(String);

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceCode(…)")
    }
}

/// Bearer token used for OAUTHBEARER XMPP authentication. Redacted in `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionId(…)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedInSession {
    pub session_id: SessionId,
    pub username: String,
    pub jid: BareJid,
    pub websocket_url: Url,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOutcome {
    Pending,
    Complete(SignedInSession),
}

#[derive(Debug, Error)]
pub enum DeviceAuthError {
    #[error("enter a domain (example.com), an address (you@example.com) or a server URL")]
    InvalidServerUrl,
    #[error("the server address must use https")]
    InsecureServerUrl,
    #[error("could not reach the server")]
    Transport,
    #[error("the sign-in code expired; start again")]
    Expired,
    #[error("the server refused the sign-in: {message}")]
    Refused { error: String, message: String },
    #[error("the server sent an answer this app does not understand")]
    UnexpectedResponse,
}

#[derive(Deserialize)]
struct StartResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    interval: u32,
    expires_in: u32,
}

#[derive(Deserialize)]
struct PollResponse {
    status: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    jid: Option<String>,
    #[serde(default)]
    websocket_url: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    message: String,
}

#[derive(Debug, Clone)]
pub struct DeviceAuthClient {
    http: reqwest::Client,
    server: ServerUrl,
}

impl DeviceAuthClient {
    pub fn new(http: reqwest::Client, server: ServerUrl) -> Self {
        Self { http, server }
    }

    pub fn server(&self) -> &ServerUrl {
        &self.server
    }

    pub async fn providers(&self) -> Result<Vec<Provider>, DeviceAuthError> {
        let response = self
            .http
            .get(self.server.endpoint("/api/auth/providers"))
            .send()
            .await
            .map_err(|_| DeviceAuthError::Transport)?;
        decode(response).await
    }

    pub async fn start(&self, provider: &Provider) -> Result<DeviceAuthorization, DeviceAuthError> {
        #[derive(Serialize)]
        struct Request<'a> {
            provider: &'a str,
        }
        let response = self
            .http
            .post(self.server.endpoint("/api/auth/device/start"))
            .json(&Request {
                provider: &provider.id,
            })
            .send()
            .await
            .map_err(|_| DeviceAuthError::Transport)?;
        let body: StartResponse = decode(response).await?;
        self.authorization_from(body)
    }

    pub async fn poll(
        &self,
        authorization: &DeviceAuthorization,
    ) -> Result<PollOutcome, DeviceAuthError> {
        #[derive(Serialize)]
        struct Request<'a> {
            device_code: &'a DeviceCode,
        }
        let response = self
            .http
            .post(self.server.endpoint("/api/auth/device/poll"))
            .json(&Request {
                device_code: &authorization.device_code,
            })
            .send()
            .await
            .map_err(|_| DeviceAuthError::Transport)?;
        let body: PollResponse = decode(response).await?;
        poll_outcome(body)
    }

    pub async fn wait_for_approval(
        &self,
        authorization: &DeviceAuthorization,
    ) -> Result<SignedInSession, DeviceAuthError> {
        let deadline = tokio::time::Instant::now() + authorization.expires_in;
        loop {
            tokio::time::sleep(authorization.interval).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(DeviceAuthError::Expired);
            }
            if let PollOutcome::Complete(session) = self.poll(authorization).await? {
                return Ok(session);
            }
        }
    }

    fn authorization_from(
        &self,
        body: StartResponse,
    ) -> Result<DeviceAuthorization, DeviceAuthError> {
        let verification_url = body
            .verification_uri_complete
            .as_deref()
            .and_then(super::http::validate_browser_url)
            .or_else(|| super::http::validate_browser_url(&body.verification_uri))
            .unwrap_or_else(|| {
                let mut url = self.server.endpoint("/api/auth/device/verify");
                url.query_pairs_mut().append_pair("code", &body.user_code);
                url
            });
        Ok(DeviceAuthorization {
            device_code: DeviceCode(body.device_code),
            user_code: body.user_code,
            verification_url,
            interval: Duration::from_secs(u64::from(body.interval.max(1))),
            expires_in: Duration::from_secs(u64::from(body.expires_in)),
        })
    }
}

fn poll_outcome(body: PollResponse) -> Result<PollOutcome, DeviceAuthError> {
    match body.status.as_str() {
        "authorization_pending" => Ok(PollOutcome::Pending),
        "complete" => {
            let (Some(session_id), Some(username), Some(jid), Some(websocket_url)) =
                (body.session_id, body.username, body.jid, body.websocket_url)
            else {
                return Err(DeviceAuthError::UnexpectedResponse);
            };
            let jid = jid
                .parse::<BareJid>()
                .map_err(|_| DeviceAuthError::UnexpectedResponse)?;
            let websocket_url = Url::parse(&websocket_url)
                .ok()
                .filter(|url| matches!(url.scheme(), "wss" | "ws"))
                .ok_or(DeviceAuthError::UnexpectedResponse)?;
            Ok(PollOutcome::Complete(SignedInSession {
                session_id: SessionId(session_id),
                username,
                jid,
                websocket_url,
            }))
        }
        _ => Err(DeviceAuthError::UnexpectedResponse),
    }
}

async fn decode<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, DeviceAuthError> {
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|_| DeviceAuthError::Transport)?;
    if status.is_success() {
        return serde_json::from_slice(&bytes).map_err(|_| DeviceAuthError::UnexpectedResponse);
    }
    match serde_json::from_slice::<ErrorBody>(&bytes) {
        Ok(body) if body.error == "expired_token" || body.error == "invalid_device_code" => {
            Err(DeviceAuthError::Expired)
        }
        Ok(body) => Err(DeviceAuthError::Refused {
            error: body.error,
            message: body.message,
        }),
        Err(_) => Err(DeviceAuthError::UnexpectedResponse),
    }
}

async fn host_meta(http: &reqwest::Client, url: String) -> Option<String> {
    let response = http.get(url).timeout(HOST_META_TIMEOUT).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.text().await.ok()
}

#[cfg(test)]
mod tests {
    use super::{
        poll_outcome, DeviceAuthClient, DeviceAuthError, PollOutcome, ServerUrl, SessionId,
        StartResponse,
    };
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn serve(routes: Vec<(&'static str, &'static str)>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = [0u8; 2048];
                let read = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let response = match routes.iter().find(|(route, _)| *route == path) {
                    Some((_, body)) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    }
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        address
    }

    #[tokio::test]
    async fn discovery_follows_host_meta_and_rejects_bad_input() {
        crate::install_crypto_provider();
        let address = serve(vec![(
            "/.well-known/host-meta.json",
            r#"{"links":[{"rel":"urn:xmpp:alt-connections:websocket","href":"wss://waddle.rawkode.chat/ws"}]}"#,
        )]);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let server = ServerUrl::discover(&http, &format!("http://{address}"))
            .await
            .expect("discovered");
        assert_eq!(server.to_string(), "https://waddle.rawkode.chat");

        assert!(matches!(
            ServerUrl::discover(&http, "http://waddle.example").await,
            Err(DeviceAuthError::InsecureServerUrl)
        ));
        assert!(matches!(
            ServerUrl::discover(&http, "alice@").await,
            Err(DeviceAuthError::InvalidServerUrl)
        ));
    }

    #[test]
    fn verification_page_is_always_http_and_secrets_are_redacted() {
        crate::install_crypto_provider();
        let client = DeviceAuthClient::new(
            reqwest::Client::new(),
            ServerUrl::parse("https://xmpp.waddle.social").unwrap(),
        );
        let auth = client
            .authorization_from(StartResponse {
                device_code: "device-secret".into(),
                user_code: "ABCD-1234".into(),
                verification_uri: "file:///etc/passwd".into(),
                verification_uri_complete: Some("javascript:alert(1)".into()),
                interval: 5,
                expires_in: 600,
            })
            .unwrap();
        assert_eq!(
            auth.verification_url.as_str(),
            "https://xmpp.waddle.social/api/auth/device/verify?code=ABCD-1234"
        );
        assert!(!format!("{auth:?}").contains("device-secret"));
        assert!(!format!("{:?}", SessionId("s3cret".into())).contains("s3cret"));
        assert_eq!(auth.interval, Duration::from_secs(5));
    }

    #[test]
    fn poll_rejects_incomplete_answers() {
        for json in [
            r#"{"status":"complete","session_id":"s","username":"u","jid":"u@x"}"#,
            r#"{"status":"complete","session_id":"s","username":"u","jid":"not a jid@@","websocket_url":"wss://x/ws"}"#,
            r#"{"status":"complete","session_id":"s","username":"u","jid":"u@x","websocket_url":"https://x/ws"}"#,
            r#"{"status":"slow_down"}"#,
        ] {
            assert!(matches!(
                poll_outcome(serde_json::from_str(json).unwrap()),
                Err(DeviceAuthError::UnexpectedResponse)
            ));
        }
    }

    #[tokio::test]
    async fn completes_device_flow_against_local_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut polls = 0;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let body = if request.starts_with("GET /api/auth/providers") {
                    r#"[{"id":"github","display_name":"GitHub","kind":"oauth2"}]"#.to_string()
                } else if request.starts_with("POST /api/auth/device/start") {
                    r#"{"device_code":"dc","user_code":"WXYZ-0001","verification_uri":"http://127.0.0.1/v","interval":1,"expires_in":30}"#.to_string()
                } else if request.starts_with("POST /api/auth/device/poll") {
                    polls += 1;
                    if polls == 1 {
                        r#"{"status":"authorization_pending"}"#.to_string()
                    } else {
                        r#"{"status":"complete","session_id":"sess","username":"david","jid":"david@localhost","websocket_url":"ws://127.0.0.1/ws"}"#.to_string()
                    }
                } else {
                    panic!("unexpected request: {request}");
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                if polls == 2 {
                    break;
                }
            }
        });

        crate::install_crypto_provider();
        let client = DeviceAuthClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            ServerUrl::parse(&format!("http://{address}")).unwrap(),
        );
        let providers = client.providers().await.unwrap();
        let auth = client.start(&providers[0]).await.unwrap();
        let session = client.wait_for_approval(&auth).await.unwrap();
        assert_eq!(session.jid.to_string(), "david@localhost");
        assert_eq!(
            PollOutcome::Complete(session.clone()),
            PollOutcome::Complete(session)
        );
        server.await.unwrap();
    }
}
