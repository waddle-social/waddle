//! Real Phase B/C detached-delivery fixtures shared with the XEP-0198 suite.
use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
use waddle_server::ingress::effects::{Effect, PlanSuppressionPolicy};
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, ExternalEffect, ImmediateSink, IngressDecision, IngressDecisionClass, IngressSubmission,
    PlannedEffect,
};
use waddle_server::sm_persistence::DatabaseSmPersistence;
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::stream_management::{
    DetachedSession, InMemorySmSessionRegistry, SmSessionRegistry,
};
use waddle_xmpp::Stanza;

use super::ingress_support::IngressFixture;

pub fn resources() -> [FullJid; 3] {
    [
        "juliet@example.com/a",
        "juliet@example.com/b",
        "juliet@example.com/c",
    ]
    .map(|jid| jid.parse().expect("resource JID"))
}

pub async fn attach(sm: &InMemorySmSessionRegistry, jid: &FullJid) {
    sm.store_session(DetachedSession {
        promotion_custody: waddle_xmpp::stream_management::PromotionCaptureCustody::never_claimed(),
        stream_id: jid.to_string(),
        user_id: jid.to_bare().to_string(),
        jid: jid.clone(),
        occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
        inbound_count: 0,
        outbound_count: 0,
        last_acked: 0,
        replay_gap_through: None,
        unacked_stanzas: Vec::new(),
        max_resume_time: Some(300),
        detached_at: std::time::Instant::now(),
        carbons_enabled: false,
        roster_interested: false,
        blocklist_interested: false,
        presence_available: false,
        presence_show: None,
        presence_status: None,
        presence_priority: 0,
        presence_payloads: Vec::new(),
        pending_subscribes_flushed: false,
    })
    .await
    .expect("store detached session");
}

pub fn route(submission: &mut IngressSubmission, fanout: &[FullJid], ordinal: u64) {
    let identity = EffectMessageIdentity::capture_ordinal(ordinal);
    submission
        .plan
        .intents
        .push(IngressEffectIntent::RouteDirect {
            prepared: None,
            recipient: fanout[0].to_bare(),
            fanout: fanout.to_vec(),
            route_identity: identity.clone(),
        });
    submission.plan.plan.push(detached_effect(
        fanout,
        identity,
        submission.plan.sanitized_message.clone(),
    ));
}

pub fn detached_effect(
    targets: &[FullJid],
    identity: EffectMessageIdentity,
    message: xmpp_parsers::message::Message,
) -> PlannedEffect {
    PlannedEffect::new(Effect::External(ExternalEffect::Delivery(
        ExternalDeliveryEffect::QueueDetached {
            route_identity: Some(identity),
            call_setup: None,
            bare: targets[0].to_bare(),
            resources: targets.to_vec(),
            stanza: Box::new(Stanza::Message(message)),
        },
    )))
    .with_suppression(PlanSuppressionPolicy::SenderOnly)
}

pub async fn execute(
    fixture: &IngressFixture,
    decision: &IngressDecision,
    registry: &ConnectionRegistry,
    sm: &Arc<InMemorySmSessionRegistry>,
) {
    let mut deps = Deps::new(registry, "example.com");
    deps.sm_session_registry = Some(sm);
    let report = execute_effects(
        &fixture.uow,
        &fixture.db,
        decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(report.receipt_failures.is_empty(), "{report:?}");
    assert!(report.terminalization_failure.is_none(), "{report:?}");
}

pub async fn queued(sm: &InMemorySmSessionRegistry, jid: &FullJid) -> DetachedSession {
    sm.peek_session(&jid.to_string())
        .await
        .expect("peek session")
        .expect("detached session exists")
}

pub async fn assert_pending(fixture: &IngressFixture, progress: i64, receipts: i64) {
    assert_eq!(fixture.count("ingress_delivery_receipts").await, progress);
    assert_eq!(fixture.count("ingress_effect_receipts").await, receipts);
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        0
    );
}

pub async fn retry_decision(
    fixture: &IngressFixture,
    submission: &IngressSubmission,
) -> IngressDecision {
    let decision = commit_submission(&fixture.uow, submission, 5)
        .await
        .expect("ordinary duplicate commit");
    assert!(decision.class.advances(), "{decision:?}");
    assert_eq!(
        decision.alias,
        waddle_server::ingress::AliasOutcomeClass::Existing
    );
    assert_ne!(decision.class, IngressDecisionClass::Accepted);
    decision
}

fn archived_submission(fixture: &IngressFixture, stamp: &str) -> IngressSubmission {
    use waddle_server::ingress::effects::direct::DurableDirectEffect;
    use waddle_server::ingress::DurableEffect;
    use waddle_xmpp::mam::{ArchiveExpectation, ArchivedMessage};
    use waddle_xmpp_core::xep0359::{add_stanza_id, StanzaId};

    let mut submission = fixture.submission(Some("detached-archive-drift"), "archived canonical");
    let recipient = resources()[0].to_bare();
    for archive in [fixture.principal.bare_jid().clone(), recipient.clone()] {
        let id = format!("{stamp}-{archive}");
        let stanza_id = StanzaId::new(&id, archive.clone().into());
        let mut message =
            ArchivedMessage::for_test(submission.sender.clone().into(), recipient.clone().into());
        message.id = id;
        message.body = Some("archived canonical".to_owned());
        message.message_type = xmpp_parsers::message::MessageType::Chat;
        message.origin_id = submission.digest_input.origin().cloned();
        message.stanza_id = Some(stanza_id.clone());
        submission
            .plan
            .intents
            .push(IngressEffectIntent::ArchiveAuthoritative {
                archive: archive.clone(),
                stanza_id: stanza_id.clone(),
                by: archive.clone(),
                archived_at: message.timestamp,
                ordinal: None,
            });
        submission
            .plan
            .plan
            .push(PlannedEffect::new(Effect::Durable(DurableEffect::Direct(
                DurableDirectEffect::ArchiveDirect {
                    archive: archive.clone(),
                    message: Box::new(message),
                    archive_expectation: ArchiveExpectation::Fresh,
                },
            ))));
        if archive == *fixture.principal.bare_jid() {
            add_stanza_id(&mut submission.plan.sanitized_message, &stanza_id);
        }
    }
    let [a, b, _] = resources();
    route(&mut submission, &[a, b], 1);
    let Some(planned) = submission.plan.plan.last_mut() else {
        panic!("route effect")
    };
    let Effect::External(ExternalEffect::Delivery(ExternalDeliveryEffect::QueueDetached {
        stanza,
        ..
    })) = &mut planned.effect
    else {
        panic!("detached effect")
    };
    let Stanza::Message(message) = stanza.as_mut() else {
        panic!("message")
    };
    // XEP-0313 4.1.1: the recipient copy omits the sender's archive stamp.
    waddle_xmpp_core::xep0359::remove_stanza_ids_by(
        message,
        &fixture.principal.bare_jid().clone().into(),
    );
    add_stanza_id(
        message,
        &StanzaId::new(format!("{stamp}-{recipient}"), recipient.into()),
    );
    submission
}
