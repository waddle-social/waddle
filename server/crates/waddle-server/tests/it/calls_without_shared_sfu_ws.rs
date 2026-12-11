//! Calls without a shared SFU (ADR-0023 decision 4): a server started with no
//! `LIVEKIT_*` configuration still runs its call service, and each tenant
//! offers it only when calls are on for it and it has an SFU to use. A tenant
//! without one lists no call mixer, its mixer does not exist in service
//! discovery (XEP-0030 `item-not-found`), it advertises no call features, and
//! its call requests are answered `service-unavailable`. A tenant whose own
//! SFU is its only SFU lists the mixer and its calls run on that SFU.

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use base64::Engine;
use minidom::Element;
use waddle_ws_test_support::{TestServer, WsXmppClient};
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0167::NS_JINGLE_RTP;
use waddle_xmpp::xep::xep0215::NS_EXT_DISCO;
use waddle_xmpp::xep::xep0272::NS_MUJI;
use waddle_xmpp::xep::xep0353::NS_JINGLE_MESSAGE;
use waddle_xmpp::xep::xep0430::NS_CLIENT;
use waddle_xmpp::xep::xep_waddle_livekit_transport::NS_WADDLE_LIVEKIT_TRANSPORT;

const DOMAIN: &str = "localhost";
const MIXER: &str = "calls.localhost";
const ALICE: &str = "alice";
const BOB: &str = "bob";
const ALICE_PW: &str = "alice-pw-12345";
const BOB_PW: &str = "bob-pw-12345";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";

/// The default tenant's own SFU. Nothing listens there: a 1:1 call only
/// mints a token for it, which names this URL and is signed with its key.
const TENANT_SFU_URL: &str = "wss://127.0.0.1:9/";
const TENANT_SFU_KEY: &str = "APIlocalhost";
const TENANT_SFU_SECRET: &str = "localhost-api-secret-0123456789-abcdef";
const TENANT_TURN_HOST: &str = "turn.localhost.test";
const TENANT_TOKEN_TTL_SECONDS: i64 = 240;
const TENANT_TURN_TTL_SECONDS: i64 = 7200;

/// The default tenant (`localhost`) with an SFU of its own and no shared
/// SFU: the manifest names it, and its secrets are files. `calls_on` is the
/// manifest's `calls.enabled`.
struct DedicatedOnly {
    _tenants: tempfile::TempDir,
    _secrets: tempfile::TempDir,
    server: TestServer,
}

impl DedicatedOnly {
    fn start(calls_on: bool) -> Self {
        let tenants = tempfile::tempdir().expect("tenants dir");
        let secrets = tempfile::tempdir().expect("secrets dir");
        let manifest = serde_json::json!({
            "tenantId": DOMAIN,
            "admins": [format!("admin@{DOMAIN}")],
            "hostnames": [DOMAIN],
            "calls": {"enabled": calls_on, "sfu": {
                "wsUrl": TENANT_SFU_URL,
                "apiKey": TENANT_SFU_KEY,
                "apiSecretFile": "api-secret",
                "turnHost": TENANT_TURN_HOST,
                "turnTlsPort": 5349,
                "turnUdpPort": 3479,
                "turnSharedSecretFile": "turn-secret",
                "tokenTtlSeconds": TENANT_TOKEN_TTL_SECONDS,
                "turnTtlSeconds": TENANT_TURN_TTL_SECONDS,
            }},
        });
        std::fs::write(
            tenants.path().join(format!("{DOMAIN}.json")),
            manifest.to_string(),
        )
        .expect("write manifest");
        let tenant_secrets = secrets.path().join(DOMAIN);
        std::fs::create_dir_all(&tenant_secrets).expect("tenant secrets dir");
        std::fs::write(tenant_secrets.join("api-secret"), TENANT_SFU_SECRET).expect("api secret");
        std::fs::write(tenant_secrets.join("turn-secret"), "localhost-turn-secret")
            .expect("turn secret");
        let tenants_dir = tenants.path().to_string_lossy().into_owned();
        let secrets_dir = secrets.path().to_string_lossy().into_owned();
        let server = TestServer::start_with_extra_envs(
            &[(ALICE, ALICE_PW), (BOB, BOB_PW)],
            &[
                ("WADDLE_TENANTS_DIR", tenants_dir.as_str()),
                ("WADDLE_TENANT_SECRETS_DIR", secrets_dir.as_str()),
            ],
        );
        Self {
            _tenants: tenants,
            _secrets: secrets,
            server,
        }
    }
}

async fn pair(server: &TestServer) -> (WsXmppClient, WsXmppClient) {
    let alice = WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, ALICE, ALICE_PW, "ax")
        .await
        .expect("alice connects");
    let bob = WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, BOB, BOB_PW, "bx")
        .await
        .expect("bob connects");
    (alice, bob)
}

