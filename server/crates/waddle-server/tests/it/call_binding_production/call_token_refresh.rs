//! `urn:waddle:call-token:0` (#3721): a party of a live 1:1 call that left
//! LiveKit, as a page reload does, rejoins with a fresh token and is not
//! ejected; the token it held before is.

use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use minidom::Element;
use waddle_server::call_binding::{CallBinding, CallBindingStore};
use waddle_server::db::Database;
use waddle_server::test_support::{
    dispatch_bound_iq, livekit_application_router, register_test_connection, reload_tenants,
    seed_local_account, websocket_state_with_durable_calls, WebSocketState,
};
use waddle_sfu::{CallId, Identity, Jti, TenantSfu};
use waddle_xmpp::registry::OutboundStanza;
use waddle_xmpp_core::waddle_call_token::CallTokenRefresh;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::{Action, Jingle, SessionId};

use super::{
    assert_forwarded_bound_token, call_id, deliver_audit_webhook, jingle_iq, manifest, provider,
    SECRET, SHARED_PROVIDER,
};

#[derive(serde::Deserialize)]
struct Claims {
    jti: String,
    attributes: serde_json::Value,
}

fn claims(jwt: &str) -> Claims {
    jsonwebtoken::decode::<Claims>(
        jwt,
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    )
    .expect("verify token")
    .claims
}

fn token_of(transport_parent: &Element) -> Option<String> {
    transport_parent
        .children()
        .find(|child| child.name() == "transport")
        .and_then(|transport| transport.children().find(|child| child.name() == "token"))
        .map(Element::text)
}

/// The token the server puts in `request` as it forwards it to `to`.
async fn forwarded_jwt(
    state: &WebSocketState,
    from: &FullJid,
    to: &FullJid,
    request: Iq,
) -> String {
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<OutboundStanza>(8);
    let _owner = register_test_connection(state, to, sender).await;
    let receive = async {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let sent = receiver.recv().await.expect("peer connection open");
                if let waddle_xmpp::Stanza::Iq(iq) = sent.stanza {
                    if matches!(*iq, Iq::Set { .. }) {
                        break Element::from(*iq);
                    }
                }
            }
        })
        .await
        .expect("peer receives the Jingle IQ")
    };
    let (_, forwarded) = tokio::join!(dispatch_bound_iq(state, from, request), receive);
    let content = forwarded
        .children()
        .find(|child| child.name() == "jingle")
        .and_then(|jingle| jingle.children().find(|child| child.name() == "content"))
        .expect("forwarded content");
    token_of(content).expect("forwarded join token")
}

fn refresh_request(sid: &str, peer: &FullJid) -> Iq {
    Iq::Set {
        from: None,
        to: Some("example.com".parse().expect("server")),
        id: "refresh".to_owned(),
        payload: Element::from(&CallTokenRefresh {
            sid: SessionId(sid.to_owned()),
            peer: peer.clone(),
        }),
    }
}

/// The reply to a refresh: its token, or its error condition.
fn reply(frames: &[String]) -> Result<String, String> {
    let iq = frames
        .iter()
        .filter_map(|frame| frame.parse::<Element>().ok())
        .find(|element| element.name() == "iq" && element.attr("id") == Some("refresh"))
        .expect("refresh reply");
    match iq.attr("type") {
        Some("result") => Ok(token_of(&iq).expect("issued transport")),
        _ => Err(iq
            .get_child("error", "jabber:client")
            .and_then(|error| error.children().next())
            .map(|condition| condition.name().to_owned())
            .unwrap_or_default()),
    }
}

fn media_event(
    event: &str,
    event_id: &str,
    call: &CallId,
    who: &FullJid,
    participant_sid: &str,
    attributes: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "event": event,
        "id": event_id,
        "createdAt": chrono::Utc::now().timestamp().to_string(),
        "room": {"name": call.as_str(), "sid": "RM_reload"},
        "participant": {"identity": who.as_str(), "sid": participant_sid, "attributes": attributes}
    })
}

fn alice_media(
    event: &str,
    event_id: &str,
    call: &CallId,
    alice: &FullJid,
    binding: &CallBinding,
) -> serde_json::Value {
    let attributes =
        serde_json::json!({"waddle.call_binding_id": binding.id.as_uuid().to_string()});
    media_event(event, event_id, call, alice, "PA_alice", &attributes)
}

