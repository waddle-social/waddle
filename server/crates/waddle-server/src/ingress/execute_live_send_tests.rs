//! The live Phase C executor and maintenance share the actual socket fence.
use super::{
    append_count, assert_recovered, build_interpret_deps, commit_submission, direct_submission,
    execute_effects, pass, state_for, store_detached, test_hooks, Arc, Deps, Duration, Effect,
    ExternalDeliveryEffect, ExternalEffect, ImmediateSink, IngressFixture, IngressSubmission,
    MaintenanceCursor, MaintenanceOutcome, RecoveryEnvironment, Stanza, StateEnvironment,
};
use crate::ingress::execute::ExternalOutcome;
use crate::ingress::execute_uow::FAIL_DELIVERY_PROGRESS_TX;
use crate::server::routes::interpret::effects::delivery::PeerDeliveryKind;
use crate::server::routes::websocket::tests as socket_tests;

fn live_submission(
    fixture: &IngressFixture,
    target: &jid::FullJid,
    kind: PeerDeliveryKind,
) -> IngressSubmission {
    let mut submission = direct_submission(fixture, "live-fenced", std::slice::from_ref(target));
    for planned in &mut submission.plan.plan {
        if let Effect::External(ExternalEffect::Delivery(delivery)) = &mut planned.effect {
            let ExternalDeliveryEffect::QueueDetached {
                route_identity,
                stanza,
                ..
            } = delivery
            else {
                panic!("planned direct copy");
            };
            *delivery = ExternalDeliveryEffect::RouteToPeer {
                route_identity: route_identity.clone(),
                jid: target.clone(),
                stanza: stanza.clone(),
                kind,
                call_setup: None,
            };
        }
    }
    submission
}

#[tokio::test]
async fn sqlite_local_only_delivery_cannot_fall_through_to_replacement_socket() {
    let fixture = IngressFixture::sqlite().await;
    let target: jid::FullJid = "juliet@example.com/phone".parse().expect("target");
    let registry = waddle_xmpp::registry::ConnectionRegistry::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    registry.register(target.clone(), sender);
    let submission = live_submission(&fixture, &target, PeerDeliveryKind::DirectFrame);
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("commit");
    let key = decision.message_key.expect("key");
    let gate = crate::ingress::live_delivery::test_hooks::pause_after_start(key, target.clone());
    let mut deps = Deps::new(&registry, "example.com");
    deps.ingress_delivery_uow = Some(fixture.uow.clone());
    deps.ingress_append_context = Some(crate::server::routes::interpret::SmIngressAppendContext {
        message_key: key,
        receipt: decision.route_progress[0].receipt.clone(),
        received_at: None,
        archive_positions: Vec::new(),
        dispatch_stream: None,
        authority: crate::ingress::append_authority::AppendAuthority::Verified,
    });
    let stanza = Stanza::Message(submission.plan.sanitized_message);
    let (replacement_sender, mut replacement_receiver) = tokio::sync::mpsc::channel(1);
    let replace = async {
        tokio::time::timeout(Duration::from_secs(1), gate.wait_until_reached())
            .await
            .expect("captured owner reaches durable start");
        registry.register(target.clone(), replacement_sender);
        gate.release();
    };
    let (outcome, ()) = tokio::join!(
        crate::server::routes::interpret::deliver_direct_to_full_locally(&deps, &target, &stanza),
        replace,
    );
    assert_eq!(
        outcome,
        crate::server::routes::interpret::FullJidDeliveryOutcome::Unavailable
    );
    assert!(receiver.try_recv().is_err(), "captured socket was replaced");
    assert!(
        replacement_receiver.try_recv().is_err(),
        "no raw-registry retry on the new owner"
    );
    assert_eq!(fixture.count("ingress_send_attempts").await, 0);
    drop(deps);
    fixture.close().await;
}
