use super::{
    chat_msg, coordinator_for, detached_dm_session, drain_inbound, interpret, jid,
    pipelined_dispatcher, register_into_both_tiers, Arc, BlockingStorage, CarbonKind,
    ConnectionRegistry, Deps, InMemorySmSessionRegistry, IngressEffectIntent, OutboundEvent,
    Stanza,
};
use crate::ingress::IngressEffectCapture;
use kameo::actor::Spawn;
use waddle_xmpp::stream_management::SmSessionRegistry;

struct RecipientCarbonPlanGate {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl BlockingStorage for RecipientCarbonPlanGate {
    async fn list_blocked_jids(
        &self,
        _user: &jid::BareJid,
    ) -> Result<Vec<jid::BareJid>, waddle_xmpp::xep::xep0191::BlockingStorageError> {
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(Vec::new())
    }
}

async fn headless_carbon_audience(existing_carbon: bool) {
    use super::super::effects::delivery::ExternalDeliveryEffect;
    use super::super::effects::{Effect, ExternalEffect, PlanSink};
    let registry = ConnectionRegistry::new();
    let users = waddle_xmpp::registry::UserRegistryActor::spawn(
        waddle_xmpp::registry::UserRegistryActor::new(),
    );
    let existing: jid::FullJid = "bob@example.com/negative"
        .parse()
        .expect("valid existing recipient resource JID");
    let late: jid::FullJid = "bob@example.com/late"
        .parse()
        .expect("valid late recipient resource JID");
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    register_into_both_tiers(&registry, &users, &existing, sender).await;
    registry.set_carbons_enabled(&existing, existing_carbon);
    registry.update_presence(&existing, true, -1);
    let coordinator = coordinator_for(&registry).await;
    // An offline-path recipient is a local account.
    crate::server::routes::websocket::test_state::seed_local_account(&coordinator, "bob").await;
    let gate = Arc::new(RecipientCarbonPlanGate {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    let blocking: Arc<dyn BlockingStorage> = gate.clone();
    let dispatcher = pipelined_dispatcher();
    let sink = PlanSink::new();
    let capture = IngressEffectCapture::new();
    let mut deps = Deps::new(&registry, "example.com");
    deps.user_registry = Some(&users);
    deps.message_dispatcher = Some(&dispatcher);
    deps.blocking_storage = Some(&blocking);
    deps.effects = &sink;
    deps.ingress_effect_capture = Some(capture.clone());
    deps.web_socket_state = Some(&coordinator);
    let plan = interpret(
        vec![OutboundEvent::RouteToConnection {
            jid: jid("bob@example.com"),
            stanza: Box::new(Stanza::Message(chat_msg(
                jid("alice@example.com/web"),
                jid("bob@example.com"),
                "frozen audience",
            ))),
            call_setup: None,
        }],
        &deps,
    );
    let bind_late = async {
        gate.entered.notified().await;
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        register_into_both_tiers(&registry, &users, &late, sender).await;
        registry.set_carbons_enabled(&late, true);
        crate::server::routes::websocket::test_bindings::sync_registry_bindings(
            &coordinator,
            &registry,
        )
        .await;
        gate.resume.notify_one();
        receiver
    };
    let (_, mut late_receiver) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(plan, bind_late)
    })
    .await
    .expect("recipient pass finishes after inventory race");
    let targets: Vec<_> = capture
        .snapshot()
        .intents
        .into_iter()
        .filter_map(|intent| match intent {
            IngressEffectIntent::Carbons {
                carbon_recipients,
                kind: CarbonKind::Received,
                ..
            } => Some(carbon_recipients),
            _ => None,
        })
        .flatten()
        .collect();
    let expected = if existing_carbon {
        vec![existing]
    } else {
        Vec::new()
    };
    assert_eq!(
        targets, expected,
        "negative priority remains carbon-eligible; late bind cannot expand the frozen audience"
    );
    let (planned, _) = sink.take();
    let effect_targets: Vec<_> = planned
        .iter()
        .filter_map(|effect| match &effect.effect {
            Effect::External(ExternalEffect::Delivery(ExternalDeliveryEffect::Carbons {
                recipient,
                ..
            })) => Some(recipient.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(effect_targets, expected);
    assert!(
        late_receiver.try_recv().is_err(),
        "planning has no wire effects"
    );
}

#[tokio::test]
async fn xep_0280_headless_planning_keeps_the_initial_carbon_audience() {
    headless_carbon_audience(true).await;
}

#[tokio::test]
async fn xep_0280_headless_planning_keeps_an_empty_carbon_audience() {
    headless_carbon_audience(false).await;
}

// -----------------------------------------------------------------
// XEP-0280 — SendCarbons fan-out
// -----------------------------------------------------------------

#[tokio::test]
async fn xep_0280_send_carbons_fans_out_to_other_carbon_enabled_resources() {
    let registry = ConnectionRegistry::new();
    // Owner: alice. Two resources — web (originating, excluded)
    // and phone (carbon-enabled, expected target).
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);
    let (phone_tx, mut phone_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_phone.clone(), phone_tx, true);
    let coordinator = coordinator_for(&registry).await;

    let owner: jid::BareJid = "alice@example.com".parse().expect("bare");
    let original = chat_msg(jid("alice@example.com/web"), jid("bob@example.com"), "hi");
    let events = vec![OutboundEvent::SendCarbons {
        owner,
        message: Box::new(original),
        kind: CarbonKind::Sent,
        exclude: vec![alice_web],
    }];
    let _outcome = interpret(
        events,
        &Deps {
            web_socket_state: Some(&coordinator),
            ..Deps::registry_only(&registry)
        },
    )
    .await;

    // Verify the XEP-0280 <sent xmlns='urn:xmpp:carbons:2'> wrapper and
    // its nested XEP-0297 <forwarded xmlns='urn:xmpp:forward:0'> payload.
    let received = drain_inbound(&mut phone_rx);
    assert_eq!(received.len(), 1, "alice/phone received one carbon");
    let stanza = &received[0].stanza;
    let msg = match stanza {
        Stanza::Message(m) => m,
        other => panic!("expected Message stanza, got {other:?}"),
    };
    let sent = msg
        .payloads
        .iter()
        .find(|p| p.name() == "sent" && p.ns() == "urn:xmpp:carbons:2")
        .expect("carbon must carry <sent xmlns='urn:xmpp:carbons:2'/>");
    assert!(
        sent.children()
            .any(|p| p.name() == "forwarded" && p.ns() == "urn:xmpp:forward:0"),
        "carbon <sent/> must carry <forwarded xmlns='urn:xmpp:forward:0'/>"
    );
}

#[tokio::test]
async fn xep_0280_send_carbons_skips_originating_resource() {
    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let (web_tx, mut web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), web_tx, true);

    let owner: jid::BareJid = "alice@example.com".parse().expect("bare");
    let original = chat_msg(jid("alice@example.com/web"), jid("bob@example.com"), "hi");
    let events = vec![OutboundEvent::SendCarbons {
        owner,
        message: Box::new(original),
        kind: CarbonKind::Sent,
        exclude: vec![alice_web],
    }];
    let _outcome = interpret(events, &Deps::registry_only(&registry)).await;

    // No carbon to alice/web — it's the originating resource.
    let received = drain_inbound(&mut web_rx);
    assert!(received.is_empty(), "originating resource excluded");
}

#[tokio::test]
async fn xep_0280_send_carbons_skips_resources_without_carbons_enabled() {
    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);
    // alice/phone has carbons DISABLED.
    let (phone_tx, mut phone_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_phone.clone(), phone_tx, false);

    let owner: jid::BareJid = "alice@example.com".parse().expect("bare");
    let original = chat_msg(jid("alice@example.com/web"), jid("bob@example.com"), "hi");
    let events = vec![OutboundEvent::SendCarbons {
        owner,
        message: Box::new(original),
        kind: CarbonKind::Sent,
        exclude: vec![alice_web],
    }];
    let _outcome = interpret(events, &Deps::registry_only(&registry)).await;

    let received = drain_inbound(&mut phone_rx);
    assert!(received.is_empty(), "carbons-disabled resource skipped");
}

#[tokio::test]
async fn xep_0280_capture_skips_closed_carbon_targets() {
    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);
    let (phone_tx, phone_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_phone, phone_tx, true);
    drop(phone_rx);

