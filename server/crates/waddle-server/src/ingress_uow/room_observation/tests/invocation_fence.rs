use super::{
    capture, configured_observer, initialize_room_observations, intent, message, payload,
    record_message, room, sender, subscription, ConfiguredRoomObserver, IngressFixture, MessageKey,
    RoomObservationOutcome, RoomObservationResult, RoomObservationScope, Utc,
};
use super::{ObservationTx, Repo, RoomObservationRepository};
use waddle_extensions::{ObservationFailure, ObservationSkip};

async fn seed(fixture: &IngressFixture) -> (ConfiguredRoomObserver, i64) {
    seed_with_stanza(fixture, "stanza").await
}

async fn seed_with_stanza(fixture: &IngressFixture, stanza: &str) -> (ConfiguredRoomObserver, i64) {
    initialize_room_observations(&fixture.db)
        .await
        .expect("schema");
    let observer = configured_observer(1, 'a');
    let now = Utc::now();
    let key = MessageKey::new();
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("seed");
    record_message(&mut tx, key).await;
    Repo::sync_configured(
        &mut tx,
        &super::muc(),
        std::slice::from_ref(&observer),
        crate::time::now_ms(),
    )
    .await
    .expect("config");
    capture(
        &mut tx,
        key,
        &room(),
        &message("wire", stanza, Some("origin"), "body"),
        &sender(),
        &[intent(&observer)],
        now,
    )
    .await
    .expect("capture");
    tx.commit().await.expect("seed commit");
    (observer, now.timestamp_millis())
}

async fn terminal_outcome_cannot_erase_prior_uncertainty(
    fixture: IngressFixture,
    outcome: RoomObservationOutcome,
    _cancel: bool,
) {
    let (observer, now) = seed(&fixture).await;
    let subscription = subscription(&observer);
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("started invocation");
    let first = Repo::claim(&mut tx, &subscription, now)
        .await
        .expect("claim")
        .expect("work");
    assert_eq!(first.attempt, 1);
    assert!(Repo::start(&mut tx, &first, now).await.expect("start"));
    tx.commit()
        .await
        .expect("invocation commits before lost result");

    // Once the started lease expires, claim() immediately quarantines the work
    // as terminal `unknown_after_send` instead of re-dispatching it.
    let at = now + 180_000;
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("expired invocation quarantine");
    assert!(Repo::claim(&mut tx, &subscription, at)
        .await
        .expect("claim quarantines")
        .is_none());
    assert!(!Repo::finish(&mut tx, &first, &outcome, at)
        .await
        .expect("old lease remains fenced"));
    tx.commit().await.expect("quarantine commit");

    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'terminal' AND terminal_category = 'unknown_after_send' AND body = '' AND lease_id IS NULL AND lease_until_ms IS NULL AND settled_at_ms IS NOT NULL")
            .await,
        1
    );
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert_eq!(
        fixture
            .count("extension_room_observation_receipts WHERE category = 'unknown_after_send'")
            .await,
        1
    );
    assert_eq!(fixture.count("extension_room_publications").await, 0);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_permanent_observer_failure_preserves_prior_unknown_invocation() {
    terminal_outcome_cannot_erase_prior_uncertainty(
        IngressFixture::sqlite().await,
        RoomObservationOutcome::PermanentFailure(ObservationFailure::Denied),
        false,
    )
    .await;
}

#[tokio::test]
async fn sqlite_observer_not_applicable_preserves_prior_unknown_invocation() {
    terminal_outcome_cannot_erase_prior_uncertainty(
        IngressFixture::sqlite().await,
        RoomObservationOutcome::NotApplicable(ObservationSkip::SubscriptionUnavailable),
        true,
    )
    .await;
}

