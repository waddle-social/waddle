use super::Repo;
use super::{
    capture, configured_observer, correction_intent, initialize_room_observations, intent, message,
    payload, record_message, room, sender, subscription, ConfiguredRoomObserver, Id,
    IngressFixture, MessageKey, ObservationError, RoomObservationOutcome, RoomObservationResult,
    Utc,
};
use crate::db::DatabaseDriver;
use crate::ingress_uow::room_observation::ObservationWork;

struct GenerationFixture {
    observer: ConfiguredRoomObserver,
    history: MessageKey,
    publication_root: MessageKey,
    publication_work: ObservationWork,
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
    let mut tx = fixture.uow.begin().await.expect("capture");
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
    let mut tx = fixture.uow.begin().await.expect("finish");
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
    let mut tx = fixture.uow.begin().await.expect("configure");
    Repo::sync_configured(
        &mut tx,
        std::slice::from_ref(&observer),
        now.timestamp_millis(),
    )
    .await
    .expect("configure");
    tx.commit().await.expect("configure commit");

    let history = capture_started(fixture, &observer, "history", None, now).await;
    finish_completed(fixture, &history, false, now.timestamp_millis()).await;
    let root = capture_started(fixture, &observer, "publication-root", None, now).await;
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
        history: history.message_key,
        publication_root: root.message_key,
        publication_work,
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
