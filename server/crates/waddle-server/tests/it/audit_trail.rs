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
    assert!(AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        &ParticipantSid::try_new("PA_legacy").expect("legacy SID"),
        None,
    )
    .await
    .expect("untracked legacy receipt has no contradictory durable state"));
    AuditTrailStore::admit_participant(&mut tx, &binding, &admission)
        .await
        .expect("admission");
    let unseen_sid = ParticipantSid::try_new("PA_unseen").expect("unseen SID");
    assert!(!AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        &unseen_sid,
        None
    )
    .await
    .expect("tracked SID-only receipt has no generation proof"));
    assert!(AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        &unseen_sid,
        Some(generation)
    )
    .await
    .expect("inline receipt proves current generation"));
    assert!(!AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        &unseen_sid,
        Some(OccupancySessionGeneration::mint())
    )
    .await
    .expect("different signed generation is not current"));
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
        .expect("old leave must not clear the joined successor"),
        ParticipantObservation::Stale
    );
    assert!(!AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        first.participant_sid.as_ref().expect("old SID"),
        None,
    )
    .await
    .expect("deferred old receipt cannot clear joined successor"));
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
    // Provider time and local acceptance time are distinct. A stable
    // snapshot at local 5001 has no provider timestamp; its exact leave
    // from the provider's earlier clock must still be accepted.
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_third", 4),
            5002,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("exact leave with provider clock behind local receipt"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_third", 4),
            5002,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("exact departure retry with no successor"),
        ParticipantObservation::Duplicate
    );
    assert!(AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        &ParticipantSid::try_new("PA_third").expect("departed SID"),
        None,
    )
    .await
    .expect("current exact departure may retry its projection"));
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_delayed_again", 3),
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
    assert!(!AuditTrailStore::mark_participant_removal(
        &mut tx, &binding, &intent_id, &identity, &fourth
    )
    .await
    .expect("queued job alone does not authorize attribution"));
    // This focused store test supplies the durable reservation fixture
    // that CallBindingAuthority would normally establish before the RPC.
    tx.execute(
        "UPDATE call_sfu_bindings SET provider_operation_token=?, provider_operation_key=?, provider_operation_identity=?, provider_retry_after_ms=10000, provider_operation_attempt=1 WHERE binding_id=?",
        waddle_server::db_params![Uuid::new_v4().to_string(), intent_id.as_str(), identity.as_jid().as_str(), binding.id.to_string()],
    ).await.expect("exact participant operation reservation");
    let provider_occupancy = ObservedCallSids {
        room_sid: None,
        ..fourth.clone()
    };
    assert!(AuditTrailStore::prepare_observed_participant_removal(
        &mut tx,
        &binding,
        &intent_id,
        &identity,
        &provider_occupancy,
        9400,
    )
    .await
    .expect("exact occupied SID and generation resolve unambiguous joined row"));
    let marked = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("marked exact removal");
    AuditTrailStore::clear_participant_removal(&mut tx, binding.id, &intent_id)
        .await
        .expect("do not discard live uncertainty");
    AuditTrailStore::clear_unowned_participant_removals(&mut tx, binding.id)
        .await
        .expect("orphan cleanup retains owned marker");
    assert_eq!(
        AuditTrailStore::participant_snapshot(&mut tx, &binding)
            .await
            .expect("snapshot"),
        marked
    );
    AuditTrailStore::finish_participant_removal(&mut tx, &binding, &intent_id, 9500, actor.clone())
        .await
        .expect("confirm exact removal while claim is owned");
    assert!(AuditTrailStore::is_departed_exact_participant(
        &mut tx, &binding, &intent_id, &identity, &fourth
    )
    .await
    .expect("exact eligible cleanup may target an already recorded departure"));
    assert!(!AuditTrailStore::is_departed_exact_participant(
        &mut tx, &binding, &intent_id, &identity, &second
    )
    .await
    .expect("cleanup for another SID is not authorized by this intent"));

    tx.execute(
        "UPDATE call_sfu_bindings SET provider_operation_token=NULL, provider_operation_key=NULL, provider_operation_identity=NULL, provider_retry_after_ms=0, provider_operation_attempt=0 WHERE binding_id=?",
        waddle_server::db_params![binding.id.to_string()],
    ).await.expect("release fixture reservation");
    tx.commit().await.expect("commit confirmed removal");
    let records = trail.read_call_lifecycle(20).await.expect("read");
    assert_eq!(records.len(), 8);
    assert!(matches!(
        records[0].event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::RemovedDisplacedDevice,
            ..
        }
    ));
    // The provider's 7-second event is newer than its own 6-second
    // watermark, irrespective of the 9500 local removal receipt.
    let mut tx = db.begin_immediate().await.expect("begin");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &observation("PA_next_provider_event", 7),
            9501,
            actor.clone()
        )
        .await
        .expect("provider clock not poisoned by local RPC completion"),
        ParticipantObservation::Applied
    );
    tx.rollback()
        .await
        .expect("rollback independent clock test");
    // Two distinct receipts in the same provider second are insufficient
    // to order SIDs, but the matching join and leave prove this short
    // admitted session existed even if no occupancy snapshot caught it.
    let short = observation("PA_short", 6);
    for commit in [false, true] {
        let mut tx = db.begin_immediate().await.expect("begin");
        assert_eq!(
            AuditTrailStore::observe_participant_join(
                &mut tx,
                &binding,
                &identity,
                &short,
                9501,
                actor.clone()
            )
            .await
            .expect("retain ambiguous admitted join"),
            ParticipantObservation::Ambiguous
        );
        assert_eq!(
            AuditTrailStore::observe_participant_leave(
                &mut tx,
                &binding,
                &identity,
                &short,
                9502,
                actor.clone(),
                ParticipantLeaveReason::Left
            )
            .await
            .expect("matching short departure settles both events"),
            ParticipantObservation::Applied
        );
        assert_eq!(
            AuditTrailStore::observe_participant_join(
                &mut tx,
                &binding,
                &identity,
                &short,
                9503,
                actor.clone()
            )
            .await
            .expect("short session tombstone cannot rejoin"),
            ParticipantObservation::Stale
        );
        if commit {
            tx.commit().await.expect("commit pair");
        } else {
            tx.rollback().await.expect("roll back pair");
            assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 8);
        }
    }
    let short_records = trail.read_call_lifecycle(20).await.expect("read");
    assert_eq!(short_records.len(), 10);
    assert!(matches!(
        short_records[0].event(),
        CallAuditEvent::ParticipantLeft {
            reason: ParticipantLeaveReason::Left,
            ..
        }
    ));
    assert!(matches!(
        short_records[1].event(),
        CallAuditEvent::ParticipantJoined { .. }
    ));
    let mut tx = db.begin_immediate().await.expect("begin");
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
            9501,
            actor.clone()
        )
        .await
        .expect("ambiguous same-second SID"),
        ParticipantObservation::Ambiguous
    );
    let pending = AuditTrailStore::participant_snapshot(&mut tx, &binding)
        .await
        .expect("pending receipt");
    assert_ne!(
        pending, before_ambiguous,
        "retain pending receipt for short sessions"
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
            9501,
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
        snapshot, pending,
        "duplicate ambiguous receipt does not change pending evidence"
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
        &mut tx, &binding, &snapshot, &room_sid, &occupancy, 9501,
    )
    .await
    .expect("provider confirms new SID");
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &fourth,
            9502,
            actor.clone()
        )
        .await
        .expect("exact old tombstone"),
        ParticipantObservation::Stale
    );
    let competing_short = observation("PA_short_while_joined", 6);
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &binding,
            &identity,
            &competing_short,
            9502,
            actor.clone()
        )
        .await
        .expect("unordered receipt remains pending"),
        ParticipantObservation::Ambiguous
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &binding,
            &identity,
            &competing_short,
            9503,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("short session auditable without clearing another joined SID"),
        ParticipantObservation::HistoricalDeparture
    );
    assert!(!AuditTrailStore::departure_projection_current(
        &mut tx,
        &binding,
        &identity,
        &room_sid,
        competing_short.participant_sid.as_ref().expect("SID"),
        None
    )
    .await
    .expect("short historical departure cannot clear joined projection"));
    tx.commit().await.expect("commit removal and reconcile");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 13);

    let mut tx = db.begin_immediate().await.expect("begin");
    let refreshed = CallBindingStore::admit_existing(&mut tx, &call, 9503)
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
            9504,
            actor.clone()
        )
        .await
        .expect("superseded exact SID"),
        ParticipantObservation::Stale
    );
    // The historical exact live participant may still depart, but once
    // tombstoned a duplicate receipt no longer owns projection cleanup:
    // a newer generation has already been authorized even before joining.
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &refreshed,
            &identity,
            &fifth,
            9504,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("historical exact live leave is still auditable"),
        ParticipantObservation::HistoricalDeparture
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &refreshed,
            &identity,
            &fifth,
            9504,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("superseded tombstone does not retry projection cleanup"),
        ParticipantObservation::Stale
    );
    assert!(!AuditTrailStore::departure_projection_current(
        &mut tx,
        &refreshed,
        &identity,
        &room_sid,
        fifth.participant_sid.as_ref().expect("departed SID"),
        None,
    )
    .await
    .expect("deferred historical departure cannot clear newer admitted generation"));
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
        ..observation("PA_sixth", 2)
    };
    assert_eq!(
        AuditTrailStore::observe_participant_join(
            &mut tx,
            &refreshed,
            &identity,
            &sixth,
            9505,
            actor.clone()
        )
        .await
        .expect("fresh authorized generation uses its own provider clock"),
        ParticipantObservation::Applied
    );
    tx.commit().await.expect("commit replacement admission");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 15);

    // The complete stable provider sample proves which exact historical
    // admitted generation is connected; no signaling projection is
    // authorized, and stale or unknown snapshot evidence remains fenced.
    let historical = ObservedCallSids {
        observed_event_at: None,
        ..observation("PA_historical", 7)
    };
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
            10000
        )
        .await
        .expect("exact stable media sample replaces disproven durable SID"),
        ParticipantObservation::Applied
    );
    assert_eq!(
        AuditTrailStore::observe_participant_leave(
            &mut tx,
            &refreshed,
            &identity,
            &sixth,
            10001,
            actor.clone(),
            ParticipantLeaveReason::Left
        )
        .await
        .expect("late old tombstone cannot clear current participant"),
        ParticipantObservation::Stale
    );
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx,
            &refreshed,
            &before,
            &identity,
            &historical,
            10002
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
            &mut tx, &refreshed, &fresh, &identity, &fifth, 10003
        )
        .await
        .expect("historical tombstone preserved"),
        ParticipantObservation::Stale
    );
    let unknown = ObservedCallSids {
        media_generation: Some(OccupancySessionGeneration::mint()),
        ..observation("PA_unadmitted", 7)
    };
    assert_eq!(
        AuditTrailStore::recover_participant_for_removal(
            &mut tx, &refreshed, &fresh, &identity, &unknown, 10004
        )
        .await
        .expect("provider sample cannot authorize unknown generation"),
        ParticipantObservation::MissingAdmission
    );
    tx.commit().await.expect("commit historical recovery");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 17);

    // A known no-op settles only its own exact marker. A terminal queue
    // job cannot create fresh attribution; terminal cleanup uses its actual
    // departure reason even when former removal jobs existed.
    let historical_intent = CallTeardownIntentLite {
        call_id: call.clone(),
        binding_id: Some(binding.id),
        target: TeardownTargetLite::DisplacedParticipant {
            identity: identity.clone(),
            participant_sid: historical.participant_sid.clone(),
        },
        generation: None,
        room_sid: historical.room_sid.clone(),
        occupant_session: historical.media_generation,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let historical_intent_id = CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("outbox")
        .enqueue(historical_intent.into())
        .await
        .expect("intent");
    let mut tx = db.begin_immediate().await.expect("begin");
    tx.execute(
        "UPDATE call_sfu_bindings SET provider_operation_token=?, provider_operation_key=?, provider_operation_identity=?, provider_retry_after_ms=12000, provider_operation_attempt=1 WHERE binding_id=?",
        waddle_server::db_params![Uuid::new_v4().to_string(), historical_intent_id.as_str(), identity.as_jid().as_str(), binding.id.to_string()],
    ).await.expect("durable operation fixture");
    let before_mark = AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
        .await
        .expect("before mark");
    assert!(AuditTrailStore::mark_participant_removal(
        &mut tx,
        &refreshed,
        &historical_intent_id,
        &identity,
        &historical
    )
    .await
    .expect("eligible exact job"));
    // Clearing an unrelated intent is never another intent's settlement.
    AuditTrailStore::clear_participant_removal(&mut tx, binding.id, &intent_id)
        .await
        .expect("unrelated intent");
    assert_ne!(
        AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
            .await
            .expect("marked"),
        before_mark
    );
    // A reclaimed intent has a different provider-operation token.
    // The prior marker must not describe the new execution without fresh
    // exact provider proof; settling the old marker produces no departure.
    tx.execute(
        "UPDATE call_sfu_bindings SET provider_operation_token=? WHERE binding_id=?",
        waddle_server::db_params![Uuid::new_v4().to_string(), binding.id.to_string()],
    )
    .await
    .expect("new operation reservation fixture");
    AuditTrailStore::finish_participant_removal(
        &mut tx,
        &refreshed,
        &historical_intent_id,
        10005,
        actor.clone(),
    )
    .await
    .expect("unowned earlier marker cannot attribute new confirmation");
    assert_eq!(
        AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
            .await
            .expect("cleared stale marker"),
        before_mark
    );
    assert!(AuditTrailStore::mark_participant_removal(
        &mut tx,
        &refreshed,
        &historical_intent_id,
        &identity,
        &historical
    )
    .await
    .expect("fresh exact proof marks current claim"));
    // Model the durable boundary where a queue row has already become
    // terminal but its earlier uncertainty reservation is still present.
    // No new marker may be created, and the earlier marker remains until
    // the exact operation is definitively settled.
    let still_owned = AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
        .await
        .expect("owned marker");
    tx.execute(
        "UPDATE call_teardown_outbox SET status='done' WHERE intent_id=?",
        waddle_server::db_params![historical_intent_id.as_str()],
    )
    .await
    .expect("terminal job fixture");
    assert!(!AuditTrailStore::mark_participant_removal(
        &mut tx,
        &refreshed,
        &historical_intent_id,
        &identity,
        &historical
    )
    .await
    .expect("terminal outbox job cannot mark a participant"));
    AuditTrailStore::clear_participant_removal(&mut tx, binding.id, &historical_intent_id)
        .await
        .expect("terminal row alone does not discard live uncertainty");
    assert_eq!(
        AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
            .await
            .expect("snapshot"),
        still_owned
    );
    tx.execute(
        "UPDATE call_sfu_bindings SET provider_operation_token=NULL, provider_operation_key=NULL, provider_operation_identity=NULL, provider_retry_after_ms=0, provider_operation_attempt=0 WHERE binding_id=?",
        waddle_server::db_params![binding.id.to_string()],
    ).await.expect("provider known no-op releases exact claim");
    AuditTrailStore::clear_participant_removal(&mut tx, binding.id, &historical_intent_id)
        .await
        .expect("settle released intent");
    assert_eq!(
        AuditTrailStore::participant_snapshot(&mut tx, &refreshed)
            .await
            .expect("cleared"),
        before_mark
    );
    tx.commit().await.expect("commit no-op settlement");
    assert_eq!(trail.read_call_lifecycle(20).await.expect("read").len(), 17);

    let mut tx = db.begin_immediate().await.expect("begin");
    assert!(
        CallBindingStore::end(&mut tx, binding.id, 11000, BindingEndReason::Completed)
            .await
            .expect("end")
    );
    AuditTrailStore::close_participants(
        &mut tx,
        &binding,
        11000,
        actor,
        ParticipantLeaveReason::Left,
    )
    .await
    .expect("close");
    tx.commit().await.expect("commit end");
    let records = trail.read_call_lifecycle(20).await.expect("read");
    assert_eq!(records.len(), 18);
    assert!(
        matches!(records[0].event(), CallAuditEvent::ParticipantLeft {
        subject: recorded, reason: ParticipantLeaveReason::Left, ..
    } if recorded == &subject)
    );
}