    let capture = IngressEffectCapture::new();
    let deps = Deps::registry_only(&registry).with_ingress_effect_capture(Some(capture.clone()));

    let _ = interpret(
        vec![OutboundEvent::SendCarbons {
            owner: "alice@example.com".parse().expect("owner"),
            message: Box::new(chat_msg(
                jid("alice@example.com/web"),
                jid("bob@example.com"),
                "hi",
            )),
            kind: CarbonKind::Sent,
            exclude: vec![alice_web],
        }],
        &deps,
    )
    .await;

    assert!(
        !capture
            .snapshot()
            .intents
            .iter()
            .any(|intent| { matches!(intent, IngressEffectIntent::Carbons { .. }) }),
        "closed carbon targets must not record a Carbons intent"
    );
}

#[tokio::test]
async fn xep_0280_send_carbons_received_kind_emits_received_envelope() {
    let registry = ConnectionRegistry::new();
    let bob_desk: jid::FullJid = "bob@example.com/desk".parse().expect("jid");
    let bob_phone: jid::FullJid = "bob@example.com/phone".parse().expect("jid");
    let (_desk_tx, _desk_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(bob_desk.clone(), _desk_tx, true);
    let (phone_tx, mut phone_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(bob_phone.clone(), phone_tx, true);
    let coordinator = coordinator_for(&registry).await;

    let owner: jid::BareJid = "bob@example.com".parse().expect("bare");
    let original = chat_msg(jid("alice@example.com/web"), jid("bob@example.com"), "hi");
    let events = vec![OutboundEvent::SendCarbons {
        owner,
        message: Box::new(original),
        kind: CarbonKind::Received,
        exclude: vec![bob_desk],
    }];
    let _outcome = interpret(
        events,
        &Deps {
            web_socket_state: Some(&coordinator),
            ..Deps::registry_only(&registry)
        },
    )
    .await;

    let received = drain_inbound(&mut phone_rx);
    assert_eq!(received.len(), 1);
    let msg = match &received[0].stanza {
        Stanza::Message(m) => m,
        other => panic!("expected Message, got {other:?}"),
    };
    assert!(
        msg.payloads
            .iter()
            .any(|p| p.name() == "received" && p.ns() == "urn:xmpp:carbons:2"),
        "kind=Received emits <received xmlns='urn:xmpp:carbons:2'/>"
    );
}

#[tokio::test]
async fn xep_0280_send_carbons_queues_for_detached_xep_0198_resources() {
    // Regression test for the carbon-fan-out-skipping-detached-SM
    // bug: a XEP-0198-resumable session that briefly disconnected
    // must still receive its carbon copies via
    // record_stanza_for_detached_bound_resource so the queued
    // stanzas replay on resume. Without the detached pass, brief
    // disconnects silently lose carbon history.
    use waddle_xmpp::stream_management::{DetachedSession, SmSessionRegistry};

    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");

    // alice/web: live, originating resource (excluded).
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);

    // alice/phone: detached, carbons-enabled, resumable via SM.
    let sm = Arc::new(InMemorySmSessionRegistry::new());
    let detached = DetachedSession {
        promotion_custody: waddle_xmpp::stream_management::PromotionCaptureCustody::never_claimed(),
        stream_id: "phone-stream-id".to_string(),
        user_id: "alice".to_string(),
        jid: alice_phone.clone(),
        occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
        inbound_count: 0,
        outbound_count: 0,
        last_acked: 0,
        replay_gap_through: None,
        unacked_stanzas: Vec::new(),
        max_resume_time: Some(300),
        detached_at: std::time::Instant::now(),
        carbons_enabled: true,
        roster_interested: false,
        blocklist_interested: false,
        presence_available: false,
        presence_show: None,
        presence_status: None,
        presence_priority: 0,
        presence_payloads: Vec::new(),
        pending_subscribes_flushed: false,
    };
    sm.store_session(detached).await.expect("store session");

    let owner: jid::BareJid = "alice@example.com".parse().expect("bare");
    let original = chat_msg(jid("alice@example.com/web"), jid("bob@example.com"), "hi");
    let deps = Deps {
        dispatch_probe_budget: None,
        ingress_delivery_uow: None,
        ingress_delivery_stop: None,
        #[cfg(test)]
        unwired: &[],
        delivery_execution_context: super::super::DeliveryExecutionContext::Live,
        connection_registry: &registry,
        user_registry: None,
        sm_session_registry: Some(&sm),
        mam_storage: None,
        inbox_storage: None,
        extensions: None,
        room_registry: None,
        web_socket_state: None,
        authenticated_principal: None,
        local_domain: "example.com",
        blocking_storage: None,
        message_dispatcher: None,
        pending_delivery_storage: None,
        ordered_relay_origin: None,
        sfu: None,
        ingress_effect_capture: None,
        direct_route_identity: None,
        host_sender: None,
        host_copy_consumer: None,
        ingress_append_context: None,
        effects: &crate::server::routes::interpret::effects::ImmediateSink,
    };
    let _outcome = interpret(
        vec![OutboundEvent::SendCarbons {
            owner: owner.clone(),
            message: Box::new(original),
            kind: CarbonKind::Sent,
            exclude: vec![alice_web],
        }],
        &deps,
    )
    .await;

    // The detached resource should have a queued carbon ready
    // for resume — peek the session and assert a non-empty
    // outbound replay queue.
    let session = sm
        .peek_session("phone-stream-id")
        .await
        .expect("peek")
        .expect("session present");
    assert!(
        !session.unacked_stanzas.is_empty(),
        "detached SM session must have at least one queued carbon for resume"
    );
}

#[tokio::test]
async fn detached_carbon_delivery_still_queues_with_ingress_capture() {
    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);
    let sm = Arc::new(InMemorySmSessionRegistry::new());
    let mut detached = detached_dm_session("captured-carbon-stream", &alice_phone);
    detached.carbons_enabled = true;
    sm.store_session(detached)
        .await
        .expect("store detached session");
    let capture = IngressEffectCapture::new();
    let deps = Deps {
        dispatch_probe_budget: None,
        ingress_delivery_uow: None,
        ingress_delivery_stop: None,
        #[cfg(test)]
        unwired: &[],
        delivery_execution_context: super::super::DeliveryExecutionContext::Live,
        effects: &crate::server::routes::interpret::effects::ImmediateSink,
        connection_registry: &registry,
        user_registry: None,
        sm_session_registry: Some(&sm),
        mam_storage: None,
        inbox_storage: None,
        extensions: None,
        room_registry: None,
        web_socket_state: None,
        authenticated_principal: None,
        local_domain: "example.com",
        blocking_storage: None,
        message_dispatcher: None,
        pending_delivery_storage: None,
        ordered_relay_origin: None,
        sfu: None,
        ingress_effect_capture: Some(capture.clone()),
        direct_route_identity: None,
        host_sender: None,
        host_copy_consumer: None,
        ingress_append_context: None,
    };

    let _ = interpret(
        vec![OutboundEvent::SendCarbons {
            owner: "alice@example.com".parse().expect("owner"),
            message: Box::new(chat_msg(
                jid("alice@example.com/web"),
                jid("bob@example.com"),
                "carbon",
            )),
            kind: CarbonKind::Sent,
            exclude: vec![alice_web],
        }],
        &deps,
    )
    .await;

    let session = sm
        .peek_session("captured-carbon-stream")
        .await
        .expect("peek")
        .expect("session present");
    assert_eq!(session.unacked_stanzas.len(), 1);
}

