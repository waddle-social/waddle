//! XEP-0215 on the call's mixer (#3350), through real XMPP WebSockets.

use std::sync::Arc;
use std::time::Duration;

use minidom::Element;
use waddle_server::call_binding::ProviderDescriptor;
use waddle_server::config::MultiTenantConfig;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::livekit_application_router;
use waddle_sfu::{
    ApiKey, ApiSecret, Identity, LiveKitSfu, LiveParticipant, ParticipantSid, SfuConfig, TenantSfu,
    TurnHost, TurnSharedSecret,
};
use waddle_xmpp::admin::NS_CALL_ADMIT;
use waddle_xmpp::disco::DISCO_INFO_NS;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0166::NS_JINGLE;
use waddle_xmpp::xep::xep0215::NS_EXT_DISCO;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::Action;

use crate::co_hosted_tenant_federation::{Client, ARRIVES};

use super::admit_deny::answer;
use super::host_mute::live_mute_fixture;
use super::host_mute::removal::remove_bob;
use super::knock::{ask, live, status};
use super::participant_notices::{full_jid, join_call, join_room};
use super::visitor_room_calls::{
    bob_in_call, condition, hang_up, owner, report, report_at, room_finished, token, Visit, HOME,
    OWNER, ROOM,
};
use super::{jingle_iq, CountingAdmin, SECRET};

macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

const MIXER: &str = "calls.example.com";

async fn services(client: &mut Client, mixer: &str) -> Element {
    client
        .iq(
            "get",
            mixer,
            "relay",
            Element::builder("services", NS_EXT_DISCO).build(),
        )
        .await
}

fn assert_turn<'a>(reply: &'a Element, from: &str, host: &str, port: &str) -> &'a Element {
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    assert_eq!(reply.attr("from"), Some(from), "{reply:?}");
    let turn = reply
        .get_child("services", NS_EXT_DISCO)
        .expect("services payload")
        .children()
        .find(|service| service.attr("type") == Some("turn"))
        .expect("TURN service");
    assert_eq!(turn.attr("host"), Some(host));
    assert_eq!(turn.attr("port"), Some(port));
    assert_eq!(turn.attr("transport"), Some("udp"));
    assert!(turn.attr("username").is_some());
    assert!(turn.attr("password").is_some());
    turn
}

/// The relay of the shared SFU, given by the room's mixer.
fn assert_shared_turn(reply: &Element) -> &Element {
    assert_turn(reply, MIXER, "turn.example.test", "3478")
}

#[tokio::test]
async fn local_room_participant_gets_turn_before_connecting_media() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator().await);
    // Seated in the room, not yet in its call.
    assert_forbidden(&services(&mut alice, MIXER).await);
    join_call(&mut alice.0, "local-relay").await;

    assert_shared_turn(&services(&mut alice, MIXER).await);
}

#[tokio::test]
async fn visitor_gets_turn_from_the_room_mixer_on_the_shared_sfu() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = bob_in_call(&visit).await;

    let response = services(&mut bob, MIXER).await;
    assert_shared_turn(&response);
    assert_eq!(response.attr("to"), Some("bob@other.example/web"));
}

#[tokio::test]
async fn a_visitor_renews_after_the_owner_switches_visitors_off() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = bob_in_call(&visit).await;
    let initial = services(&mut bob, MIXER).await;
    let first = expiry(assert_shared_turn(&initial));

    visit.reload(&owner(true, false));
    tokio::time::sleep(Duration::from_secs(1)).await;

    let renewal = services(&mut bob, MIXER).await;
    let renewed = expiry(assert_shared_turn(&renewal));
    assert!(renewed > first);

    let mut eve = visit.visitor("eve").await;
    assert_forbidden(&services(&mut eve, MIXER).await);
}

#[tokio::test]
async fn a_visitor_admitted_elsewhere_is_forbidden_at_this_mixer() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = bob_in_call(&visit).await;

    assert_forbidden(&services(&mut bob, "calls.third.example").await);
}

#[tokio::test]
async fn the_admission_is_for_one_resource_of_the_account() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator().await);
    join_call(&mut alice.0, "resource-relay").await;
    let mut phone = Client(visit.fixture.resource("alice", "phone").await);

    assert_forbidden(&services(&mut phone, MIXER).await);
}

