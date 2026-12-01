//! XEP-0045 frozen room acceptance and crash/retry authority.
use super::commit::commit_submission;
use super::test_support::IngressFixture;
use super::{IngressStreamIdentity, IngressSubmission, RoomManifestSnapshot};
use crate::ingress_uow::{CanonicalMessageRepository, EffectIntentRepository};
use crate::server::routes::interpret::effects::room::RoomFenceRequirement;
use crate::server::routes::interpret::effects::RoomExecutionPath;
use waddle_xmpp::ingress::{
    DigestContext, DigestInput, EffectMessageIdentity, EntityGeneration, IngressEffectIntent,
    NormalizedTarget,
};
use waddle_xmpp::muc::durable::AdminMutationId;
use waddle_xmpp::muc::room_actor::OccupancyWatermark;
use waddle_xmpp_core::xep0359::StanzaId;

pub(super) fn room_submission(fixture: &IngressFixture) -> IngressSubmission {
    let mut submission = fixture.submission(Some("frozen-room-manifest"), "accepted room body");
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let peer: jid::FullJid = "alice@example.com/phone".parse().expect("peer");
    submission.target = NormalizedTarget::Bare(room.clone());
    submission.plan.sanitized_message.type_ = xmpp_parsers::message::MessageType::Groupchat;
    submission.plan.sanitized_message.to = Some(room.clone().into());
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![room.clone()],
            stanza_lang: None,
        },
    )
    .expect("digest");
    let stamp = StanzaId::new("room-authoritative-id", room.clone().into());
    let mut canonical = submission.plan.sanitized_message.clone();
    canonical.from = Some(room.with_resource_str("romeo").expect("nick").into());
    waddle_xmpp_core::xep0359::add_stanza_id(&mut canonical, &stamp);
    waddle_xmpp::xep::xep0421::set_occupant_id_on_message(
        &mut canonical,
        &waddle_xmpp::xep::xep0421::OccupantId("sender-occupancy".into()),
    );
    submission.plan.room_canonical_message = Some(Box::new(canonical));
    submission
        .plan
        .intents
        .push(IngressEffectIntent::RouteMucGroupchat {
            room: room.clone(),
            occupants: vec![submission.sender.clone(), peer.clone()],
            reflection: submission.sender.clone(),
            room_generation: EntityGeneration::INITIAL,
            route_identity: EffectMessageIdentity::stanza(stamp),
        });
    submission.plan.room_execution = RoomExecutionPath::Local {
        room,
        client_origin: None,
        fence: RoomFenceRequirement::Unfenced,
        snapshot_generation: 1,
        manifest_snapshot: Some(Box::new(RoomManifestSnapshot {
            seats: Vec::new(),
            host_no_transport: Vec::new(),
            coordinates: None,
            occupancy_incarnation: AdminMutationId::generate(),
            occupants: vec![
                (
                    submission.sender.clone(),
                    OccupancyWatermark::from_revision(1),
                ),
                (peer, OccupancyWatermark::from_revision(2)),
            ],
        })),
    };
    submission
}

#[tokio::test]
async fn pre_h_acceptance_seals_reflection_and_all_original_children() {
    let fixture = IngressFixture::sqlite().await;
    let submission = room_submission(&fixture);
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("accept");
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let key = decision.message_key.expect("key");
    let envelope = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("envelope")
        .expect("recorded");
    let manifest = envelope.room_manifest().expect("complete pre-h manifest");
    assert_eq!(manifest.message_key(), key);
    assert_eq!(manifest.stanza_id.by, manifest.room);
    assert_eq!(
        manifest
            .children
            .iter()
            .filter(|child| child.target.as_ref() == Some(&submission.sender))
            .count(),
        1,
        "reflection is one ordinary child"
    );
    assert_eq!(
        manifest.recorded_intents(),
        EffectIntentRepository::load(&mut tx, key)
            .await
            .expect("frozen intents")
    );
    tx.commit().await.expect("inspect commit");
    fixture.close().await;
}