#[tokio::test]
async fn self_dm_and_sent_carbon_to_same_detached_stream_both_queue() {
    let registry = ConnectionRegistry::new();
    let alice_web: jid::FullJid = "alice@example.com/web".parse().expect("jid");
    let alice_phone: jid::FullJid = "alice@example.com/phone".parse().expect("jid");
    let (_web_tx, _web_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(alice_web.clone(), _web_tx, true);

    let sm = Arc::new(InMemorySmSessionRegistry::new());
    let mut detached = detached_dm_session("shared-self-dm-stream", &alice_phone);
    detached.carbons_enabled = true;
    sm.store_session(detached)
        .await
        .expect("store detached session");

    let capture = IngressEffectCapture::new();
    let deps = Deps {
        dispatch_probe_budget: None,
        ingress_delivery_uow: None,
        ingress_delivery_stop: None,
        #[cfg(test)]
        unwired: &[],
        delivery_execution_context: super::super::DeliveryExecutionContext::Live,
        effects: &crate::server::routes::interpret::effects::ImmediateSink,
        connection_registry: &registry,
        user_registry: None,
        sm_session_registry: Some(&sm),
        mam_storage: None,
        inbox_storage: None,
        extensions: None,
        room_registry: None,
        web_socket_state: None,
        authenticated_principal: None,
        local_domain: "example.com",
        blocking_storage: None,
        message_dispatcher: None,
        pending_delivery_storage: None,
        ordered_relay_origin: None,
        sfu: None,
        ingress_effect_capture: Some(capture.clone()),
        direct_route_identity: None,
        host_sender: None,
        host_copy_consumer: None,
        ingress_append_context: None,
    };

    let direct = chat_msg(
        jid("alice@example.com/web"),
        jid("alice@example.com/phone"),
        "self dm",
    );
    let _ = interpret(
        vec![
            OutboundEvent::RouteToConnection {
                jid: jid::Jid::from(alice_phone.clone()),
                stanza: Box::new(Stanza::Message(direct.clone())),
                call_setup: None,
            },
            OutboundEvent::SendCarbons {
                owner: "alice@example.com".parse().expect("owner"),
                message: Box::new(direct),
                kind: CarbonKind::Sent,
                exclude: vec![alice_web],
            },
        ],
        &deps,
    )
    .await;

    let session = sm
        .peek_session("shared-self-dm-stream")
        .await
        .expect("peek")
        .expect("session present");
    assert_eq!(
        session.unacked_stanzas.len(),
        2,
        "direct delivery and its sent carbon must both remain queued"
    );
}

// -----------------------------------------------------------------

#[tokio::test]
async fn xep_0280_closed_middle_resource_preserves_other_carbon_deliveries() {
    use crate::server::routes::interpret::carbons::{
        send_carbons_to_registry_with_capture, CarbonFanoutFailure, CarbonRegistryDeps,
    };
    let registry = ConnectionRegistry::new();
    let owner: jid::BareJid = "alice@example.com".parse().expect("owner");
    let source = owner.with_resource_str("source").expect("source");
    let first = owner.with_resource_str("a-first").expect("first");
    let middle = owner.with_resource_str("b-middle").expect("middle");
    let last = owner.with_resource_str("c-last").expect("last");
    let (first_tx, mut first_rx) = tokio::sync::mpsc::channel(8);
    let (middle_tx, middle_rx) = tokio::sync::mpsc::channel(8);
    let (last_tx, mut last_rx) = tokio::sync::mpsc::channel(8);
    registry.register_with_carbons(first.clone(), first_tx, true);
    registry.register_with_carbons(middle, middle_tx, true);
    registry.register_with_carbons(last.clone(), last_tx, true);
    drop(middle_rx);
    let coordinator = coordinator_for(&registry).await;
    let message = chat_msg(source.clone().into(), jid("bob@example.com"), "hi");
    let incomplete = send_carbons_to_registry_with_capture(
        &registry,
        CarbonRegistryDeps {
            ingress_delivery: None,
            ingress_effect_capture: None,
            sm_session_registry: None,
            web_socket_state: Some(&coordinator),
        },
        owner,
        Box::new(message),
        CarbonKind::Sent,
        vec![source],
    )
    .await
    .expect_err("closed resource leaves incomplete fanout");
    assert_eq!(incomplete.reason, CarbonFanoutFailure::Delivery);
    assert_eq!(incomplete.completed.carbon_recipients, vec![first, last]);
    assert_eq!(drain_inbound(&mut first_rx).len(), 1);
    assert_eq!(drain_inbound(&mut last_rx).len(), 1);
}