#[tokio::test]
async fn a_person_in_the_waiting_room_gets_turn_only_after_joining() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    assert_forbidden(&services(&mut bob, MIXER).await);

    // Let in, but without a join token yet.
    answer(&mut host.0, NS_CALL_ADMIT, "bob@other.example").await;
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert_forbidden(&services(&mut bob, MIXER).await);

    join_call(&mut bob.0, "admitted").await;
    assert_shared_turn(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn a_media_departure_refuses_turn_until_a_new_admission() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host-relay").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let joined = token(&join_call(&mut bob.0, "visitor-relay").await).expect("visitor token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let jid = full_jid(&bob.0);
    report(&app, "participant_joined", &jid, &joined.attributes).await;
    report_at(
        &app,
        "participant_left",
        &jid,
        &joined.attributes,
        chrono::Utc::now().timestamp() + 2,
    )
    .await;
    assert_forbidden(&services(&mut bob, MIXER).await);

    join_call(&mut bob.0, "visitor-back").await;
    assert_shared_turn(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn a_hang_up_before_media_refuses_turn_while_the_call_goes_on() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "host-relay").await;
    let mut bob = bob_in_call(&visit).await;
    assert_shared_turn(&services(&mut bob, MIXER).await);

    assert!(matches!(
        hang_up(&mut bob, "visit", None).await,
        Iq::Result { .. }
    ));

    assert_forbidden(&services(&mut bob, MIXER).await);
    assert_shared_turn(&services(&mut alice, MIXER).await);
}

#[tokio::test]
async fn a_hang_up_refuses_turn_before_the_sfu_reports_the_departure() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host-relay").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let joined = token(&join_call(&mut bob.0, "connected").await).expect("visitor token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(
        &app,
        "participant_joined",
        &full_jid(&bob.0),
        &joined.attributes,
    )
    .await;
    assert_shared_turn(&services(&mut bob, MIXER).await);

    assert!(matches!(
        hang_up(&mut bob, "connected", None).await,
        Iq::Result { .. }
    ));

    assert_forbidden(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn a_late_departure_report_leaves_a_rejoined_participant_its_turn() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "host-relay").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let joined = token(&join_call(&mut bob.0, "before").await).expect("visitor token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    let jid = full_jid(&bob.0);
    report(&app, "participant_joined", &jid, &joined.attributes).await;
    assert!(matches!(
        hang_up(&mut bob, "before", None).await,
        Iq::Result { .. }
    ));
    join_call(&mut bob.0, "after").await;

    report_at(
        &app,
        "participant_left",
        &jid,
        &joined.attributes,
        chrono::Utc::now().timestamp() + 2,
    )
    .await;

    assert_shared_turn(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn moderator_removal_refuses_turn_before_provider_teardown() {
    let (fixture, mut alice, admin, binding) = live_mute_fixture().await;
    let mut bob = Client(fixture.client("bob").await);
    join_room(&mut bob.0, "bob").await;
    join_call(&mut bob.0, "moderated-relay").await;
    admin
        .occupancy
        .lock()
        .expect("fake occupancy")
        .push(LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob.0)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("SID")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        });

    remove_bob(&mut alice).await;
    assert_forbidden(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn the_mixer_refuses_credentials_after_the_call_ends() {
    let visit = Visit::start(&owner(true, true)).await;
    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let joined = token(&join_call(&mut bob.0, "end-relay").await).expect("visitor token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(
        &app,
        "participant_joined",
        &full_jid(&bob.0),
        &joined.attributes,
    )
    .await;
    assert!(matches!(
        hang_up(&mut bob, "end-relay", None).await,
        Iq::Result { .. }
    ));
    room_finished(&app).await;

    assert_forbidden(&services(&mut bob, MIXER).await);
}

#[tokio::test]
async fn stun_only_requests_need_an_admission_and_share_the_turn_budget() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.client("alice").await);
    // A client with no call can still discover its server domain's relay.
    assert_turn(
        &services(&mut alice, "example.com").await,
        "example.com",
        "turn.example.test",
        "3478",
    );

    let stun = Element::builder("services", NS_EXT_DISCO)
        .attr(attr!("type"), "stun")
        .build();
    // The budget is ten requests, and the server domain took one.
    for _ in 0..9 {
        assert_forbidden(&alice.iq("get", MIXER, "stun", stun.clone()).await);
    }

    let limited = alice.iq("get", MIXER, "stun-limited", stun).await;
    assert_eq!(condition(&limited), Some("policy-violation"), "{limited:?}");
    let error = limited
        .get_child("error", JABBER_CLIENT)
        .expect("stanza error");
    assert_eq!(error.attr("type"), Some("cancel"));
}