async fn known_terminal_observer_outcomes_still_settle(fixture: IngressFixture) {
    for (index, (stanza, outcome, category)) in [
        (
            "known-permanent",
            RoomObservationOutcome::PermanentFailure(ObservationFailure::Denied),
            "denied",
        ),
        (
            "known-skip",
            RoomObservationOutcome::NotApplicable(ObservationSkip::SubscriptionUnavailable),
            "subscription_unavailable",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (observer, now) = seed_with_stanza(&fixture, stanza).await;
        let subscription = subscription(&observer);
        let mut tx = ObservationTx::begin(&fixture.uow)
            .await
            .expect("known first invocation");
        let work = Repo::claim(&mut tx, &subscription, now)
            .await
            .expect("claim")
            .expect("work");
        assert!(Repo::start(&mut tx, &work, now).await.expect("first start"));
        assert!(Repo::finish(&mut tx, &work, &outcome, now)
            .await
            .expect("known terminal outcome"));
        assert!(Repo::claim(&mut tx, &subscription, now + 180_000)
            .await
            .expect("no unresolved invocation")
            .is_none());
        tx.commit().await.expect("real terminal receipt");
        let conn = fixture.db.guard().await.expect("known terminal state");
        let mut rows = conn.query("SELECT status, terminal_category, body, settled_at_ms FROM extension_room_observation_work WHERE id = ?", crate::db_params![work.id.to_string()]).await.expect("work row");
        let row = rows.next().await.expect("row").expect("terminal work");
        assert_eq!(row.get::<String>(0).expect("status"), "terminal");
        assert_eq!(row.get::<String>(1).expect("category"), category);
        assert_eq!(row.get::<String>(2).expect("body"), "");
        assert_eq!(
            row.get::<Option<i64>>(3).expect("settlement time"),
            Some(now)
        );
        assert_eq!(
            fixture.count("ingress_effect_receipts").await,
            i64::try_from(index + 1).expect("count")
        );
        assert_eq!(
            fixture.count("extension_room_observation_receipts").await,
            i64::try_from(index + 1).expect("count")
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_known_terminal_observer_outcomes_still_settle() {
    known_terminal_observer_outcomes_still_settle(IngressFixture::sqlite().await).await;
}

async fn expired_started_work_retries_with_fenced_results(fixture: IngressFixture) {
    // 1. An expired pre-start lease (`leased`, never `started`) retries with a fresh
    //    lease token, fences the stale token, and commits publication + receipt atomically.
    let (observer, now) = seed(&fixture).await;
    let subscription = subscription(&observer);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("claim");
    let first = Repo::claim(&mut tx, &subscription, now)
        .await
        .expect("claim")
        .expect("work");
    tx.commit().await.expect("claim commit");
    let result = RoomObservationOutcome::Completed(RoomObservationResult {
        payloads: vec![payload()],
        usage: None,
    });
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("before expiry");
    assert!(!Repo::finish(&mut tx, &first, &result, now)
        .await
        .expect("must start first"));
    assert!(!Repo::start(&mut tx, &first, now + 180_000)
        .await
        .expect("expired reservation"));
    assert!(Repo::claim(&mut tx, &subscription, now + 179_999)
        .await
        .expect("claim")
        .is_none());
    assert!(
        Repo::due_rooms(&mut tx, &super::muc(), &observer, None, now + 179_999, 10)
            .await
            .expect("due")
            .is_empty()
    );
    tx.commit().await.expect("before expiry commit");

    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("expired recovery");
    assert_eq!(
        Repo::due_rooms(&mut tx, &super::muc(), &observer, None, now + 180_000, 10)
            .await
            .expect("due"),
        vec![room()]
    );
    let mut all_rooms = observer.clone();
    all_rooms.scope = RoomObservationScope::AllHostedRooms;
    assert_eq!(
        Repo::due_rooms(&mut tx, &super::muc(), &all_rooms, None, now + 180_000, 10)
            .await
            .expect("all hosted due"),
        vec![room()]
    );
    let retry = Repo::claim(&mut tx, &subscription, now + 180_000)
        .await
        .expect("retry")
        .expect("work");
    assert_ne!(retry.lease, first.lease);
    assert_eq!(retry.attempt, 2);
    assert!(!Repo::finish(&mut tx, &first, &result, now + 180_000)
        .await
        .expect("stale result"));
    assert!(!Repo::start(&mut tx, &first, now + 180_000)
        .await
        .expect("stale start"));
    assert!(Repo::start(&mut tx, &retry, now + 180_000)
        .await
        .expect("retry start"));
    assert!(!Repo::start(&mut tx, &retry, now + 180_000)
        .await
        .expect("start once"));
    tx.commit().await.expect("retry commit");

    // Publication and receipt still share one transaction.
    let rolled = (retry.clone(), result.clone());
    ObservationTx::begin(&fixture.uow)
        .await
        .expect("finish rollback")
        .rolled_back(move |tx| {
            let (retry, result) = rolled;
            assert!(
                RoomObservationRepository::finish_in_write(tx, &retry, &result, now + 180_001)
                    .expect("finish")
            );
        })
        .await;
    assert_eq!(fixture.count("extension_room_publications").await, 0);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("finish");
    assert!(Repo::finish(&mut tx, &retry, &result, now + 180_002)
        .await
        .expect("finish"));
    assert!(!Repo::finish(&mut tx, &retry, &result, now + 180_002)
        .await
        .expect("finish once"));
    tx.commit().await.expect("finish commit");
    assert_eq!(fixture.count("extension_room_publications").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);

    // 2. Unresolved failures after `start()` quarantine immediately as terminal
    //    `unknown_after_send` without re-dispatching.
    for (stanza, failure) in [
        ("unresolved-temp", ObservationFailure::TemporaryFailure),
        ("unresolved-deadline", ObservationFailure::DeadlineExceeded),
        ("unresolved-runtime", ObservationFailure::RuntimeFailure),
    ] {
        let (observer, at) = seed_with_stanza(&fixture, stanza).await;
        let sub = super::subscription(&observer);
        let mut tx = ObservationTx::begin(&fixture.uow)
            .await
            .expect("unresolved claim");
        let started = Repo::claim(&mut tx, &sub, at)
            .await
            .expect("claim")
            .expect("work");
        assert!(Repo::start(&mut tx, &started, at).await.expect("start"));
        assert!(Repo::finish(
            &mut tx,
            &started,
            &RoomObservationOutcome::UnresolvedFailure(failure),
            at + 1
        )
        .await
        .expect("unresolved quarantines"));
        assert!(!Repo::finish(
            &mut tx,
            &started,
            &RoomObservationOutcome::UnresolvedFailure(failure),
            at + 2
        )
        .await
        .expect("quarantined once"));
        assert!(Repo::claim(&mut tx, &sub, at + 180_000)
            .await
            .expect("no re-dispatch after quarantine")
            .is_none());
        tx.commit().await.expect("quarantine commit");
    }
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'terminal' AND terminal_category = 'unknown_after_send' AND body = ''")
            .await,
        3
    );
    assert_eq!(fixture.count("extension_room_publications").await, 1);
    assert_eq!(fixture.count("ingress_effect_receipts").await, 4);
    fixture.close().await;
}

async fn not_invoked_retries_before_ambiguous_lease_expiry(fixture: IngressFixture) {
    let (observer, now) = seed(&fixture).await;
    let subscription = subscription(&observer);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("claim");
    let first = Repo::claim(&mut tx, &subscription, now)
        .await
        .expect("claim")
        .expect("work");
    assert!(Repo::start(&mut tx, &first, now).await.expect("start"));
    tx.commit().await.expect("start commit");
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("not invoked");
    assert!(
        Repo::finish(&mut tx, &first, &RoomObservationOutcome::NotInvoked, now)
            .await
            .expect("retry")
    );
    assert!(Repo::claim(&mut tx, &subscription, now + 999)
        .await
        .expect("backoff")
        .is_none());
    let second = Repo::claim(&mut tx, &subscription, now + 1000)
        .await
        .expect("claim")
        .expect("work");
    assert_ne!(first.lease, second.lease);
    assert!(!Repo::start(&mut tx, &first, now + 1000)
        .await
        .expect("stale token"));
    assert!(Repo::start(&mut tx, &second, now + 1000)
        .await
        .expect("new token"));
    tx.commit().await.expect("retry commit");
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("revoke");
    Repo::sync_configured(
        &mut tx,
        &super::muc(),
        &[configured_observer(2, 'b')],
        crate::time::now_ms(),
    )
    .await
    .expect("revoke started");
    assert!(!Repo::finish(
        &mut tx,
        &second,
        &RoomObservationOutcome::NotInvoked,
        now + 1000
    )
    .await
    .expect("stale callback"));
    tx.commit().await.expect("revoke commit");
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'stale' AND body = ''")
            .await,
        1
    );
    fixture.close().await;
}

#[tokio::test]
async fn expired_started_work_retries_with_fenced_results_sqlite() {
    expired_started_work_retries_with_fenced_results(IngressFixture::sqlite().await).await;
}
#[tokio::test]
async fn not_invoked_retries_before_ambiguous_lease_expiry_sqlite() {
    not_invoked_retries_before_ambiguous_lease_expiry(IngressFixture::sqlite().await).await;
}

async fn unknown_started_outcome_remains_retryable_after_twenty_attempts(fixture: IngressFixture) {
    let (observer, now) = seed(&fixture).await;
    let subscription = subscription(&observer);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("attempt");
    let first = Repo::claim(&mut tx, &subscription, now)
        .await
        .expect("claim")
        .expect("work");
    assert_eq!(first.attempt, 1);
    assert!(Repo::start(&mut tx, &first, now).await.expect("start"));
    tx.commit().await.expect("start commit");

    // Once a started attempt expires with an unknown outcome, claim() immediately
    // quarantines it as terminal `unknown_after_send` instead of re-dispatching.
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("quarantine recovery");
    assert!(Repo::claim(&mut tx, &subscription, now + 180_000)
        .await
        .expect("quarantine expired started work")
        .is_none());
    let result = RoomObservationOutcome::Completed(RoomObservationResult {
        payloads: vec![payload()],
        usage: None,
    });
    assert!(!Repo::finish(&mut tx, &first, &result, now + 180_000)
        .await
        .expect("late result"));
    assert!(!Repo::finish(
        &mut tx,
        &first,
        &RoomObservationOutcome::NotInvoked,
        now + 180_000
    )
    .await
    .expect("late not-invoked"));
    assert!(Repo::claim(&mut tx, &subscription, now + 20 * 180_000)
        .await
        .expect("quarantined work stays terminal")
        .is_none());
    tx.commit().await.expect("quarantine commit");
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'terminal' AND terminal_category = 'unknown_after_send' AND body = ''")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_receipts WHERE category = 'unknown_after_send'")
            .await,
        1
    );
    assert_eq!(fixture.count("ingress_effect_receipts").await, 1);
    assert_eq!(fixture.count("extension_room_publications").await, 0);
    fixture.close().await;
}
#[tokio::test]
async fn unknown_started_outcome_remains_retryable_after_twenty_attempts_sqlite() {
    unknown_started_outcome_remains_retryable_after_twenty_attempts(IngressFixture::sqlite().await)
        .await;
}