#[tokio::test]
async fn crash_after_manifest_commit_cannot_add_retry_targets_or_replace_keys() {
    let fixture = IngressFixture::sqlite().await;
    let submission = room_submission(&fixture);
    let first = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("accept");
    let key = first.message_key.expect("key");
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let original = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("envelope")
        .expect("recorded");
    tx.commit().await.expect("inspect commit");
    let mut retry = submission.clone();
    retry.plan.intents.push(IngressEffectIntent::RouteDirect {
        recipient: "newcomer@example.com".parse().expect("new account"),
        fanout: vec!["newcomer@example.com/later".parse().expect("new resource")],
        prepared: None,
        route_identity: EffectMessageIdentity::capture_ordinal(99),
    });
    let retried = commit_submission(&fixture.uow, &retry, 1)
        .await
        .expect("retry after crash");
    assert_eq!(retried.message_key, first.message_key);
    let mut tx = fixture.uow.begin().await.expect("inspect retry");
    let saved = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("envelope")
        .expect("recorded");
    assert_eq!(saved.room_manifest(), original.room_manifest());
    let recorded = EffectIntentRepository::load(&mut tx, key)
        .await
        .expect("recorded");
    assert!(!recorded.iter().any(|intent| matches!(intent, IngressEffectIntent::RouteDirect { recipient, .. } if recipient.to_string() == "newcomer@example.com")), "no discovery after committed h");
    tx.commit().await.expect("inspect commit");
    fixture.close().await;
}

#[tokio::test]
async fn crash_mid_manifest_rolls_back_canonical_authority_and_every_child() {
    let fixture = IngressFixture::sqlite().await;
    let mut submission = room_submission(&fixture);
    let stream = waddle_xmpp::pending_delivery::SmSessionId::new("manifest-stream");
    let mut tx = fixture.uow.begin().await.expect("mint stream");
    let id = crate::ingress_uow::SmIngressStreamRepository::mint(&mut tx, &stream)
        .await
        .expect("stream");
    tx.commit().await.expect("mint commit");
    submission.identity = IngressStreamIdentity::Resumable {
        stream_id: stream,
        sm_ingress_id: id,
        reserved_wire_position: waddle_xmpp::ingress::WireHandledCount::from_storage(1),
        checkpoint_h: waddle_xmpp::ingress::WireHandledCount::from_storage(1),
    };
    let result = super::commit::commit_hooks::FAIL_AFTER_MANIFEST
        .scope(true, commit_submission(&fixture.uow, &submission, 1))
        .await;
    assert!(result.is_err(), "crash checkpoint was reached");
    assert_eq!(fixture.count("ingress_messages").await, 0);
    assert_eq!(fixture.count("ingress_effect_intents").await, 0);
    assert_eq!(
        fixture.count("ingress_sm_refs").await,
        0,
        "h acquired no committed responsibility"
    );
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("fresh acceptance after rollback");
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let envelope =
        CanonicalMessageRepository::load_envelope(&mut tx, decision.message_key.expect("key"))
            .await
            .expect("envelope")
            .expect("recorded");
    assert!(envelope.room_manifest().is_some());
    assert_eq!(
        crate::ingress_uow::SmIngressStreamRepository::load_stream_checkpoint(&mut tx, id)
            .await
            .expect("h"),
        Some(waddle_xmpp::ingress::WireHandledCount::from_storage(1))
    );
    tx.commit().await.expect("inspect commit");
    fixture.close().await;
}