#[tokio::test]
async fn a_credentials_request_uses_the_same_admission_rule() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator().await);
    let query = Element::builder("credentials", NS_EXT_DISCO)
        .append(
            Element::builder("service", NS_EXT_DISCO)
                .attr(attr!("host"), "turn.example.test")
                .attr(attr!("type"), "turn")
                .attr(attr!("port"), "3478")
                .build(),
        )
        .build();
    assert_forbidden(
        &alice
            .iq("get", MIXER, "before-admission", query.clone())
            .await,
    );

    join_call(&mut alice.0, "credentials-relay").await;
    let reply = alice.iq("get", MIXER, "credentials", query).await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let credentials = reply
        .get_child("credentials", NS_EXT_DISCO)
        .expect("credentials");
    let service = credentials
        .get_child("service", NS_EXT_DISCO)
        .expect("TURN service");
    assert_eq!(service.attr("host"), Some("turn.example.test"));
    assert_eq!(service.attr("type"), Some("turn"));
    assert_eq!(service.attr("port"), Some("3478"));
    assert!(service.attr("username").is_some());
    assert!(service.attr("password").is_some());
}

#[tokio::test]
async fn a_mixer_resource_refuses_local_and_visitor_requests() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.creator_with_waiting_room_off().await);
    join_call(&mut alice.0, "bare-relay").await;
    let mut bob = bob_in_call(&visit).await;

    for client in [&mut alice, &mut bob] {
        let reply = services(client, "calls.example.com/mixer").await;
        assert_eq!(condition(&reply), Some("service-unavailable"), "{reply:?}");
    }
}

#[tokio::test]
async fn the_mixer_advertises_extdisco_to_local_accounts_and_visitors() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.client("alice").await);
    let mut bob = visit.visitor("bob").await;

    for client in [&mut alice, &mut bob] {
        let query = Element::builder("query", DISCO_INFO_NS).build();
        let reply = client.iq("get", MIXER, "relay-info", query).await;
        let info = reply.get_child("query", DISCO_INFO_NS).expect("disco info");
        assert!(info
            .children()
            .any(|feature| feature.is("feature", DISCO_INFO_NS)
                && feature.attr("var") == Some(NS_EXT_DISCO)));
    }
}

fn assert_forbidden(reply: &Element) {
    assert_eq!(condition(reply), Some("forbidden"), "{reply:?}");
    assert!(reply.children().all(|child| child.ns() != NS_EXT_DISCO));
}

fn expiry(service: &Element) -> i64 {
    chrono::DateTime::parse_from_rfc3339(service.attr("expires").expect("expiry"))
        .expect("RFC 3339 expiry")
        .timestamp()
}

#[tokio::test]
async fn a_direct_caller_gets_turn_only_once_the_call_is_accepted() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut alice = Client(visit.fixture.client("alice").await);
    let mut bob = Client(visit.fixture.client("bob").await);
    let alice_jid = full_jid(&alice.0);
    let bob_jid = full_jid(&bob.0);

    send_direct_jingle(
        &mut alice,
        &mut bob,
        &alice_jid,
        &bob_jid,
        Action::SessionInitiate,
        "session-initiate",
    )
    .await;
    // The invitation carries Bob's join token. Alice has none yet.
    assert_forbidden(&services(&mut alice, MIXER).await);
    assert_shared_turn(&services(&mut bob, MIXER).await);

    send_direct_jingle(
        &mut bob,
        &mut alice,
        &bob_jid,
        &alice_jid,
        Action::SessionAccept,
        "session-accept",
    )
    .await;

    for client in [&mut alice, &mut bob] {
        assert_shared_turn(&services(client, MIXER).await);
    }
}

async fn send_direct_jingle(
    sender: &mut Client,
    recipient: &mut Client,
    from: &jid::FullJid,
    to: &jid::FullJid,
    action: Action,
    wire_action: &str,
) {
    let request = jingle_iq(from, to.clone().into(), "direct-relay", action, None);
    sender.send(request.into()).await;
    recipient
        .receives(ARRIVES, |stanza| {
            stanza.get_child("jingle", NS_JINGLE).is_some_and(|jingle| {
                jingle.attr("action") == Some(wire_action)
                    && jingle.attr("sid") == Some("direct-relay")
            })
        })
        .await
        .expect("forwarded Jingle");
}