fn query(ns: &str) -> Element {
    Element::builder("query", ns).build()
}

fn services_query() -> Element {
    Element::builder("services", NS_EXT_DISCO).build()
}

/// A 1:1 audio `session-initiate` from `from` to `to` with an empty Waddle
/// LiveKit transport, which the server fills in for the callee.
fn session_initiate(sid: &str, from: &str) -> Element {
    Element::builder("jingle", NS_JINGLE)
        .attr(attr!("action"), "session-initiate")
        .attr(attr!("initiator"), from)
        .attr(attr!("sid"), sid)
        .append(
            Element::builder("content", NS_JINGLE)
                .attr(attr!("creator"), "initiator")
                .attr(attr!("name"), "audio")
                .append(
                    Element::builder("description", NS_JINGLE_RTP)
                        .attr(attr!("media"), "audio")
                        .build(),
                )
                .append(Element::builder("transport", NS_WADDLE_LIVEKIT_TRANSPORT).build())
                .build(),
        )
        .build()
}

fn iq_stanza(kind: &str, to: &str, id: &str, payload: Element) -> String {
    String::from(
        &Element::builder("iq", NS_CLIENT)
            .attr(attr!("type"), kind)
            .attr(attr!("to"), to)
            .attr(attr!("id"), id)
            .append(payload)
            .build(),
    )
}

/// Send an IQ and return the answer to it.
async fn iq(
    client: &mut WsXmppClient,
    kind: &str,
    to: &str,
    id: &str,
    payload: Element,
) -> Element {
    client
        .send(&iq_stanza(kind, to, id, payload))
        .await
        .expect("send IQ");
    let marker = [format!("id='{id}'"), format!("id=\"{id}\"")];
    client
        .recv_matching(|frame| frame.starts_with("<iq") && marker.iter().any(|m| frame.contains(m)))
        .await
        .unwrap_or_else(|error| panic!("answer to {id}: {error}"))
        .parse()
        .expect("IQ answer XML")
}

/// The defined condition of an error answer.
fn condition(answer: &Element) -> Option<String> {
    answer
        .get_child("error", NS_CLIENT)?
        .children()
        .find(|child| child.ns() == NS_STANZAS && child.name() != "text")
        .map(|child| child.name().to_owned())
}

/// The JIDs a `disco#items` result lists.
fn listed(answer: &Element) -> Vec<String> {
    answer
        .get_child("query", NS_DISCO_ITEMS)
        .into_iter()
        .flat_map(Element::children)
        .filter_map(|item| item.attr("jid").map(str::to_owned))
        .collect()
}

/// The features a `disco#info` result advertises.
fn features(answer: &Element) -> Vec<String> {
    answer
        .get_child("query", NS_DISCO_INFO)
        .into_iter()
        .flat_map(Element::children)
        .filter(|child| child.name() == "feature")
        .filter_map(|feature| feature.attr("var").map(str::to_owned))
        .collect()
}

/// The tenant lists no call mixer, its mixer does not exist, it advertises
/// no call features, and a 1:1 call is refused `service-unavailable`.
async fn assert_no_call_service(alice: &mut WsXmppClient, bob: &WsXmppClient) {
    let items = iq(alice, "get", DOMAIN, "items", query(NS_DISCO_ITEMS)).await;
    assert_eq!(items.attr("type"), Some("result"), "{items:?}");
    assert!(
        !listed(&items).iter().any(|jid| jid == MIXER),
        "no call mixer is listed: {items:?}"
    );

    for (id, ns) in [
        ("mixer-info", NS_DISCO_INFO),
        ("mixer-items", NS_DISCO_ITEMS),
    ] {
        let answer = iq(alice, "get", MIXER, id, query(ns)).await;
        assert_eq!(
            condition(&answer).as_deref(),
            Some("item-not-found"),
            "{id}: {answer:?}"
        );
    }

    let info = iq(alice, "get", DOMAIN, "info", query(NS_DISCO_INFO)).await;
    let advertised = features(&info);
    for ns in [NS_EXT_DISCO, NS_JINGLE_MESSAGE, NS_WADDLE_LIVEKIT_TRANSPORT] {
        assert!(
            !advertised.iter().any(|feature| feature == ns),
            "{ns} is not advertised: {info:?}"
        );
    }

    let alice_full = alice.full_jid.clone().expect("alice bound");
    let bob_full = bob.full_jid.clone().expect("bob bound");
    let call = iq(
        alice,
        "set",
        &bob_full,
        "call",
        session_initiate("no-calls", &alice_full),
    )
    .await;
    assert_eq!(call.attr("type"), Some("error"), "{call:?}");
    assert_eq!(
        condition(&call).as_deref(),
        Some("service-unavailable"),
        "{call:?}"
    );
}

