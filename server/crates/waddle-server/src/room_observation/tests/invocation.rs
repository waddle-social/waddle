use super::{
    invoke_if_started, subscription, BareJid, ConfiguredRoomObserver, ObservationWork,
    RoomObservationRepository,
};
use crate::ingress::test_support::IngressFixture;
use crate::ingress_uow::{
    initialize_room_observations, CanonicalMessageRepository, CapturedRoomSource,
    EffectIntentRepository, IngressUowError, Settle,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use waddle_extensions::{
    ObservationGeneration, PluginId, RoomObservationOutcome, RoomObservationScope, Sha256Digest,
};
use waddle_xmpp::ingress::{IngressEffectIntent, MessageKey, SemanticDigest};

/// Start `work` as one writer command, as the actor does before it invokes.
fn start<'a>(
    fixture: &'a IngressFixture,
    work: &ObservationWork,
    now_ms: i64,
) -> impl std::future::Future<Output = Result<bool, IngressUowError>> + 'a {
    let work = work.clone();
    fixture.uow.write_command_default(move |write| {
        RoomObservationRepository::start_in_write(write.transaction_mut(), &work, now_ms)
            .map(Settle::Commit)
            .map_err(IngressUowError::from)
    })
}

async fn callback_retries_after_cancel_and_lease_expiry(fixture: IngressFixture) {
    initialize_room_observations(&fixture.db)
        .await
        .expect("schema");
    let room: BareJid = "room@conference.example.org".parse().expect("room");
    let observer = ConfiguredRoomObserver {
        plugin: PluginId::try_new("observer-fixture").expect("plugin"),
        generation: ObservationGeneration::try_new(1).expect("generation"),
        identity: Sha256Digest::try_new("a".repeat(64)).expect("identity"),
        scope: RoomObservationScope::Rooms(vec![room.clone()]),
        max_concurrent: 1,
    };
    let subscription = subscription(&observer, room.clone());
    let sender: BareJid = "author@example.org".parse().expect("sender");
    let key = MessageKey::new();
    let intent = IngressEffectIntent::RoomObserver {
        room: room.clone(),
        requester: sender.clone(),
        sender: room.with_resource_str("author").expect("occupant"),
        plugin: observer.plugin.clone(),
        generation: observer.generation,
        identity: observer.identity.clone(),
        correction_target: None,
    };
    let mut message = xmpp_parsers::message::Message::new(Some(room.clone().into()));
    message.type_ = xmpp_parsers::message::MessageType::Groupchat;
    message
        .bodies
        .insert(xmpp_parsers::message::Lang::new(), "body".into());
    waddle_xmpp_core::xep0359::add_origin_id(&mut message, "origin");
    waddle_xmpp_core::xep0359::add_stanza_id(
        &mut message,
        &waddle_xmpp_core::xep0359::StanzaId::new("stanza", room.clone().into()),
    );
    let now = chrono::Utc::now();
    let mut tx = fixture.uow.begin().await.expect("seed");
    CanonicalMessageRepository::record_message(
        &mut tx,
        key,
        &SemanticDigest::from_storage(1, [7; 32]).expect("digest"),
        None,
    )
    .await
    .expect("message");
    EffectIntentRepository::reconcile(&mut tx, key, std::slice::from_ref(&intent), false)
        .await
        .expect("intent");
    tx.commit().await.expect("seed commit");
    let (configured, captured) = (observer.clone(), room.clone());
    fixture
        .uow
        .write_command_default(move |write| {
            let tx = write.transaction_mut();
            RoomObservationRepository::sync_configured_in_write(
                tx,
                &captured.domain().to_owned(),
                std::slice::from_ref(&configured),
                crate::time::now_ms(),
            )?;
            RoomObservationRepository::capture_in_write(
                tx,
                CapturedRoomSource {
                    key,
                    room: &captured,
                    message: &message,
                    sender: &sender,
                    intents: &[intent],
                    observed_at: now,
                    correction_target: None,
                },
            )?;
            Ok(Settle::Commit(()))
        })
        .await
        .expect("capture commit");
    let claimed = subscription.clone();
    let work = fixture
        .uow
        .write_command_default(move |write| {
            RoomObservationRepository::claim_in_write(
                write.transaction_mut(),
                &claimed,
                now.timestamp_millis(),
            )
            .map(Settle::Commit)
            .map_err(IngressUowError::from)
        })
        .await
        .expect("claim")
        .expect("work");
    let calls = AtomicUsize::new(0);
    let entered = tokio::sync::Notify::new();

    let started = start(&fixture, &work, now.timestamp_millis() + 180_000);
    assert!(invoke_if_started(started, async || {
        calls.fetch_add(1, Ordering::SeqCst);
        RoomObservationOutcome::NotInvoked
    })
    .await
    .expect("declined")
    .is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Dropping the boundary before the started marker is written never enters
    // the callback and leaves the lease available to the original token.
    let unpolled = invoke_if_started(start(&fixture, &work, now.timestamp_millis()), async || {
        calls.fetch_add(1, Ordering::SeqCst);
        RoomObservationOutcome::NotInvoked
    });
    drop(unpolled);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    {
        let invocation =
            invoke_if_started(start(&fixture, &work, now.timestamp_millis()), async || {
                // A second connection sees the marker before guest code runs.
                assert_eq!(
                    fixture
                        .count("extension_room_observation_work WHERE status = 'started'")
                        .await,
                    1
                );
                calls.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                std::future::pending().await
            });
        tokio::pin!(invocation);
        tokio::select! {
            result = &mut invocation => panic!("blocked callback ended: {result:?}"),
            _ = entered.notified() => {}
        }
        // The active lease excludes a concurrent scheduler.
        let claimed = subscription.clone();
        assert!(fixture
            .uow
            .write_command_default(move |write| {
                RoomObservationRepository::claim_in_write(
                    write.transaction_mut(),
                    &claimed,
                    now.timestamp_millis() + 179_999,
                )
                .map(Settle::Commit)
                .map_err(IngressUowError::from)
            })
            .await
            .expect("claim")
            .is_none());
    } // Cancels the callback, modelling actor shutdown after invocation.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let retry_at = now.timestamp_millis() + 180_000;
    let mut tx = fixture.uow.begin_read().await.expect("restart recovery");
    assert_eq!(
        RoomObservationRepository::due_rooms(
            &mut tx,
            &room.domain().to_owned(),
            &observer,
            None,
            retry_at,
            10,
        )
        .await
        .expect("due"),
        vec![room]
    );
    tx.commit().await.expect("due commit");
    // Expired started callback quarantines immediately instead of re-invoking,
    // and the old result is fenced.
    let (claimed, finished) = (subscription.clone(), work.clone());
    let (reclaimed, finish) = fixture
        .uow
        .write_command_default(move |write| {
            let tx = write.transaction_mut();
            let reclaimed = RoomObservationRepository::claim_in_write(tx, &claimed, retry_at)?;
            let finish = RoomObservationRepository::finish_in_write(
                tx,
                &finished,
                &RoomObservationOutcome::NotInvoked,
                retry_at,
            )?;
            Ok(Settle::Commit((reclaimed, finish)))
        })
        .await
        .expect("quarantine commit");
    assert!(reclaimed.is_none(), "claim quarantines");
    assert!(!finish, "old result fenced");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert_eq!(fixture.count("extension_room_publications").await, 0);
    fixture.close().await;
}

#[tokio::test]
async fn callback_retries_after_cancel_and_lease_expiry_sqlite() {
    callback_retries_after_cancel_and_lease_expiry(IngressFixture::sqlite().await).await;
}