#[tokio::test]
async fn a_visitors_turn_comes_from_the_bound_dedicated_sfu_even_while_draining() {
    let secrets = tempfile::tempdir().expect("tenant secrets dir");
    let home_secrets = secrets.path().join(HOME);
    std::fs::create_dir(&home_secrets).expect("home tenant secrets");
    std::fs::write(home_secrets.join("api-secret"), SECRET).expect("home API secret");
    std::fs::write(home_secrets.join("turn-secret"), "home-turn-secret").expect("home TURN secret");
    let home = dedicated(
        HOME,
        "wss://livekit-home.example.test",
        "turn.home.example.test",
        3480,
        1800,
    );
    let visit = Visit::with_home(
        &owner(true, true),
        home,
        MultiTenantConfig {
            tenant_secrets_dir: Some(secrets.path().to_path_buf()),
            ..MultiTenantConfig::default()
        },
    )
    .await;

    let (_, authority) = visit
        .fixture
        .manager
        .authorities()
        .await
        .into_iter()
        .find(|(tenant_id, _)| tenant_id.as_str() == OWNER)
        .expect("room owner's binding authority");
    let settings = dedicated(
        OWNER,
        "wss://livekit-owner.example.test",
        "turn.owner.example.test",
        3479,
        7200,
    );
    let descriptor = ProviderDescriptor::dedicated(
        &settings
            .calls
            .expect("call settings")
            .sfu
            .expect("dedicated settings"),
    )
    .expect("dedicated descriptor");
    let secret = ApiSecret::from_text(SECRET).expect("test API secret");
    let provider = Arc::new(TenantSfu::new(Arc::new(LiveKitSfu::with_admin(
        SfuConfig {
            api_key: ApiKey::new(descriptor.api_key()),
            api_secret: secret.clone(),
            webhook_api_key: None,
            webhook_secret: secret,
            ws_url: descriptor.endpoint().clone(),
            turn_host: TurnHost::new("turn.owner.example.test"),
            turn_tls_port: 5349,
            turn_udp_port: 3479,
            turn_shared_secret: TurnSharedSecret::from_text("owner-turn-secret"),
            token_ttl: chrono::Duration::seconds(600),
            turn_ttl: chrono::Duration::seconds(7200),
        },
        Arc::new(CountingAdmin::default()),
    ))));
    let now = waddle_server::time::now_ms();
    authority
        .select_current(Some((&descriptor, provider)), now, now + 60_000)
        .await
        .expect("tenant selects its dedicated fake SFU");

    let _alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    join_call(&mut bob.0, "visit").await;
    assert_turn(
        &services(&mut bob, HOME).await,
        HOME,
        "turn.home.example.test",
        "3480",
    );
    assert_owner_relay(&mut bob).await;

    authority
        .select_current(None, now, now + 60_000)
        .await
        .expect("dedicated SFU starts draining");
    assert_owner_relay(&mut bob).await;
}

fn dedicated(domain: &str, endpoint: &str, turn: &str, port: u16, ttl: u32) -> TenantManifestSpec {
    serde_json::from_value(serde_json::json!({
        "tenantId": domain,
        "admins": [],
        "hostnames": [domain],
        "calls": {"enabled": true, "sfu": {
            "wsUrl": endpoint,
            "apiKey": format!("api-{domain}"),
            "apiSecretFile": "api-secret",
            "turnHost": turn,
            "turnTlsPort": 5349,
            "turnUdpPort": port,
            "turnSharedSecretFile": "turn-secret",
            "turnTtlSeconds": ttl
        }},
    }))
    .expect("dedicated manifest")
}

async fn assert_owner_relay(client: &mut Client) {
    let before = chrono::Utc::now().timestamp();
    let response = services(client, MIXER).await;
    let after = chrono::Utc::now().timestamp();
    let turn = assert_turn(&response, MIXER, "turn.owner.example.test", "3479");
    assert!((before + 7200..=after + 7200).contains(&expiry(turn)));
    let turns = response
        .get_child("services", NS_EXT_DISCO)
        .expect("services")
        .children()
        .find(|service| service.attr("type") == Some("turns"))
        .expect("TURN over TLS service");
    assert_eq!(turns.attr("host"), Some("turn.owner.example.test"));
    assert_eq!(turns.attr("port"), Some("5349"));
}