#[tokio::test]
async fn a_tenant_without_an_sfu_offers_no_call_service() {
    let server = TestServer::start_with_extra_accounts(&[(ALICE, ALICE_PW), (BOB, BOB_PW)]);
    let (mut alice, bob) = pair(&server).await;
    assert_no_call_service(&mut alice, &bob).await;

    let services = iq(&mut alice, "get", DOMAIN, "services", services_query()).await;
    assert_eq!(
        condition(&services).as_deref(),
        Some("service-unavailable"),
        "no SFU, no TURN: {services:?}"
    );
}

#[tokio::test]
async fn a_tenant_with_calls_off_offers_no_call_service_even_with_its_own_sfu() {
    let deployment = DedicatedOnly::start(false);
    let (mut alice, bob) = pair(&deployment.server).await;
    assert_no_call_service(&mut alice, &bob).await;

    let services = iq(&mut alice, "get", DOMAIN, "services", services_query()).await;
    assert_eq!(
        condition(&services).as_deref(),
        Some("service-unavailable"),
        "calls off, no TURN: {services:?}"
    );
}

#[tokio::test]
async fn a_tenant_whose_own_sfu_is_the_only_sfu_offers_calls_on_it() {
    let deployment = DedicatedOnly::start(true);
    let (mut alice, mut bob) = pair(&deployment.server).await;

    let items = iq(&mut alice, "get", DOMAIN, "items", query(NS_DISCO_ITEMS)).await;
    assert!(
        listed(&items).iter().any(|jid| jid == MIXER),
        "the call mixer is listed: {items:?}"
    );
    let mixer = iq(&mut alice, "get", MIXER, "mixer-info", query(NS_DISCO_INFO)).await;
    assert!(
        features(&mixer).iter().any(|feature| feature == NS_MUJI),
        "{mixer:?}"
    );
    let info = iq(&mut alice, "get", DOMAIN, "info", query(NS_DISCO_INFO)).await;
    assert!(
        features(&info)
            .iter()
            .any(|feature| feature == NS_EXT_DISCO),
        "{info:?}"
    );

    let before = chrono::Utc::now().timestamp();
    let services = iq(&mut alice, "get", DOMAIN, "services", services_query()).await;
    let after = chrono::Utc::now().timestamp();
    assert_eq!(services.attr("type"), Some("result"), "{services:?}");
    assert!(
        String::from(&services).contains(TENANT_TURN_HOST),
        "TURN is the tenant's own: {services:?}"
    );
    let relays: Vec<_> = services
        .get_child("services", NS_EXT_DISCO)
        .expect("services")
        .children()
        .filter(|service| matches!(service.attr("type"), Some("turn" | "turns")))
        .collect();
    assert_eq!(relays.len(), 2);
    for relay in relays {
        let expires = chrono::DateTime::parse_from_rfc3339(relay.attr("expires").expect("expiry"))
            .expect("expiry timestamp")
            .timestamp();
        let username = relay.attr("username").expect("TURN username");
        assert_eq!(
            username
                .split_once(':')
                .expect("username expiry")
                .0
                .parse::<i64>()
                .expect("timestamp"),
            expires
        );
        assert!(
            (before + TENANT_TURN_TTL_SECONDS..=after + TENANT_TURN_TTL_SECONDS).contains(&expires)
        );
    }

    let alice_full = alice.full_jid.clone().expect("alice bound");
    let bob_full = bob.full_jid.clone().expect("bob bound");
    alice
        .send(&iq_stanza(
            "set",
            &bob_full,
            "call",
            session_initiate("own-sfu", &alice_full),
        ))
        .await
        .expect("session-initiate");
    let forwarded: Element = bob
        .recv_matching(|frame| frame.contains("own-sfu") && frame.contains("url="))
        .await
        .expect("bob is called")
        .parse()
        .expect("forwarded IQ XML");
    let transport = forwarded
        .get_child("jingle", NS_JINGLE)
        .and_then(|jingle| jingle.get_child("content", NS_JINGLE))
        .and_then(|content| content.get_child("transport", NS_WADDLE_LIVEKIT_TRANSPORT))
        .expect("LiveKit transport");
    assert_eq!(transport.attr("url"), Some(TENANT_SFU_URL));
    let token = transport
        .get_child("token", NS_WADDLE_LIVEKIT_TRANSPORT)
        .expect("join token")
        .text();
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).expect("JWT payload"))
            .expect("base64url payload"),
    )
    .expect("JWT claims");
    assert_eq!(
        claims["iss"], TENANT_SFU_KEY,
        "signed by the tenant's SFU key"
    );
    assert_eq!(
        claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat"),
        TENANT_TOKEN_TTL_SECONDS
    );
}