/// Removals owed for `who` because it joined with a revoked credential.
async fn owed_ejects(db: &Database, binding: &CallBinding, who: &FullJid) -> i64 {
    let connection = db.guard().await.expect("tenant DB");
    let mut rows = connection
        .query(
            "SELECT COUNT(*) FROM call_teardown_outbox WHERE binding_id = ? AND identity = ? \
             AND observed_revocation = 1",
            (
                binding.id.to_string(),
                Identity::from_jid(who.clone()).as_livekit_identity(),
            ),
        )
        .await
        .expect("outbox query");
    rows.next()
        .await
        .expect("count row")
        .expect("count")
        .get(0)
        .expect("count value")
}

struct Call {
    state: Arc<WebSocketState>,
    provider: Arc<TenantSfu>,
    database: Database,
    app: axum::Router,
    binding: CallBinding,
    call: CallId,
    alice: FullJid,
    bob: FullJid,
    /// The token bob held when the session was set up.
    bob_claims: Claims,
}

const SID: &str = "reload-direct-call";

/// Alice calls bob and bob answers; then bob's page reloads: it leaves
/// LiveKit and sends nothing else.
async fn a_call_bob_left() -> Call {
    let (descriptor, provider, _) = provider();
    let (state, database, _) = websocket_state_with_durable_calls(
        descriptor,
        Arc::clone(&provider),
        &manifest(true),
        None,
    )
    .await;
    state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&state));
    for account in ["alice", "bob", "carol"] {
        seed_local_account(&state, account).await;
    }
    let store = CallBindingStore::new(database.clone());
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("bob");
    let call = call_id(SID);
    let bob_jwt = forwarded_jwt(
        &state,
        &alice,
        &bob,
        jingle_iq(
            &alice,
            bob.clone().into(),
            SID,
            Action::SessionInitiate,
            None,
        ),
    )
    .await;
    let binding = assert_forwarded_bound_token(
        &state,
        &store,
        &bob,
        &alice,
        jingle_iq(&bob, alice.clone().into(), SID, Action::SessionAccept, None),
        &call,
        SHARED_PROVIDER,
    )
    .await;
    let binding = store
        .binding(binding)
        .await
        .expect("binding lookup")
        .expect("binding");
    let bob_claims = claims(&bob_jwt);
    // Alice stays in the call throughout.
    assert_eq!(
        deliver_audit_webhook(
            &app,
            alice_media(
                "participant_joined",
                "EV_alice_join",
                &call,
                &alice,
                &binding
            )
        )
        .await,
        axum::http::StatusCode::OK
    );
    for (event, id) in [
        ("participant_joined", "EV_bob_join"),
        ("participant_left", "EV_bob_reload"),
    ] {
        assert_eq!(
            deliver_audit_webhook(
                &app,
                media_event(
                    event,
                    id,
                    &call,
                    &bob,
                    "PA_bob_before",
                    &bob_claims.attributes
                )
            )
            .await,
            axum::http::StatusCode::OK
        );
    }
    assert!(
        provider
            .service
            .is_revoked(&Jti::from_claim(&bob_claims.jti)),
        "leaving LiveKit revokes the token bob held"
    );
    Call {
        state,
        provider,
        database,
        app,
        binding,
        call,
        alice,
        bob,
        bob_claims,
    }
}

#[tokio::test]
async fn a_party_that_left_livekit_rejoins_with_a_fresh_token() {
    let call = a_call_bob_left().await;
    let fresh =
        reply(&dispatch_bound_iq(&call.state, &call.bob, refresh_request(SID, &call.alice)).await)
            .expect("bob gets a fresh token");
    let fresh = claims(&fresh);
    assert_ne!(fresh.jti, call.bob_claims.jti);
    assert!(!call
        .provider
        .service
        .is_revoked(&Jti::from_claim(&fresh.jti)));
    assert_eq!(
        fresh.attributes["waddle.call_binding_id"],
        call.bob_claims.attributes["waddle.call_binding_id"],
        "the fresh token is for the same call binding"
    );
    let bob_identity = Identity::from_jid(call.bob.clone());
    assert!(call
        .provider
        .service
        .direct_call_parties(&call.call)
        .contains(&bob_identity));

    assert_eq!(
        deliver_audit_webhook(
            &call.app,
            media_event(
                "participant_joined",
                "EV_bob_rejoin",
                &call.call,
                &call.bob,
                "PA_bob_after",
                &fresh.attributes
            )
        )
        .await,
        axum::http::StatusCode::OK
    );
    assert!(call
        .provider
        .service
        .has_call_participant(&call.call, &bob_identity));
    assert_eq!(
        owed_ejects(&call.database, &call.binding, &call.bob).await,
        0
    );
}