async fn started_delivery_authority_expires_before_reclaim(fixture: IngressFixture) {
    let (observer, now) = seed(&fixture).await;
    let subscription = subscription(&observer);
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("claim");
    let work = Repo::claim(&mut tx, &subscription, now)
        .await
        .expect("claim")
        .expect("work");
    assert!(!Repo::validate_started(&mut tx, &work, now)
        .await
        .expect("not yet started"));
    assert!(Repo::start(&mut tx, &work, now).await.expect("start"));
    assert!(Repo::validate_started(&mut tx, &work, now)
        .await
        .expect("current authority"));
    assert!(!Repo::validate_started(&mut tx, &work, now + 180_000)
        .await
        .expect("expired authority"));
    let result = RoomObservationOutcome::Completed(RoomObservationResult {
        payloads: vec![payload()],
        usage: None,
    });
    assert!(!Repo::finish(&mut tx, &work, &result, now + 180_000)
        .await
        .expect("late result before reclaim"));
    tx.commit().await.expect("commit");
    assert_eq!(fixture.count("ingress_effect_receipts").await, 0);
    fixture.close().await;
}
#[tokio::test]
async fn started_delivery_authority_expires_before_reclaim_sqlite() {
    started_delivery_authority_expires_before_reclaim(IngressFixture::sqlite().await).await;
}
