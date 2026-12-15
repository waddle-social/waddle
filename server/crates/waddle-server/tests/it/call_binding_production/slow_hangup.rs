//! XEP-0166 and XEP-0272 termination when persistence exceeds the IQ wait.

use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use minidom::Element;
use tokio::sync::{mpsc, Semaphore};
use tokio::time::timeout;
use waddle_server::call_binding::CallBindingStore;
use waddle_server::test_support::{
    bind_admin_notifications, dispatch_bound_iq, make_deployment_owner, register_test_connection,
    seed_local_account, websocket_state_with_durable_calls, DurableCallTestConnection,
    WebSocketState,
};
use waddle_sfu::{TeardownFailureSink, TeardownPersistenceOutcome};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::{Creator, Muji, MujiContent};
use waddle_xmpp::Stanza;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jingle::Action;

use super::{
    assert_forwarded_bound_token, call_id, jingle_iq, join_and_unlock_room, manifest,
    provider_with_sink, SHARED_PROVIDER,
};

async fn delayed_writer() -> (Arc<WebSocketState>, CallBindingStore, Arc<Semaphore>) {
    let gate = Arc::new(Semaphore::new(0));
    let writer = Arc::clone(&gate);
    let sink: TeardownFailureSink = Arc::new(move |_| {
        let writer = Arc::clone(&writer);
        Box::pin(async move {
            writer.acquire().await.expect("writer").forget();
            TeardownPersistenceOutcome::Persisted
        })
    });
    let (descriptor, provider, _) = provider_with_sink(Some(sink));
    let (state, db, _) =
        websocket_state_with_durable_calls(descriptor, provider, &manifest(true), None).await;
    bind_admin_notifications(&state);
    seed_local_account(&state, "alice").await;
    (state, CallBindingStore::new(db), gate)
}

#[tokio::test]
async fn xep0166_slow_hangup_routes_once_after_commit_without_a_timeout_error() {
    let (state, store, gate) = delayed_writer().await;
    seed_local_account(&state, "bob").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("Alice");
    let bob: FullJid = "bob@example.com/web".parse().expect("Bob");
    let sid = "delayed-direct";
    let call = call_id(sid);
    for (from, to, action) in [
        (&alice, &bob, Action::SessionInitiate),
        (&bob, &alice, Action::SessionAccept),
    ] {
        assert_forwarded_bound_token(
            &state,
            &store,
            from,
            to,
            jingle_iq(from, to.clone().into(), sid, action, None),
            &call,
            SHARED_PROVIDER,
        )
        .await;
    }
    let (tx, mut peer) = mpsc::channel(8);
    register_test_connection(&state, &bob, tx).await;
    let terminate = jingle_iq(
        &alice,
        bob.clone().into(),
        sid,
        Action::SessionTerminate,
        None,
    );
    let id = terminate.id().to_owned();
    let frames = timeout(
        Duration::from_secs(10),
        dispatch_bound_iq(&state, &alice, terminate),
    )
    .await
    .expect("the writer must not stall the socket");
    assert!(
        frames.is_empty(),
        "only the peer answers this request: {frames:?}"
    );
    assert!(peer.try_recv().is_err(), "nothing forwarded before commit");
    gate.add_permits(3);
    let forwarded = timeout(Duration::from_secs(3), peer.recv())
        .await
        .expect("delayed delivery")
        .expect("peer still connected");
    let Stanza::Iq(iq) = forwarded.stanza else {
        panic!("expected Jingle IQ")
    };
    assert_eq!(iq.id(), id);
    assert_eq!(iq.from(), Some(&alice.into()));
    assert!(
        matches!(*iq, Iq::Set { payload, .. } if payload.attr("action") == Some("session-terminate") && payload.attr("sid") == Some(sid))
    );
    assert!(peer.try_recv().is_err());
}

#[tokio::test]
async fn xep0272_slow_hangup_clears_presence_after_the_socket_wait_ends() {
    let (state, _, gate) = delayed_writer().await;
    make_deployment_owner(&state, "alice").await;
    let alice: FullJid = "alice@example.com/web".parse().expect("Alice");
    let room: jid::BareJid = "delayed@muc.example.com".parse().expect("room");
    let mut connection = DurableCallTestConnection::bind(Arc::clone(&state), alice.clone()).await;
    join_and_unlock_room(&state, &mut connection, &alice, &room).await;
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("registry")
        .expect("room actor");
    for muji in [
        Muji::preparing(),
        Muji::with_contents(vec![MujiContent::new(
            "audio",
            Creator::Initiator,
            MediaKind::Audio,
        )]),
    ] {
        let presence = Element::builder("presence", waddle_xmpp::ns::JABBER_CLIENT)
            .attr(
                minidom::rxml::xml_ncname!("to").to_owned(),
                format!("{room}/alice"),
            )
            .append(muji.to_element())
            .build();
        connection.dispatch(presence).await;
    }
    let mixer: jid::Jid = "calls.example.com".parse().expect("mixer");
    let sid = "delayed-room";
    let initiate = jingle_iq(
        &alice,
        mixer.clone(),
        sid,
        Action::SessionInitiate,
        Some(room.as_str()),
    );
    let frames = connection.dispatch(initiate.into()).await;
    assert!(
        frames.iter().any(|f| f.contains("session-accept")),
        "{frames:?}"
    );
    let terminate =
        jingle_iq(&alice, mixer, sid, Action::SessionTerminate, None).with_id("leave-room".into());
    let frames = timeout(
        Duration::from_secs(10),
        connection.dispatch(terminate.into()),
    )
    .await
    .expect("bounded IQ wait");
    assert!(frames.is_empty(), "no premature response: {frames:?}");
    assert!(actor
        .ask(GetSnapshot)
        .await
        .expect("before commit")
        .room
        .muji_for_session("alice", &alice)
        .is_some());
    gate.add_permits(2);
    let reply = timeout(Duration::from_secs(3), async {
        while let Some(stanza) = connection.recv().await {
            if let Stanza::Iq(iq) = stanza {
                if iq.id() == "leave-room" {
                    return *iq;
                }
            }
        }
        panic!("sender socket closed before the delayed IQ result")
    })
    .await
    .expect("the mixer must acknowledge after commit");
    assert!(matches!(reply, Iq::Result { payload: None, .. }));
    let snapshot = actor.ask(GetSnapshot).await.expect("after commit");
    assert!(snapshot.room.muji_for_session("alice", &alice).is_none());
}
