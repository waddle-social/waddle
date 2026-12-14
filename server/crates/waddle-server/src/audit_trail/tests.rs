use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::CallId;
use waddle_xmpp::xep::xep0421::OccupantId;

use super::{
    AccountSubject, AuditActor, AuditFilters, AuditRecord, AuditResult, AuditTrailError,
    AuditTrailStore, CallAdmin, CallAuditEvent, CallParticipant, ModerationActor,
    ModerationAuditEvent, ModerationAuditRecord, RoomOccupant, SfuId,
};
use crate::db::Database;

fn account() -> AccountSubject {
    AccountSubject {
        account: "alice@owner.example".parse().expect("jid"),
        tenant: TenantId::parse("owner.example").expect("tenant"),
        room_occupant: None,
    }
}

fn record(at: i64) -> AuditRecord {
    AuditRecord::new_call(
        at,
        CallId::try_new("meeting@muc.owner.example").expect("id"),
        None,
        CallAuditEvent::Started {
            actor: AuditActor::Participant(CallParticipant::Member(AccountSubject {
                room_occupant: Some(RoomOccupant {
                    room: "meeting@muc.owner.example".parse().expect("room"),
                    occupant_id: OccupantId::new("opaque-occupant"),
                }),
                ..account()
            })),
            sfu: SfuId::from_uuid(Uuid::from_u128(42)),
            result: AuditResult::Succeeded,
        },
    )
    .expect("record")
}

// The real moderation payload enum belongs to #2036. This test implements
// the same typed extension contract without inventing production behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TestModerationPayload {
    affected_items: u32,
}

impl ModerationAuditEvent for TestModerationPayload {
    fn event_type(&self) -> &'static str {
        "test_moderation"
    }
}

fn moderation_record(
    at: i64,
    space: &str,
    room: Option<&str>,
) -> ModerationAuditRecord<TestModerationPayload> {
    ModerationAuditRecord {
        record_id: Uuid::new_v4(),
        occurred_at_ms: at,
        space: space.parse().expect("space"),
        room: room.map(|value| value.parse().expect("room")),
        correlation_id: Uuid::from_u128(100),
        trace_id: None,
        actor: ModerationActor::Account(account()),
        subject: Some(account()),
        result: AuditResult::Succeeded,
        event: TestModerationPayload { affected_items: 1 },
    }
}

#[tokio::test]
async fn owner_audit_pages_do_not_wait_for_the_tenant_writer() {
    let db = Database::in_memory("audit-reader").await.expect("db");
    let store = AuditTrailStore::new(db.clone());
    db.write(|tx| AuditTrailStore::append(tx, &record(100)))
        .await
        .expect("committed audit entry");
    let writer = db.begin().await.expect("hold the tenant writer");
    for export in [false, true] {
        let filters = AuditFilters {
            from_ms: None,
            until_ms: None,
            actor: Some("alice@owner.example".into()),
            subject: None,
            event_type: None,
            room: None,
            call_id: None,
            binding_id: None,
            after_cursor: None,
            page_size: 10,
        };
        let page = tokio::time::timeout(
            Duration::from_secs(5),
            store.read_call_page(CallAdmin::TenantOwner(account()), filters, export),
        )
        .await
        .expect("owner reads must use a reader connection")
        .expect("read committed records");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].cursor.occurred_at_ms, 100);
    }
    writer.rollback().await.expect("release the tenant writer");
}

#[tokio::test]
async fn retention_deletes_old_records_of_both_kinds_but_never_the_cutoff() {
    let db = Database::in_memory("audit-retention").await.expect("db");
    let store = AuditTrailStore::new(db.clone());
    let space = "team@spaces.owner.example";
    let room = "meeting@muc.owner.example";
    let old_call = record(99);
    let retained_call = record(100);
    let old_moderation = moderation_record(99, space, Some(room));
    let retained_moderation = moderation_record(100, space, None);
    let mut other_space = moderation_record(
        101,
        "other@spaces.owner.example",
        Some("other@muc.owner.example"),
    );
    other_space.actor = ModerationActor::Automod;
    other_space.subject = None;
    let (calls, moderations) = (
        [old_call.clone(), retained_call.clone()],
        [
            old_moderation.clone(),
            retained_moderation.clone(),
            other_space.clone(),
        ],
    );
    db.write(move |tx| {
        for record in &calls {
            AuditTrailStore::append(tx, record)?;
        }
        for record in &moderations {
            AuditTrailStore::append_moderation(tx, record)?;
        }
        Ok::<_, AuditTrailError>(())
    })
    .await
    .expect("append");
    assert_eq!(
        store.read_call_lifecycle(10).await.expect("read"),
        vec![retained_call.clone(), old_call]
    );
    assert_eq!(
        store
            .read_moderation(&retained_moderation.space, 10)
            .await
            .expect("read"),
        vec![retained_moderation.clone(), old_moderation]
    );
    assert_eq!(store.prune_batch_before(100, 512).await.expect("prune"), 2);
    assert_eq!(
        store.read_call_lifecycle(10).await.expect("read"),
        vec![retained_call]
    );
    assert_eq!(
        store
            .read_moderation(&retained_moderation.space, 10)
            .await
            .expect("read"),
        vec![retained_moderation]
    );
    assert_eq!(
        store
            .read_moderation(&other_space.space, 10)
            .await
            .expect("read"),
        vec![other_space]
    );
    assert_eq!(
        store
            .prune_batch_before(100, 512)
            .await
            .expect("repeat prune"),
        0
    );
}
