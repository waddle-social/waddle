//! The audit transaction seam; the caller owns both the action and its audit append.
use opentelemetry::trace::TraceId;
use uuid::Uuid;
use waddle_broker_core::identity::TenantId;
use waddle_server::audit_trail::{
    AccountSubject, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailStore,
    CallAuditEvent, CallEndReason, CallParticipant, GuestInvitationId, GuestSubject,
    ParticipantLeaveReason, RoomOccupant, SfuId,
};
use waddle_server::db::Database;
use waddle_sfu::{CallCorrelationId, CallId};
use waddle_xmpp::xep::xep0421::OccupantId;

fn participant(account: &str, tenant: &str, visitor: bool) -> CallParticipant {
    let account = AccountSubject {
        account: account.parse().expect("account"),
        tenant: TenantId::parse(tenant).expect("tenant"),
        room_occupant: Some(RoomOccupant {
            room: "meeting@muc.owner.example".parse().expect("room"),
            occupant_id: OccupantId::new("opaque-room-identity"),
        }),
    };
    if visitor {
        CallParticipant::Visitor(account)
    } else {
        CallParticipant::Member(account)
    }
}

fn make_record(at: i64, event: CallAuditEvent) -> AuditRecord {
    AuditRecord::new_call(
        at,
        CallId::try_new("meeting@muc.owner.example").expect("call"),
        Some(TraceId::from(42u128)),
        event,
    )
    .expect("valid audit record")
}

#[tokio::test]
async fn call_audit_records_commit_and_rollback_with_the_callers_action() {
    let db = Database::in_memory("audit-actions").await.expect("db");
    let store = AuditTrailStore::new(db.clone());
    let actor = AuditActor::Participant(participant("alice@owner.example", "owner.example", false));
    let events = [
        CallAuditEvent::Started {
            actor: actor.clone(),
            sfu: SfuId::from_uuid(Uuid::from_u128(100)),
            result: AuditResult::Succeeded,
        },
        CallAuditEvent::ParticipantJoined {
            actor: actor.clone(),
            subject: participant("bob@visitor.example", "visitor.example", true),
            result: AuditResult::Succeeded,
        },
        CallAuditEvent::ParticipantLeft {
            actor: actor.clone(),
            subject: participant("bob@visitor.example", "visitor.example", true),
            reason: ParticipantLeaveReason::Left,
            result: AuditResult::Succeeded,
        },
        CallAuditEvent::Ended {
            actor,
            reason: CallEndReason::LastParticipantLeft,
            result: AuditResult::Succeeded,
        },
    ];
    let mut committed = Vec::new();
    for (index, event) in events.into_iter().enumerate() {
        let record = make_record(i64::try_from(index).expect("index") + 100, event);
        let mut tx = db.begin().await.expect("begin");
        // Stand-in for a future durable call lifecycle mutation. Both writes must
        // be in the same transaction, not independently committed by a logger.
        tx.execute(
            "CREATE TABLE IF NOT EXISTS audit_test_actions (id TEXT PRIMARY KEY)",
            (),
        )
        .await
        .expect("test action table");
        tx.execute(
            "INSERT INTO audit_test_actions (id) VALUES (?)",
            waddle_server::db_params![record.record_id().to_string()],
        )
        .await
        .expect("action");
        AuditTrailStore::append(&mut tx, &record)
            .await
            .expect("append");
        tx.rollback().await.expect("rollback");
        assert_eq!(
            store.read_call_lifecycle(10).await.expect("read"),
            committed
        );

        let mut tx = db.begin().await.expect("begin");
        tx.execute(
            "CREATE TABLE IF NOT EXISTS audit_test_actions (id TEXT PRIMARY KEY)",
            (),
        )
        .await
        .expect("test action table");
        tx.execute(
            "INSERT INTO audit_test_actions (id) VALUES (?)",
            waddle_server::db_params![record.record_id().to_string()],
        )
        .await
        .expect("rolled-back action id did not survive");
        AuditTrailStore::append(&mut tx, &record)
            .await
            .expect("append");
        tx.commit().await.expect("commit");
        committed.insert(0, record);
        assert_eq!(
            store.read_call_lifecycle(10).await.expect("read"),
            committed
        );
    }
    let rows = db.guard().await.expect("guard");
    let mut rows = rows
        .query("SELECT count(*) FROM audit_test_actions", ())
        .await
        .expect("query");
    assert_eq!(
        rows.next()
            .await
            .expect("row")
            .expect("count")
            .get::<i64>(0)
            .expect("count"),
        4
    );
    assert_eq!(
        committed[0].correlation_id(),
        &CallCorrelationId::for_call(committed[0].call_id())
    );
    assert_eq!(committed[0].trace_id(), Some(TraceId::from(42u128)));
}

