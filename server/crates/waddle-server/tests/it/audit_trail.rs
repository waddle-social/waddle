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

#[tokio::test]
async fn durable_participant_observations_are_atomic_and_exactly_once() {
    use waddle_server::audit_trail::{AuthorizedParticipant, ParticipantObservation};
    use waddle_server::call_binding::{BindingEndReason, CallBindingStore, ProviderDescriptor};
    use waddle_server::call_teardown_outbox::CallTeardownOutboxStore;
    use waddle_sfu::{
        ApiKey, CallTeardownIntentLite, Identity, LiveParticipant, ObservedCallSids,
        ParticipantSid, RoomOccupancy, RoomSid, TeardownTargetLite, UnboundOccupantPolicy,
        WebsocketUrl,
    };
    use waddle_xmpp_core::OccupancySessionGeneration;

    let db = Database::in_memory("audit-participant-observations")
        .await
        .expect("db");
    let trail = AuditTrailStore::new(db.clone());
    let subject = participant("bob@visitor.example", "visitor.example", true);
    let identity = Identity::from_jid("bob@visitor.example/laptop".parse().expect("jid"));
    let generation = OccupancySessionGeneration::mint();
    let admission = AuthorizedParticipant {
        identity: identity.clone(),
        generation: Some(generation),
        subject: subject.clone(),
    };
    let descriptor = ProviderDescriptor::shared(
        WebsocketUrl::try_new("wss://sfu.example".parse().expect("url")).expect("endpoint"),
        &ApiKey::new("fixture-key"),
    )
    .expect("descriptor");
    let call = CallId::try_new("meeting@muc.owner.example").expect("call");
    let mut tx = db.begin_immediate().await.expect("begin");
    CallBindingStore::select_provider(&mut tx, Some(&descriptor), 1000, 10000)
        .await
        .expect("provider");
    let binding = CallBindingStore::bind(&mut tx, &call, 1001)
        .await
        .expect("binding");
    let room_sid = RoomSid::try_new("RM_room").expect("room sid");
    assert!(
        CallBindingStore::observe_room(&mut tx, binding.id, &room_sid)
            .await
            .expect("observe room")
    );
    let binding = CallBindingStore::binding_in(&mut tx, binding.id)
        .await
        .expect("read")
        .expect("binding");
    AuditTrailStore::admit_participant(&mut tx, &binding, &admission)
        .await
        .expect("admission");
    tx.commit().await.expect("commit admission");

    let observation = |sid: &str, seconds: i64| ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("RM_room").expect("room sid")),
        participant_sid: Some(ParticipantSid::try_new(sid).expect("participant sid")),
        media_generation: Some(generation),
        observed_event_at: chrono::DateTime::from_timestamp(seconds, 0),
    };
    let first = observation("PA_first", 2);
    let second = observation("PA_second", 3);
    let actor = AuditActor::Service(AuditService::SfuWebhook);
    let mut tx = db.begin_immediate().await.expect("begin");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &first,
            2001,
            actor.clone()
        )
        .await
        .expect("join"),
        ParticipantObservation::Applied
    );
    tx.rollback().await.expect("rollback");
    assert!(trail
        .read_call_lifecycle(20)
        .await
        .expect("read")
        .is_empty());

    let mut tx = db.begin_immediate().await.expect("begin");
    for expected in [
        ParticipantObservation::Applied,
        ParticipantObservation::Duplicate,
    ] {
        assert_eq!(
            AuditTrailStore::observe_participant_join(
                &mut tx,
                &binding,
                &identity,
                &first,
                2001,
                actor.clone()
            )
            .await
            .expect("join"),
            expected
        );
    }
    tx.commit().await.expect("commit");
    let records = trail.read_call_lifecycle(20).await.expect("read");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].binding_id(), Some(binding.id));
    assert!(
        matches!(records[0].event(), CallAuditEvent::ParticipantJoined { subject: recorded, .. } if recorded == &subject)
    );

    let mut tx = db.begin_immediate().await.expect("begin");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &second,
            3001,
            actor.clone()
        )
        .await
        .expect("replacement"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &first,
            3002,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("old leave"),
        ParticipantObservation::Duplicate
    );
    tx.commit().await.expect("commit replacement");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 3);

    let mut tx = db.begin_immediate().await.expect("begin");
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &second,
            4000,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("leave"),
        ParticipantObservation::Applied
    );
    tx.rollback().await.expect("rollback leave");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 3);

    let mut tx = db.begin_immediate().await.expect("begin");
    let stale_snapshot = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("snapshot before leave");
    let leave = observation("PA_second", 4);
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &leave,
            4002,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("leave"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_delayed", 3),
            4003,
            actor.clone()
        )
        .await
        .expect("delayed join"),
        ParticipantObservation::Stale
    );
    let third = LiveParticipant {
        identity: identity.clone(),
        participant_sid: Some(ParticipantSid::try_new("PA_third").expect("sid")),
        media_generation: Some(generation),
        binding_id: Some(binding.id),
    };
    let occupancy = RoomOccupancy {
        waddle: vec![third],
        foreign: 0,
    };
    AuditTrailStore::reconcile_participants(
        &mut tx,
        &binding,
        &stale_snapshot,
        &room_sid,
        &occupancy,
        5001,
    )
    .await
    .expect("stale snapshot ignored");
    tx.commit().await.expect("commit leave");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 4);

    let mut tx = db.begin_immediate().await.expect("begin");
    let snapshot = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("fresh snapshot");
    AuditTrailStore::reconcile_participants(
        &mut tx, &binding, &snapshot, &room_sid, &occupancy, 5001,
    )
    .await
    .expect("repair lost join");
    // Provider timestamps are whole seconds; even a reconciliation at 5001
    // must allow the exact 5-second leave rather than treating it as older.
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_third", 5),
            5002,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("same-second leave"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_delayed_again", 4),
            5003,
            actor.clone()
        )
        .await
        .expect("delayed join"),
        ParticipantObservation::Stale
    );
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_fourth", 6),
            6001,
            actor.clone()
        )
        .await
        .expect("new join"),
        ParticipantObservation::Applied
    );
    tx.commit().await.expect("commit reconciliation and leave");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 7);

    // A confirmed removal accepted midway through a second must not block
    // a definitive provider observation of a different SID in that second.
    let fourth = observation("PA_fourth", 6);
    let intent = CallTeardownIntentLite {
        call_id: call.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::DisplacedParticipant {
            identity: identity.clone(),
            participant_sid: fourth.participant_sid.clone(),
        },
        generation: None,
        room_sid: fourth.room_sid.clone(),
        occupant_session: Some(generation),
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let intent_id = CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("outbox")
        .enqueue(intent.into())
        .await
        .expect("intent");
    let mut tx = db.begin_immediate().await.expect("begin");
    assert!(AuditTrailStore::mark_participant_removal(
        &mut tx, &binding, &intent_id, &identity, &fourth
    )
    .await
    .expect("mark exact removal"));
    AuditTrailStore::finish_participant_removal(&mut tx, &binding, &intent_id, 6500, actor.clone())
        .await
        .expect("confirm exact removal");
    let fifth = observation("PA_fifth", 6);
    let before_ambiguous = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("before ambiguous receipts");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &fifth,
            6501,
            actor.clone()
        )
        .await
        .expect("ambiguous same-second SID"),
        ParticipantObservation::Ambiguous
    );
    let timeless_fifth = ObservedCallSids {
        observed_event_at: None,
        ..fifth.clone()
    };
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &timeless_fifth,
            6501,
            actor.clone()
        )
        .await
        .expect("ambiguous missing timestamp"),
        ParticipantObservation::Ambiguous
    );
    let snapshot = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("snapshot");
    assert_eq!(
        snapshot, before_ambiguous,
        "ambiguous receipts have no durable effects"
    );
    let occupancy = RoomOccupancy {
        waddle: vec![LiveParticipant {
            identity: identity.clone(),
            participant_sid: fifth.participant_sid.clone(),
            media_generation: Some(generation),
            binding_id: Some(binding.id),
        }],
        foreign: 0,
    };
    AuditTrailStore::reconcile_participants(
        &mut tx, &binding, &snapshot, &room_sid, &occupancy, 6501,
    )
    .await
    .expect("provider confirms new SID");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &fourth,
            6502,
            actor.clone()
        )
        .await
        .expect("exact old tombstone"),
        ParticipantObservation::Stale
    );
    tx.commit().await.expect("commit removal and reconcile");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 9);

    let mut tx = db.begin_immediate().await.expect("begin");
    let refreshed = CallBindingStore::admit_existing(&mut tx, &call, 6503)
        .await
        .expect("refresh")
        .expect("binding");
    let replacement_admission = AuthorizedParticipant {
        generation: Some(OccupancySessionGeneration::mint()),
        ..admission
    };
    AuditTrailStore::admit_participant(&mut tx, &refreshed, &replacement_admission)
        .await
        .expect("replacement admission");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &refreshed,
            &identity,
            &observation("PA_fifth", 6),
            6504,
            actor.clone()
        )
        .await
        .expect("superseded exact SID"),
        ParticipantObservation::Stale
    );
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &refreshed,
            &identity,
            &observation("PA_stale_generation", 7),
            7001,
            actor.clone()
        )
        .await
        .expect("superseded generation"),
        ParticipantObservation::Stale
    );
    let sixth = ObservedCallSids {
        media_generation: replacement_admission.generation,
        ..observation("PA_sixth", 6)
    };
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &refreshed,
            &identity,
            &sixth,
            6505,
            actor.clone()
        )
        .await
        .expect("fresh authorized generation within same second"),
        ParticipantObservation::Applied
    );
    tx.commit().await.expect("commit replacement admission");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 11);

    // An exact stable provider sample can recover a historical authorized
    // generation for removal, but cannot displace newer joined evidence or
    // override a changed durable snapshot while the provider probe was out.
    let historical = observation("PA_historical", 7);
    let mut tx = db.begin_immediate().await.expect("begin");
    let before = AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
        .await
        .expect("snapshot");
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx,
            &refreshed,
            &before,
            &identity,
            &historical,
            7000
        )
        .await
        .expect("active successor preserved"),
        ParticipantObservation::Stale
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &refreshed,
            &identity,
            &sixth,
            7001,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("successor departs"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx,
            &refreshed,
            &before,
            &identity,
            &historical,
            7002
        )
        .await
        .expect("changed snapshot fenced"),
        ParticipantObservation::Stale
    );
    let fresh = AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
        .await
        .expect("new snapshot");
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx, &refreshed, &fresh, &identity, &fifth, 7003
        )
        .await
        .expect("historical tombstone preserved"),
        ParticipantObservation::Stale
    );
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx,
            &refreshed,
            &fresh,
            &identity,
            &historical,
            7004
        )
        .await
        .expect("exact historical generation"),
        ParticipantObservation::Applied
    );
    tx.commit().await.expect("commit historical recovery");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 13);

    let mut tx = db.begin_immediate().await.expect("begin");
    assert!(
        CallBindingStore::end(&mut tx, binding.id, 8000, BindingEndReason::SfuFailed)
            .await
            .expect("end")
    );
    AuditTrailStore::close_participants(
        &mut tx,
        &binding,
        8000,
        actor,
        ParticipantLeaveReason::Removed,
    )
    .await
    .expect("close");
    tx.commit().await.expect("commit end");
    let records = trail.read_call_lifecycle(20).await.expect("read");
    assert_eq!(records.len(), 14);
    assert!(
        matches!(records[0].event(), CallAuditEvent::ParticipantLeft {
        subject: recorded, reason: ParticipantLeaveReason::Removed, ..
    } if recorded == &subject)
    );
}