/// The premise of #3721: the token cached before the reload is ejected.
#[tokio::test]
async fn a_rejoin_with_the_token_held_before_leaving_is_ejected() {
    let call = a_call_bob_left().await;
    assert_eq!(
        deliver_audit_webhook(
            &call.app,
            media_event(
                "participant_joined",
                "EV_bob_stale_rejoin",
                &call.call,
                &call.bob,
                "PA_bob_after",
                &call.bob_claims.attributes
            )
        )
        .await,
        axum::http::StatusCode::OK
    );
    assert_eq!(
        owed_ejects(&call.database, &call.binding, &call.bob).await,
        1
    );
}

#[tokio::test]
async fn a_refresh_is_refused_once_the_provider_drain_is_due() {
    // The binding is still live, but the durable admission that publishes
    // a Jingle token refuses a provider past its drain deadline; the
    // refresh is admitted in that same command.
    let call = a_call_bob_left().await;
    reload_tenants(&call.state, &[manifest(false)]);
    let manager = call
        .state
        .deps
        .app_state
        .call_binding_manager()
        .expect("durable calls");
    manager
        .refresh()
        .await
        .expect("begin draining the shared SFU");
    call.database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_sfu_providers SET drain_deadline_ms=created_at_ms \
             WHERE provider_id=? AND state='draining'",
            waddle_server::db_params![call.binding.provider_id.to_string()],
        )
        .await
        .expect("advance drain deadline");
    assert_eq!(
        reply(&dispatch_bound_iq(&call.state, &call.bob, refresh_request(SID, &call.alice)).await),
        Err("service-unavailable".to_owned())
    );
}

#[tokio::test]
async fn a_refresh_waits_while_the_previous_connection_is_in_the_call() {
    // LiveKit would report that connection's departure after the mint, and
    // a departure revokes every token minted before it.
    let call = a_call_bob_left().await;
    let fresh =
        reply(&dispatch_bound_iq(&call.state, &call.bob, refresh_request(SID, &call.alice)).await)
            .expect("bob gets a fresh token");
    // The rejoin comes after the reload's leave, not in the same second.
    let mut rejoin = media_event(
        "participant_joined",
        "EV_bob_back",
        &call.call,
        &call.bob,
        "PA_bob_back",
        &claims(&fresh).attributes,
    );
    rejoin["createdAt"] = (chrono::Utc::now().timestamp() + 2).to_string().into();
    assert_eq!(
        deliver_audit_webhook(&call.app, rejoin).await,
        axum::http::StatusCode::OK
    );
    // Bob reloads again while that connection lingers in LiveKit.
    assert_eq!(
        reply(&dispatch_bound_iq(&call.state, &call.bob, refresh_request(SID, &call.alice)).await),
        Err("service-unavailable".to_owned())
    );
}

#[tokio::test]
async fn only_a_party_of_a_live_session_gets_a_token() {
    let call = a_call_bob_left().await;
    let carol: FullJid = "carol@example.com/web".parse().expect("carol");
    let alice_phone: FullJid = "alice@example.com/phone".parse().expect("alice phone");
    for (from, peer, sid) in [
        (&carol, &call.alice, SID),
        (&call.bob, &alice_phone, SID),
        (&call.bob, &call.alice, "another-session"),
        // Alice, who is in the call, cannot name herself as the peer.
        (&call.alice, &call.alice, SID),
    ] {
        assert_eq!(
            reply(&dispatch_bound_iq(&call.state, from, refresh_request(sid, peer)).await),
            Err("item-not-found".to_owned()),
            "{from} asking about {peer} in {sid}"
        );
    }

    // Once alice hangs up and leaves the media, the session is over for bob
    // too, though the binding ends only when LiveKit closes the room.
    let hang_up = Iq::Set {
        from: None,
        to: Some(call.bob.clone().into()),
        id: "hang-up".to_owned(),
        payload: Jingle::new(Action::SessionTerminate, SessionId(SID.to_owned())).into(),
    };
    dispatch_bound_iq(&call.state, &call.alice, hang_up).await;
    assert_eq!(
        deliver_audit_webhook(
            &call.app,
            alice_media(
                "participant_left",
                "EV_alice_leave",
                &call.call,
                &call.alice,
                &call.binding
            )
        )
        .await,
        axum::http::StatusCode::OK
    );
    assert_eq!(
        reply(&dispatch_bound_iq(&call.state, &call.bob, refresh_request(SID, &call.alice)).await),
        Err("item-not-found".to_owned())
    );
}
