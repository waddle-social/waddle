use super::{
    drain_admin_tasks, fixture_config, fixture_identity, fixture_occupancy_session, CallId,
    LiveKitSfu, RecordingAdmin, SessionBinding, SfuService, TeardownDisposition,
};
use crate::{
    CallState, ParticipantRemovalCause, TeardownPersistenceOutcome, TeardownReceipt,
    TeardownResolution,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

fn pending(disposition: TeardownDisposition) -> TeardownReceipt {
    let TeardownDisposition::Pending(receipt) = disposition else {
        panic!("a durable departure must return an awaitable commit receipt");
    };
    receipt
}

#[tokio::test]
async fn explicit_removal_defers_when_the_participant_is_untracked() {
    let call = CallId::try_new("untracked@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    let admin = Arc::new(RecordingAdmin::default());
    let inline = LiveKitSfu::with_admin(fixture_config(), admin.clone());
    let durable = LiveKitSfu::with_admin(fixture_config(), admin.clone())
        .with_teardown_failure_sink(Arc::new(|_| {
            Box::pin(async { TeardownPersistenceOutcome::Persisted })
        }));

    for sfu in [inline, durable] {
        let remove = || {
            sfu.unregister_call_participant_for_removal(
                &call,
                &alice,
                None,
                ParticipantRemovalCause::Moderation,
            )
        };
        assert_eq!(remove(), TeardownDisposition::UntrackedParticipant);
        sfu.register_call_participant(&call, &bob);
        assert_eq!(remove(), TeardownDisposition::UntrackedParticipant);
        assert!(sfu.has_call_participant(&call, &bob));
    }
    drain_admin_tasks().await;
    assert!(admin.remove_snapshot().is_empty());
}

#[tokio::test]
async fn rejected_departure_neither_unregisters_nor_ejects() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>)
        .with_teardown_failure_sink(Arc::new(|_| {
            Box::pin(async { TeardownPersistenceOutcome::Abandoned })
        }));
    let call = CallId::try_new("unavailable@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    let result = pending(sfu.unregister_call_participant(&call, &alice, None))
        .wait()
        .await;
    assert_eq!(result, TeardownResolution::Abandoned);
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(admin.remove_snapshot().is_empty());
    assert!(admin.delete_snapshot().is_empty());
}

#[tokio::test]
async fn rejoining_while_the_writer_is_blocked_preserves_the_new_registration() {
    let admin = Arc::new(RecordingAdmin::default());
    let gate = Arc::new(Semaphore::new(0));
    let sink_gate = Arc::clone(&gate);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |_| {
            let gate = Arc::clone(&sink_gate);
            Box::pin(async move {
                gate.acquire().await.expect("writer").forget();
                TeardownPersistenceOutcome::Persisted
            })
        }));
    let call = CallId::try_new("rejoin@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    let first = SessionBinding::try_new("first").unwrap();
    let next = SessionBinding::try_new("next").unwrap();
    let occupant = fixture_occupancy_session();
    sfu.register_call_participant_with_session(&call, &alice, &first, occupant);
    let receipt = pending(sfu.unregister_call_participant(&call, &alice, None));
    let duplicate = pending(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(receipt, duplicate);
    drain_admin_tasks().await;
    sfu.register_call_participant_with_session(&call, &alice, &next, occupant);
    gate.add_permits(2);
    assert_eq!(receipt.wait().await, TeardownResolution::Superseded);
    assert_eq!(sfu.participant_session_binding(&call, &alice), Some(next));
    assert!(admin.remove_snapshot().is_empty());
    assert!(admin.delete_snapshot().is_empty());
}

#[tokio::test]
async fn concurrent_departures_persist_room_before_last_clear() {
    let admin = Arc::new(RecordingAdmin::default());
    let room = Arc::new(Semaphore::new(0));
    let sink_room = Arc::clone(&room);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |intent| {
            let room = Arc::clone(&sink_room);
            Box::pin(async move {
                if matches!(intent.target, crate::TeardownTargetLite::Room) {
                    room.acquire().await.expect("room").forget();
                }
                TeardownPersistenceOutcome::Persisted
            })
        }));
    let call = CallId::try_new("pair@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    sfu.register_call_participant(&call, &alice);
    sfu.register_call_participant(&call, &bob);
    let a = pending(sfu.unregister_call_participant(&call, &alice, None));
    let b = pending(sfu.unregister_call_participant(&call, &bob, None));
    drain_admin_tasks().await;
    assert_eq!(sfu.participant_count(&call), 1);
    room.add_permits(1);
    let (a, b) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(a.wait(), b.wait())
    })
    .await
    .expect("departure receipts");
    assert!([a, b].contains(&TeardownResolution::Applied(CallState::Ended)));
    assert!(
        [a, b].contains(&TeardownResolution::Applied(CallState::Active {
            remaining: 1
        }))
    );
    assert_eq!(sfu.participant_count(&call), 0);
}

#[tokio::test]
async fn inline_completion_retries_when_provider_occupancy_cannot_prove_departure() {
    use crate::{HangupPersistence, TeardownOutbox};
    let admin = Arc::new(RecordingAdmin::default());
    let (done, mut results) = tokio::sync::mpsc::unbounded_channel();
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>)
        .with_teardown_outbox(TeardownOutbox {
            report: Arc::new(|_| panic!("hangups use batches")),
            track: Arc::new(|| Box::new(())),
            persist: Arc::new(move |intents, request| {
                assert!(request.inline);
                assert_eq!(intents.len(), 2);
                let done = done.clone();
                Box::pin(async move {
                    HangupPersistence::Inline(Box::new(move |result| {
                        Box::pin(async move {
                            done.send(result).expect("settlement");
                        })
                    }))
                })
            }),
        });
    let call = CallId::try_new("occupied@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let other = fixture_identity("bob");
    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![alice.clone(), other]);
    let result = pending(sfu.unregister_call_participant(&call, &alice, None))
        .wait()
        .await;
    assert_eq!(result, TeardownResolution::Applied(CallState::Ended));
    assert_eq!(results.recv().await, Some(vec![true, false]));
    assert!(admin.delete_snapshot().is_empty());
}

#[test]
fn a_durable_provider_without_an_executor_does_not_clear_local_state() {
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::new(RecordingAdmin::default()))
        .with_teardown_outbox(crate::TeardownOutbox {
            report: Arc::new(|_| panic!("durable hangups require a batch")),
            track: Arc::new(|| Box::new(())),
            persist: Arc::new(|_, _| panic!("no executor available")),
        });
    let call = CallId::try_new("no-executor@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    let receipt = pending(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(
        futures::executor::block_on(receipt.wait()),
        TeardownResolution::Abandoned
    );
    assert!(sfu.has_call_participant(&call, &alice));
}
