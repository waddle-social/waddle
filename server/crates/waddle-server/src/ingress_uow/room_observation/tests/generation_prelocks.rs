use super::{
    capture, configured_observer, correction_intent, initialize_room_observations, intent, message,
    payload, record_message, room, sender, subscription, ConfiguredRoomObserver, Id,
    IngressFixture, MessageKey, RoomObservationOutcome, RoomObservationResult, Utc,
};
use super::{ObservationTx, Repo, RoomObservationRepository};
use crate::ingress_uow::room_observation::ObservationWork;

struct GenerationFixture {
    observer: ConfiguredRoomObserver,
    active: ObservationWork,
    now: i64,
}

async fn capture_started(
    fixture: &IngressFixture,
    observer: &ConfiguredRoomObserver,
    stanza: &str,
    correction: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> ObservationWork {
    let key = MessageKey::new();
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("capture");
    record_message(&mut tx, key).await;
    let mut source = message(stanza, stanza, Some(stanza), "question?");
    let frozen = if let Some(target) = correction {
        source.payloads.push(
            xmpp_parsers::message_correct::Replace {
                id: Id(target.to_string()),
            }
            .into(),
        );
        correction_intent(observer, target)
    } else {
        intent(observer)
    };
    capture(&mut tx, key, &room(), &source, &sender(), &[frozen], now)
        .await
        .expect("capture");
    let work = Repo::claim(&mut tx, &subscription(observer), now.timestamp_millis())
        .await
        .expect("claim")
        .expect("work");
    assert_eq!(work.message_key, key);
    assert!(Repo::start(&mut tx, &work, now.timestamp_millis())
        .await
        .expect("start"));
    tx.commit().await.expect("capture commit");
    work
}

async fn finish_completed(
    fixture: &IngressFixture,
    work: &ObservationWork,
    outputs: bool,
    now: i64,
) {
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("finish");
    assert!(Repo::finish(
        &mut tx,
        work,
        &RoomObservationOutcome::Completed(RoomObservationResult {
            payloads: if outputs { vec![payload()] } else { vec![] },
            usage: None,
        }),
        now,
    )
    .await
    .expect("finish"));
    tx.commit().await.expect("finish commit");
}

async fn seed(fixture: &IngressFixture) -> GenerationFixture {
    initialize_room_observations(&fixture.db)
        .await
        .expect("schema");
    let observer = configured_observer(1, 'a');
    let now = Utc::now();
    let mut tx = ObservationTx::begin(&fixture.uow).await.expect("configure");
    Repo::sync_configured(
        &mut tx,
        &super::muc(),
        std::slice::from_ref(&observer),
        now.timestamp_millis(),
    )
    .await
    .expect("configure");
    tx.commit().await.expect("configure commit");

    let history = capture_started(fixture, &observer, "history", None, now).await;
    finish_completed(fixture, &history, false, now.timestamp_millis()).await;
    let _root = capture_started(fixture, &observer, "publication-root", None, now).await;
    let publication_work = capture_started(
        fixture,
        &observer,
        "publication-edit",
        Some("publication-root"),
        now,
    )
    .await;
    finish_completed(fixture, &publication_work, true, now.timestamp_millis()).await;
    let active = capture_started(fixture, &observer, "active", None, now).await;
    GenerationFixture {
        observer,
        active,
        now: now.timestamp_millis(),
    }
}

async fn assert_unsettled(fixture: &IngressFixture) {
    assert_eq!(
        fixture
            .count("extension_room_observers WHERE generation = 1")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'started'")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'completed'")
            .await,
        2
    );
    assert_eq!(
        fixture
            .count("extension_room_publications WHERE status = 'pending'")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_receipts WHERE category = 'generation_changed'")
            .await,
        0
    );
}

async fn generation_bump_skips_completed_history_and_settles_live_custody(fixture: IngressFixture) {
    let seeded = seed(&fixture).await;
    let newer = configured_observer(2, 'b');
    let (rolled, at) = (newer.clone(), seeded.now + 1);
    ObservationTx::begin(&fixture.uow)
        .await
        .expect("rollback bump")
        .rolled_back(move |tx| {
            RoomObservationRepository::sync_configured_in_write(
                tx,
                &super::muc(),
                std::slice::from_ref(&rolled),
                at,
            )
            .expect("completed history must not block generation change");
        })
        .await;
    assert_unsettled(&fixture).await;

    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("committed bump");
    Repo::sync_configured(&mut tx, &super::muc(), &[newer], seeded.now + 1)
        .await
        .expect("advance");
    tx.commit().await.expect("bump commit");
    assert_eq!(
        fixture
            .count("extension_room_observers WHERE generation = 2")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_work WHERE status = 'completed'")
            .await,
        2
    );
    assert_eq!(fixture.count("extension_room_observation_work WHERE terminal_category = 'generation_changed' AND status = 'stale' AND lease_id IS NULL AND body = ''").await, 1);
    assert_eq!(
        fixture
            .count(
                "extension_room_publications WHERE status = 'stale' AND settled_at_ms IS NOT NULL"
            )
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("ingress_effect_descendants WHERE settled_at IS NOT NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .count("extension_room_observation_receipts WHERE category = 'generation_changed'")
            .await,
        1
    );
    let mut tx = ObservationTx::begin(&fixture.uow)
        .await
        .expect("old result fence");
    assert!(
        !Repo::validate_started(&mut tx, &seeded.active, seeded.now + 2)
            .await
            .expect("active fence")
    );
    assert!(
        Repo::publication(&mut tx, &subscription(&seeded.observer), seeded.now + 2)
            .await
            .expect("publication fence")
            .is_none()
    );
    tx.commit().await.expect("fence commit");
    fixture.close().await;
}

#[tokio::test]
async fn generation_bump_skips_completed_history_and_settles_live_custody_sqlite() {
    generation_bump_skips_completed_history_and_settles_live_custody(
        IngressFixture::sqlite().await,
    )
    .await;
}