#[tokio::test]
async fn visitor_audit_is_written_only_to_the_room_owners_database() {
    let owner_db = Database::in_memory("call-owner").await.expect("db");
    let visitor_db = Database::in_memory("visitor-home").await.expect("db");
    let owner = AuditTrailStore::new(owner_db.clone());
    let home = AuditTrailStore::new(visitor_db);
    let subject = participant("bob@visitor.example", "visitor.example", true);
    let record = make_record(
        100,
        CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Participant(subject.clone()),
            subject,
            result: AuditResult::Succeeded,
        },
    );
    let mut owner_tx = owner_db.begin().await.expect("owner tx");
    AuditTrailStore::append(&mut owner_tx, &record)
        .await
        .expect("append");
    owner_tx.commit().await.expect("commit");
    assert_eq!(
        owner.read_call_lifecycle(10).await.expect("owner trail"),
        vec![record]
    );
    assert!(home
        .read_call_lifecycle(10)
        .await
        .expect("visitor trail")
        .is_empty());
}

#[tokio::test]
async fn duplicate_record_id_cannot_overwrite_audit() {
    let db = Database::in_memory("audit-duplicates").await.expect("db");
    let store = AuditTrailStore::new(db.clone());
    let record = make_record(
        100,
        CallAuditEvent::Ended {
            actor: AuditActor::Participant(participant(
                "alice@owner.example",
                "owner.example",
                false,
            )),
            reason: CallEndReason::LastParticipantLeft,
            result: AuditResult::Succeeded,
        },
    );
    let mut tx = db.begin().await.expect("tx");
    AuditTrailStore::append(&mut tx, &record)
        .await
        .expect("append");
    tx.commit().await.expect("commit");
    // The failed append must prevent the caller from committing its action.
    let conn = db.guard().await.expect("guard");
    conn.execute(
        "CREATE TABLE audit_test_failures (id INTEGER PRIMARY KEY)",
        (),
    )
    .await
    .expect("action table");
    let mut tx = db.begin().await.expect("tx");
    tx.execute("INSERT INTO audit_test_failures (id) VALUES (1)", ())
        .await
        .expect("action");
    assert!(AuditTrailStore::append(&mut tx, &record).await.is_err());
    tx.rollback().await.expect("rollback");
    let mut rows = conn
        .query("SELECT count(*) FROM audit_test_failures", ())
        .await
        .expect("query");
    assert_eq!(
        rows.next()
            .await
            .expect("row")
            .expect("count")
            .get::<i64>(0)
            .expect("count"),
        0
    );
    assert_eq!(
        store.read_call_lifecycle(10).await.expect("read"),
        vec![record]
    );
}

fn account() -> AccountSubject {
    AccountSubject {
        account: "alice@owner.example".parse().expect("jid"),
        tenant: TenantId::parse("owner.example").expect("tenant"),
        room_occupant: None,
    }
}

