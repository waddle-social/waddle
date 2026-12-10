//! The ingress authority's stream commands (enrollment, checkpoint flush,
//! retirement) run as writer commands: they keep the outcomes and rows the
//! interactive transactions left, including multi-page retirement.
#![cfg(feature = "test-support")]

use crate::ingress_support::IngressFixture;
use sha2::{Digest, Sha256};
use waddle_server::ingress::{IngressAuthority, IngressRetirementOutcome};
use waddle_server::ingress_substrate::EffectReceiptKind;
use waddle_server::ingress_uow::{
    CanonicalMessageRepository, EffectIntentRepository, EffectReceiptRepository,
    SmIngressRepository,
};
use waddle_xmpp::ingress::{
    IngressEffectIntent, IngressOrdinal, MessageKey, SemanticDigest, SmIngressId, WireHandledCount,
};
use waddle_xmpp::pending_delivery::SmSessionId;

async fn seed_message(
    fixture: &IngressFixture,
    stream: SmIngressId,
    position: u32,
    receipt_complete: bool,
) -> MessageKey {
    let key = MessageKey::new();
    let intent = IngressEffectIntent::RouteOccupantPm {
        recipient: "juliet@example.com/phone".parse().expect("recipient"),
        sender: "romeo@example.com/phone".parse().expect("sender"),
    };
    let mut tx = fixture.uow.begin().await.expect("seed transaction");
    CanonicalMessageRepository::record_message(
        &mut tx,
        key,
        &SemanticDigest::from_storage(1, [1; 32]).expect("digest"),
        None,
    )
    .await
    .expect("canonical message");
    EffectIntentRepository::reconcile(&mut tx, key, std::slice::from_ref(&intent), false)
        .await
        .expect("intent");
    if receipt_complete {
        let kind = intent.with_encoded_v1(|kind, _| kind).expect("kind");
        let identity: [u8; 32] =
            Sha256::digest(intent.semantic_key().storage_identity().as_bytes()).into();
        EffectReceiptRepository::record_receipt(
            &mut tx,
            key,
            EffectReceiptKind::from_storage(kind),
            &identity,
        )
        .await
        .expect("receipt");
    }
    SmIngressRepository::insert_sm_ref(
        &mut tx,
        stream,
        IngressOrdinal::from_storage(u64::from(position)).expect("ordinal"),
        WireHandledCount::from_storage(position),
        key,
    )
    .await
    .expect("stream reference");
    tx.commit().await.expect("seed commit");
    key
}

async fn terminal(fixture: &IngressFixture, key: MessageKey) -> bool {
    fixture
        .optional_text(&format!(
            "SELECT CAST(terminal_at IS NOT NULL AS TEXT) FROM ingress_messages WHERE message_key = '{}'",
            key.to_storage()
        ))
        .await
        .expect("message retained")
        == "1"
}

async fn enroll(authority: &IngressAuthority, name: &str) -> (SmSessionId, SmIngressId) {
    let stream = SmSessionId::new(name);
    let id = authority.enroll_stream(&stream).await.expect("enroll");
    (stream, id)
}

#[tokio::test]
async fn enrollment_lookup_checkpoint_and_candidates_round_trip() {
    let fixture = IngressFixture::sqlite().await;
    let authority = fixture.authority().await;
    let (stream, id) = enroll(&authority, "enrolled-stream").await;
    assert_eq!(
        authority
            .enroll_stream(&stream)
            .await
            .expect("enroll twice"),
        id
    );
    assert_eq!(
        authority.lookup_stream(&stream).await.expect("lookup"),
        Some(id)
    );
    assert_eq!(
        authority
            .lookup_stream(&SmSessionId::new("never-enrolled"))
            .await
            .expect("lookup absent"),
        None
    );
    assert_eq!(
        authority.next_retirement_candidates().await.expect("page"),
        vec![stream.clone()]
    );
    authority.mark_retirement_candidate_attempted(&stream).await;
    assert_eq!(
        authority.next_retirement_candidates().await.expect("wrap"),
        vec![stream.clone()]
    );
    authority
        .flush_checkpoint(id, WireHandledCount::from_storage(3))
        .await
        .expect("flush");
    assert_eq!(
        authority
            .load_resume_checkpoint(&stream)
            .await
            .expect("checkpoint"),
        Some(WireHandledCount::from_storage(3))
    );
    fixture.close().await;
}

#[tokio::test]
async fn retirement_terminalizes_complete_messages_and_removes_the_stream() {
    let fixture = IngressFixture::sqlite().await;
    let authority = fixture.authority().await;
    let (stream, id) = enroll(&authority, "retired-stream").await;
    let pending = seed_message(&fixture, id, 1, false).await;
    let complete = seed_message(&fixture, id, 2, true).await;
    assert_eq!(
        authority.forget_stream(&stream).await.expect("retire"),
        IngressRetirementOutcome::Deleted
    );
    assert!(!terminal(&fixture, pending).await);
    assert!(terminal(&fixture, complete).await);
    assert_eq!(
        fixture
            .optional_text("SELECT CAST(COUNT(*) AS TEXT) FROM ingress_sm_refs")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        authority.lookup_stream(&stream).await.expect("lookup"),
        None
    );
    assert_eq!(
        authority.forget_stream(&stream).await.expect("again"),
        IngressRetirementOutcome::StreamMissing
    );
    fixture.close().await;
}

#[tokio::test]
async fn retirement_spans_pages() {
    let fixture = IngressFixture::sqlite().await;
    let authority = fixture.authority().await;
    let (stream, id) = enroll(&authority, "paged-stream").await;
    // More references than one retirement page holds (256).
    let mut keys = Vec::new();
    for position in 1..=260 {
        keys.push(seed_message(&fixture, id, position, true).await);
    }
    assert_eq!(
        authority.forget_stream(&stream).await.expect("retire"),
        IngressRetirementOutcome::Deleted
    );
    for key in keys {
        assert!(terminal(&fixture, key).await);
    }
    assert_eq!(
        fixture
            .optional_text("SELECT CAST(COUNT(*) AS TEXT) FROM ingress_sm_refs")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        authority.lookup_stream(&stream).await.expect("lookup"),
        None
    );
    fixture.close().await;
}