#[tokio::test]
async fn admission_rejects_stale_durable_revision_but_replay_preserves_accepted_children() {
    use waddle_xmpp::muc::durable::{RoomCommittedCoordinates, RoomLifecycleId, RoomRevision};
    let fixture = IngressFixture::sqlite().await;
    let mut submission = room_submission(&fixture);
    let coordinates = RoomCommittedCoordinates {
        lifecycle: RoomLifecycleId::generate(),
        revision: RoomRevision::initial(),
    };
    let RoomExecutionPath::Local {
        manifest_snapshot: Some(snapshot),
        ..
    } = &mut submission.plan.room_execution
    else {
        panic!("snapshot");
    };
    snapshot.coordinates = Some(coordinates);
    fixture.execute("CREATE TABLE IF NOT EXISTS clustering_muc_rooms (room_jid TEXT PRIMARY KEY, waddle_id TEXT NOT NULL, channel_id TEXT NOT NULL, config_json TEXT NOT NULL, lifecycle_id TEXT, revision BIGINT)", ()).await;
    fixture
        .execute(
            "INSERT INTO clustering_muc_rooms (room_jid, waddle_id, channel_id, config_json, lifecycle_id, revision) VALUES (?, 'waddle', 'channel', '{}', ?, ?)",
            crate::db_params![
                "room@muc.example.com",
                coordinates.lifecycle.to_string(),
                2_i64
            ],
        )
        .await;
    assert!(
        commit_submission(&fixture.uow, &submission, 1)
            .await
            .is_err(),
        "stale snapshot must not accept a partial manifest"
    );
    assert_eq!(fixture.count("ingress_messages").await, 0);
    fixture
        .execute("UPDATE clustering_muc_rooms SET revision = 1", ())
        .await;
    let first = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("current revision");
    fixture
        .execute("UPDATE clustering_muc_rooms SET revision = 2", ())
        .await;
    let replay = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("accepted children survive later revisions");
    assert_eq!(replay.message_key, first.message_key);
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let envelope =
        CanonicalMessageRepository::load_envelope(&mut tx, first.message_key.expect("key"))
            .await
            .expect("envelope")
            .expect("recorded");
    assert_eq!(
        envelope.room_manifest().expect("manifest").coordinates,
        Some(coordinates)
    );
    tx.commit().await.expect("inspect commit");
    fixture.close().await;
}

#[tokio::test]
async fn legacy_acceptance_cannot_acquire_a_new_occupancy_manifest_on_retry() {
    let fixture = IngressFixture::sqlite().await;
    let mut submission = room_submission(&fixture);
    commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("seed old acceptance");
    let stored = fixture
        .optional_text("SELECT CAST(envelope AS TEXT) FROM ingress_messages LIMIT 1")
        .await
        .expect("stored envelope");
    let mut legacy: serde_json::Value = serde_json::from_str(&stored).expect("storage adapter");
    legacy
        .as_object_mut()
        .expect("envelope")
        .remove("room_manifest");
    fixture
        .execute(
            "UPDATE ingress_messages SET envelope = ?, envelope_version = 1",
            crate::db_params![serde_json::to_vec(&legacy).expect("old codec")],
        )
        .await;
    let RoomExecutionPath::Local {
        manifest_snapshot: Some(snapshot),
        ..
    } = &mut submission.plan.room_execution
    else {
        panic!("snapshot");
    };
    snapshot.occupancy_incarnation = AdminMutationId::generate();
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("legacy retry");
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let envelope =
        CanonicalMessageRepository::load_envelope(&mut tx, decision.message_key.expect("key"))
            .await
            .expect("envelope")
            .expect("recorded");
    assert!(
        envelope.room_manifest().is_none(),
        "today's occupancy cannot fabricate historical proof"
    );
    tx.commit().await.expect("inspect commit");
    fixture.close().await;
}

#[tokio::test]
async fn a_sealed_child_key_cannot_authorize_replacing_the_canonical_room_payload() {
    let fixture = IngressFixture::sqlite().await;
    let submission = room_submission(&fixture);
    let decision = commit_submission(&fixture.uow, &submission, 1)
        .await
        .expect("accept");
    let key = decision.message_key.expect("key");
    let mut tx = fixture.uow.begin().await.expect("inspect");
    let original = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("envelope")
        .expect("recorded");
    let mut replacement = original.message().clone();
    replacement
        .bodies
        .insert(Default::default(), "different accepted content".into());
    assert!(CanonicalMessageRepository::record_room_canonical_envelope(
        &mut tx,
        key,
        &crate::ingress_substrate::MessageEnvelope::new(replacement)
    )
    .await
    .is_err());
    tx.commit().await.expect("inspection commit");
    let mut tx = fixture.uow.begin().await.expect("inspect unchanged");
    assert_eq!(
        CanonicalMessageRepository::load_envelope(&mut tx, key)
            .await
            .expect("envelope"),
        Some(original)
    );
    tx.commit().await.expect("inspection commit");
    fixture.close().await;
}
