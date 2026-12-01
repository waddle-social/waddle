use super::{
    execute_effects, proven_receipts, Duration, EffectOutcome, EffectReceiptRepository,
    ExternalDeliveryEffect, ExternalDirectEffect, ExternalEffect, ImmediateSink, Stanza,
};
use crate::ingress::commit::commit_submission;
use crate::ingress::test_support::IngressFixture;
use crate::server::routes::interpret::effects::PlanSink;
use crate::server::routes::interpret::interpret;
use crate::server::routes::websocket::interpret_loop::build_interpret_deps;
use crate::server::routes::websocket::tests as socket_tests;
use std::sync::Arc;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::protocol::OutboundEvent;

async fn socket_state(
    fixture: &IngressFixture,
) -> Arc<crate::server::routes::websocket::WebSocketState> {
    let standalone = socket_tests::create_test_websocket_state().await;
    let pool = crate::db::DatabasePool::try_new(
        crate::db::DatabaseConfig::new(fixture.db.driver(), fixture.db.database_url()),
        crate::db::PoolConfig,
    )
    .await
    .expect("shared database");
    socket_tests::create_test_websocket_state_with_db_pool_and_ingress(
        Arc::new(pool),
        Arc::clone(&standalone.deps.protocol.ingress),
    )
    .await
}