#[tokio::test]
async fn lifecycle_reads_skip_other_call_kind_events() {
    let db = Database::in_memory("audit-lifecycle-read")
        .await
        .expect("db");
    let store = AuditTrailStore::new(db.clone());
    let record = make_record(
        100,
        CallAuditEvent::Ended {
            actor: AuditActor::Service(AuditService::SfuWebhook),
            reason: CallEndReason::LastParticipantLeft,
            result: AuditResult::Succeeded,
        },
    );
    let mut tx = db.begin().await.expect("tx");
    AuditTrailStore::append(&mut tx, &record)
        .await
        .expect("append");
    // Stand-in for a tenant-wide call-policy event to be modeled by #3334.
    tx.execute(
        "INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, payload_json, correlation_id) \
         VALUES (?, 101, 'call', 'call_policy_changed', '{}', 'policy-correlation')",
        waddle_server::db_params![Uuid::new_v4().to_string()],
    )
    .await
    .expect("append other call event");
    tx.commit().await.expect("commit");
    assert_eq!(
        store.read_call_lifecycle(1).await.expect("lifecycle read"),
        vec![record]
    );
}

#[test]
fn a_participants_room_must_match_the_calls_room() {
    let mut account = account();
    account.room_occupant = Some(RoomOccupant {
        room: "other@muc.owner.example".parse().expect("room"),
        occupant_id: OccupantId::new("opaque-occupant"),
    });
    let result = AuditRecord::new_call(
        1,
        CallId::try_new("meeting@muc.owner.example").expect("call"),
        None,
        CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Service(AuditService::SfuWebhook),
            subject: CallParticipant::Member(account),
            result: AuditResult::Succeeded,
        },
    );
    assert!(result.is_err());
}

#[test]
fn a_room_participants_occupant_identity_is_required_but_direct_calls_have_none() {
    let call = CallId::try_new("meeting@muc.owner.example").expect("call");
    let event = CallAuditEvent::ParticipantJoined {
        actor: AuditActor::Service(AuditService::SfuWebhook),
        subject: CallParticipant::Member(account()),
        result: AuditResult::Succeeded,
    };
    assert!(AuditRecord::new_call(1, call.clone(), None, event.clone()).is_err());
    let invalid_actor = CallAuditEvent::Started {
        actor: AuditActor::Participant(CallParticipant::Member(account())),
        sfu: SfuId::from_uuid(Uuid::from_u128(42)),
        result: AuditResult::Succeeded,
    };
    assert!(AuditRecord::new_call(1, call, None, invalid_actor).is_err());
    let direct = CallId::try_new("alice@owner.example::session").expect("direct call");
    let direct_record =
        AuditRecord::new_call(1, direct.clone(), None, event).expect("direct participant");
    assert!(direct_record.room().is_none());
    let mut room_account = account();
    room_account.room_occupant = Some(RoomOccupant {
        room: "meeting@muc.owner.example".parse().expect("room"),
        occupant_id: OccupantId::new("opaque-occupant"),
    });
    let mismatched = CallAuditEvent::ParticipantJoined {
        actor: AuditActor::Service(AuditService::SfuWebhook),
        subject: CallParticipant::Member(room_account),
        result: AuditResult::Succeeded,
    };
    assert!(AuditRecord::new_call(1, direct, None, mismatched).is_err());
}

#[tokio::test]
async fn guest_subject_persists_temporary_identity_and_invitation() {
    let db = Database::in_memory("audit-guest").await.expect("db");
    let store = AuditTrailStore::new(db.clone());
    let room = "meeting@muc.owner.example";
    let record = AuditRecord::new_call(
        1,
        CallId::try_new(room).expect("call"),
        None,
        CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Service(AuditService::SfuWebhook),
            subject: CallParticipant::Guest(GuestSubject {
                temporary_jid: "temp@owner.example/guest".parse().expect("jid"),
                invitation: GuestInvitationId::from_uuid(Uuid::from_u128(101)),
                room_occupant: RoomOccupant {
                    room: room.parse().expect("room"),
                    occupant_id: OccupantId::new("opaque-guest-occupant"),
                },
            }),
            result: AuditResult::Succeeded,
        },
    )
    .expect("record");
    let mut tx = db.begin().await.expect("tx");
    AuditTrailStore::append(&mut tx, &record)
        .await
        .expect("append");
    tx.commit().await.expect("commit");
    assert_eq!(
        store.read_call_lifecycle(10).await.expect("read"),
        vec![record]
    );
}