#[tokio::test]
async fn explicit_removal_provenance_is_preserved_across_provider_confirmation() {
    use waddle_server::audit_trail::{AuthorizedParticipant, ParticipantObservation};
    use waddle_server::call_binding::{CallBindingStore, ProviderDescriptor};
    use waddle_server::call_teardown_outbox::CallTeardownOutboxStore;
    use waddle_sfu::{
        ApiKey, CallTeardownIntentLite, Identity, ObservedCallSids, ParticipantRemovalCause,
        ParticipantSid, RoomSid, TeardownTargetLite, UnboundOccupantPolicy, WebsocketUrl,
    };
    use waddle_xmpp_core::OccupancySessionGeneration;

    let db = Database::in_memory("explicit-removal-provenance")
        .await
        .expect("db");
    let trail = AuditTrailStore::new(db.clone());
    let subject = participant("bob@visitor.example", "visitor.example", true);
    let identity = Identity::from_jid("bob@visitor.example/laptop".parse().expect("jid"));
    let generation = OccupancySessionGeneration::mint();
    let admission = AuthorizedParticipant {
        identity: identity.clone(),
        generation: Some(generation),
        subject,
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
    let room_sid = RoomSid::try_new("RM_room").expect("room");
    assert!(
        CallBindingStore::observe_room(&mut tx, binding.id, &room_sid)
            .await
            .expect("observe room")
    );
    AuditTrailStore::admit_participant(&mut tx, &binding, &admission)
        .await
        .expect("admit");
    tx.commit().await.expect("commit");
    let outbox = CallTeardownOutboxStore::try_new(db.clone())
        .await
        .expect("outbox");

    for (index, cause, expected) in [
        (
            1_i64,
            ParticipantRemovalCause::Moderation,
            ParticipantLeaveReason::RemovedByModeration,
        ),
        (
            2_i64,
            ParticipantRemovalCause::AuthorizationRevoked,
            ParticipantLeaveReason::RemovedStaleAuthorization,
        ),
    ] {
        let seconds = index * 2;
        let at = seconds * 1000;
        let evidence = ObservedCallSids {
            binding_id: Some(binding.id),
            room_sid: Some(room_sid.clone()),
            participant_sid: Some(ParticipantSid::try_new(format!("PA_{index}")).expect("SID")),
            media_generation: Some(generation),
            observed_event_at: chrono::DateTime::from_timestamp(seconds, 0),
        };
        let mut tx = db.begin_immediate().await.expect("begin");
        assert_eq!(
            AuditTrailStore::observe_participant_join(
                &mut tx,
                &binding,
                &identity,
                &evidence,
                at,
                AuditActor::Service(AuditService::SfuWebhook),
            )
            .await
            .expect("provider join"),
            ParticipantObservation::Applied
        );
        tx.commit().await.expect("join");
        let intent_id = outbox
            .enqueue(
                CallTeardownIntentLite {
                    call_id: call.clone(),
                    binding_id: Some(binding.id),
                    target: TeardownTargetLite::RemovedParticipant {
                        identity: identity.clone(),
                        participant_sid: evidence.participant_sid.clone(),
                        cause,
                    },
                    generation: None,
                    room_sid: evidence.room_sid.clone(),
                    occupant_session: Some(generation),
                    unbound_occupant: UnboundOccupantPolicy::Keep,
                    session: None,
                }
                .into(),
            )
            .await
            .expect("explicit removal intent");
        let mut tx = db.begin_immediate().await.expect("begin");
        tx.execute(
            "UPDATE call_sfu_bindings SET provider_operation_token=?, provider_operation_key=?, provider_operation_identity=?, provider_retry_after_ms=10000, provider_operation_attempt=1 WHERE binding_id=?",
            waddle_server::db_params![Uuid::new_v4().to_string(), intent_id.as_str(), identity.as_jid().as_str(), binding.id.to_string()],
        ).await.expect("exact reservation fixture");
        let guarded_provider = ObservedCallSids {
            room_sid: None,
            observed_event_at: None,
            ..evidence.clone()
        };
        assert!(AuditTrailStore::prepare_observed_participant_removal(
            &mut tx,
            &binding,
            &intent_id,
            &identity,
            &guarded_provider,
            at + 1,
        )
        .await
        .expect("exact observed removal marker"));
        if cause == ParticipantRemovalCause::Moderation {
            assert_eq!(
                AuditTrailStore::observe_participant_leave(
                    &mut tx,
                    &binding,
                    &identity,
                    &evidence,
                    at + 2,
                    AuditActor::Service(AuditService::SfuWebhook),
                    ParticipantLeaveReason::Left,
                )
                .await
                .expect("provider departure settles marker"),
                ParticipantObservation::Applied
            );
        }
        AuditTrailStore::finish_participant_removal(
            &mut tx,
            &binding,
            &intent_id,
            at + 3,
            AuditActor::Service(AuditService::SignalingCleanup),
        )
        .await
        .expect("confirmation does not duplicate prior leave");
        tx.execute(
            "UPDATE call_sfu_bindings SET provider_operation_token=NULL, provider_operation_key=NULL, provider_operation_identity=NULL, provider_retry_after_ms=0, provider_operation_attempt=0 WHERE binding_id=?",
            waddle_server::db_params![binding.id.to_string()],
        ).await.expect("release exact reservation fixture");
        tx.commit().await.expect("settle");
        let records = trail.read_call_lifecycle(10).await.expect("read");
        assert_eq!(
            records.len(),
            usize::try_from(index * 2).expect("record count")
        );
        assert!(
            matches!(records[0].event(), CallAuditEvent::ParticipantLeft {
            actor: AuditActor::Service(_), reason, ..
        } if reason == &expected)
        );
    }
}