async fn inbox_push_receipt(fixture: IngressFixture, disconnect: bool) {
    let state = socket_state(&fixture).await;
    let resource: jid::FullJid = "juliet@example.com/phone".parse().expect("member");
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    socket_tests::register_test_connection(&state, &resource, tx).await;
    let sender: jid::FullJid = "romeo@example.com/phone".parse().expect("sender");
    let (sender_tx, mut sender_rx) = tokio::sync::mpsc::channel(8);
    socket_tests::register_test_connection(&state, &sender, sender_tx).await;
    socket_tests::create_test_session(&state, "juliet").await;
    use waddle_xmpp::muc::room_actor::{ChangeAffiliation, Join};
    use waddle_xmpp::muc::room_registry_actor::CreateRoom;
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(CreateRoom {
            room_jid: room.clone(),
            waddle_id: "receipts".to_owned(),
            channel_id: "receipts".to_owned(),
            config: Default::default(),
        })
        .await
        .expect("create room");
    for (nick, occupant) in [("romeo", &sender), ("juliet", &resource)] {
        actor
            .ask(ChangeAffiliation {
                jid: occupant.to_bare(),
                affiliation: waddle_xmpp::Affiliation::Member,
            })
            .await
            .expect("member");
        if disconnect && occupant == &resource {
            continue;
        }
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: nick.to_owned(),
                real_jid: occupant.clone(),
                role: waddle_xmpp::Role::Participant,
                affiliation: waddle_xmpp::Affiliation::Member,
            })
            .await
            .expect("join");
    }
    let sink = PlanSink::new();
    let capture = crate::ingress::IngressEffectCapture::new();
    let mut deps =
        build_interpret_deps(&state, None).with_ingress_effect_capture(Some(capture.clone()));
    deps.effects = &sink;
    let mut submission = fixture.submission(None, "groupchat inbox");
    let mut message = submission.plan.sanitized_message.clone();
    message.type_ = xmpp_parsers::message::MessageType::Groupchat;
    message.to = Some(room.clone().into());
    submission.target = waddle_xmpp::ingress::NormalizedTarget::Bare(room.clone());
    submission.digest_input = waddle_xmpp::ingress::DigestInput::from_parsed(
        &message,
        &waddle_xmpp::ingress::DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![room.clone()],
            stanza_lang: None,
        },
    )
    .expect("groupchat digest");
    submission.plan.sanitized_message = message.clone();
    interpret(
        vec![OutboundEvent::DispatchToRoom {
            room,
            message: Box::new(message),
        }],
        &deps,
    )
    .await;
    // Match finish_plan: retain the authoritative room payload before take()
    // clears the local-room execution provenance needed by live acceptance.
    submission.plan.room_canonical_message = sink.room_canonical_message();
    assert!(submission.plan.room_canonical_message.is_some());
    let (plan, execution) = sink.take();
    submission.plan.plan = plan;
    submission.plan.room_execution = execution;
    submission.plan.intents = capture.snapshot().intents;
    assert_eq!(
        submission
            .plan
            .intents
            .iter()
            .filter(|intent| matches!(
                intent,
                IngressEffectIntent::RouteDirect {
                    route_identity: waddle_xmpp::ingress::EffectMessageIdentity::InboxPush(_),
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(rx.try_recv().is_err(), "planning sends nothing");
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit projection");
    let push_index = decision
        .external
        .iter()
        .position(|effect| {
            matches!(
                effect,
                ExternalEffect::Direct(ExternalDirectEffect::PushInboxUpdate {
                    receipt: Some(_),
                    ..
                })
            )
        })
        .expect("planned push");
    assert_eq!(decision.external_receipts[push_index].len(), 1);
    if disconnect {
        state
            .deps
            .protocol
            .connection_registry
            .unregister(&resource);
    }
    deps.effects = &ImmediateSink;
    let mut report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report.receipt_failures.is_empty());
    let mut push_received = false;
    while let Ok(envelope) = rx.try_recv() {
        if let Stanza::Message(message) = envelope.stanza {
            push_received |= message
                .payloads
                .iter()
                .any(|payload| payload.is("push", waddle_xmpp::xep::xep0430::NS_WADDLE_INBOX));
        }
    }
    assert_eq!(
        push_received, !disconnect,
        "only connected members receive inbox pushes"
    );
    assert!(sender_rx.try_recv().is_ok(), "sender receives reflection");
    report
        .complete_frame_obligations(&fixture.uow, &fixture.db, Duration::from_secs(5))
        .await
        .expect("frames delivered");
    let mut receipt_check = fixture.uow.begin().await.expect("receipt check");
    for intent in &submission.plan.intents {
        let key = crate::ingress::durable::receipt_key(intent).expect("intent identity");
        assert!(
            EffectReceiptRepository::contains(
                &mut receipt_check,
                decision.message_key.expect("canonical key"),
                key.kind,
                &key.semantic_identity_hash
            )
            .await
            .expect("receipt lookup"),
            "unreceipted intent: {intent:?}; outcomes: {:?}",
            report.outcomes
        );
    }
    receipt_check
        .commit()
        .await
        .expect("receipt check complete");
    assert_eq!(
        fixture.count("ingress_effect_receipts").await,
        fixture.count("ingress_effect_intents").await
    );
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        1
    );
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_groupchat_inbox_push_receipts_and_terminalizes() {
    inbox_push_receipt(IngressFixture::sqlite().await, false).await;
}

#[test]
fn inbox_push_receipt_requires_every_frozen_resource() {
    let first: jid::FullJid = "juliet@example.com/phone".parse().expect("first");
    let second: jid::FullJid = "juliet@example.com/laptop".parse().expect("second");
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: first.to_bare(),
        fanout: vec![first.clone(), second.clone()],
        route_identity: waddle_xmpp::ingress::EffectMessageIdentity::CaptureOrdinal(5),
    };
    let key = crate::ingress::durable::receipt_key(&intent).expect("key");
    let effect = ExternalEffect::Direct(ExternalDirectEffect::PushInboxUpdate {
        owner: first.to_bare(),
        projection: crate::ingress::effects::ProjectionRef(0),
        receipt: Some(Box::new(intent)),
    });
    assert!(proven_receipts(
        &effect,
        &EffectOutcome::InboxPush(vec![first.clone()]),
        std::slice::from_ref(&key)
    )
    .is_empty());
    assert_eq!(
        proven_receipts(
            &effect,
            &EffectOutcome::InboxPush(vec![first, second]),
            std::slice::from_ref(&key)
        ),
        vec![key]
    );
}

#[tokio::test]
async fn sqlite_groupchat_inbox_push_disconnected_recipient_terminalizes() {
    inbox_push_receipt(IngressFixture::sqlite().await, true).await;
}

#[test]
fn ephemeral_inbox_push_settles_absent_partial_and_complete_audiences() {
    let first: jid::FullJid = "juliet@example.com/phone".parse().expect("first");
    let second: jid::FullJid = "juliet@example.com/laptop".parse().expect("second");
    let intent = IngressEffectIntent::RouteDirect {
        prepared: None,
        recipient: first.to_bare(),
        fanout: vec![first.clone(), second.clone()],
        route_identity: waddle_xmpp::ingress::EffectMessageIdentity::InboxPush(5),
    };
    let key = crate::ingress::durable::receipt_key(&intent).expect("key");
    let effect = ExternalEffect::Direct(ExternalDirectEffect::PushInboxUpdate {
        owner: first.to_bare(),
        projection: crate::ingress::effects::ProjectionRef(0),
        receipt: Some(Box::new(intent)),
    });
    for delivered in [vec![], vec![first.clone()], vec![first, second]] {
        assert_eq!(
            proven_receipts(
                &effect,
                &EffectOutcome::InboxPush(delivered),
                std::slice::from_ref(&key)
            ),
            vec![key.clone()]
        );
    }
    assert!(
        proven_receipts(
            &effect,
            &EffectOutcome::Unavailable,
            std::slice::from_ref(&key)
        )
        .is_empty(),
        "missing projection cannot settle"
    );
}
