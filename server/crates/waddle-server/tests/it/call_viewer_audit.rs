//! #1585: the audit trail says whether a participant could publish media,
//! and records a voice grant or revoke that happens during the call.
#![cfg(feature = "test-support")]

use waddle_broker_core::identity::TenantId;
use waddle_server::audit_trail::{
    AccountSubject, AuditActor, AuditRecord, AuditResult, AuditService, AuditTrailStore,
    AuthorizedParticipant, CallAuditEvent, CallParticipant, ParticipantObservation, RoomOccupant,
};
use waddle_server::call_binding::{CallBinding, CallBindingStore, ProviderDescriptor};
use waddle_server::db::Database;
use waddle_server::test_support::commit_in;
use waddle_sfu::{
    ApiKey, CallId, Identity, MediaAccess, ObservedCallSids, ParticipantSid, RoomSid, WebsocketUrl,
};
use waddle_xmpp::xep::xep0421::OccupantId;
use waddle_xmpp_core::OccupancySessionGeneration;

const ROOM: &str = "townhall@muc.owner.example";

struct Seat {
    admission: AuthorizedParticipant,
    sid: &'static str,
}

/// `home` other than the owner makes the account a cross-tenant visitor,
/// which says nothing about whether it may publish.
fn seat(account: &str, home: &str, media_access: MediaAccess, sid: &'static str) -> Seat {
    let subject = AccountSubject {
        account: account.parse().expect("account"),
        tenant: TenantId::parse(home).expect("tenant"),
        room_occupant: Some(RoomOccupant {
            room: ROOM.parse().expect("room"),
            occupant_id: OccupantId::new(format!("occupant-{account}")),
        }),
    };
    let subject = if home == "owner.example" {
        CallParticipant::Member(subject)
    } else {
        CallParticipant::Visitor(subject)
    };
    Seat {
        admission: AuthorizedParticipant {
            identity: Identity::from_jid(format!("{account}/web").parse().expect("jid")),
            generation: Some(OccupancySessionGeneration::mint()),
            subject,
            media_access,
        },
        sid,
    }
}

async fn bind(db: &Database) -> CallBinding {
    commit_in(db, |tx| {
        let descriptor = ProviderDescriptor::shared(
            WebsocketUrl::try_new("wss://sfu.example".parse().expect("url")).expect("endpoint"),
            &ApiKey::new("fixture-key"),
        )
        .expect("descriptor");
        CallBindingStore::select_provider(tx, Some(&descriptor), 1000, 10000).expect("provider");
        let call = CallId::try_new(ROOM).expect("call");
        let binding = CallBindingStore::bind(tx, &call, 1001).expect("binding");
        let room = RoomSid::try_new("RM_room").expect("room sid");
        assert!(CallBindingStore::observe_room(tx, binding.id, &room).expect("observe room"));
        CallBindingStore::binding_in(tx, binding.id)
            .expect("read")
            .expect("binding")
    })
    .await
}

async fn admit(db: &Database, binding: &CallBinding, seat: &Seat) {
    let (binding, admission) = (binding.clone(), seat.admission.clone());
    commit_in(db, move |tx| {
        AuditTrailStore::admit_participant(tx, &binding, &admission).expect("admission");
    })
    .await;
}

async fn join(db: &Database, binding: &CallBinding, seat: &Seat, at_ms: i64) {
    let observed = ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("RM_room").expect("room sid")),
        participant_sid: Some(ParticipantSid::try_new(seat.sid).expect("participant sid")),
        media_generation: seat.admission.generation,
        observed_event_at: chrono::DateTime::from_timestamp_millis(at_ms),
    };
    let (binding, identity) = (binding.clone(), seat.admission.identity.clone());
    let outcome = commit_in(db, move |tx| {
        AuditTrailStore::observe_participant_join(
            tx,
            &binding,
            &identity,
            &observed,
            at_ms,
            AuditActor::Service(AuditService::SfuWebhook),
        )
        .expect("join")
    })
    .await;
    assert_eq!(outcome, ParticipantObservation::Applied);
}

/// Returns whether the trail gained a change record.
async fn voice_changed(
    db: &Database,
    binding: &CallBinding,
    seat: &Seat,
    media_access: MediaAccess,
    at_ms: i64,
) -> bool {
    let (binding, identity) = (binding.clone(), seat.admission.identity.clone());
    commit_in(db, move |tx| {
        AuditTrailStore::record_media_access(tx, &binding, &identity, media_access, at_ms)
            .expect("record media access")
    })
    .await
}

async fn lifecycle(db: &Database) -> Vec<AuditRecord> {
    AuditTrailStore::new(db.clone())
        .read_call_lifecycle(50)
        .await
        .expect("read")
}

fn joined_as(records: &[AuditRecord], seat: &Seat) -> Vec<MediaAccess> {
    records
        .iter()
        .filter_map(|record| match record.event() {
            CallAuditEvent::ParticipantJoined {
                subject,
                media_access: Some(media_access),
                result: AuditResult::Succeeded,
                ..
            } if subject == &seat.admission.subject => Some(*media_access),
            _ => None,
        })
        .collect()
}

/// Recorded changes, oldest first (the reader returns the newest first).
fn changes(records: &[AuditRecord], seat: &Seat) -> Vec<MediaAccess> {
    records
        .iter()
        .rev()
        .filter_map(|record| match record.event() {
            CallAuditEvent::ParticipantMediaAccessChanged {
                actor: AuditActor::Service(AuditService::RoomVoice),
                subject,
                media_access,
                result: AuditResult::Succeeded,
            } if subject == &seat.admission.subject => Some(*media_access),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_join_record_says_whether_the_participant_could_publish() {
    let db = Database::in_memory("viewer-audit-join").await.expect("db");
    let binding = bind(&db).await;
    // A moderated room's visitor is a viewer; a participant publishes. Both
    // are members of the owning tenant, and the publishing guest speaker is
    // an account of another tenant.
    let viewer = seat(
        "vera@owner.example",
        "owner.example",
        MediaAccess::Viewer,
        "PA_vera",
    );
    let presenter = seat(
        "pia@owner.example",
        "owner.example",
        MediaAccess::Publisher,
        "PA_pia",
    );
    let speaker = seat(
        "sam@other.example",
        "other.example",
        MediaAccess::Publisher,
        "PA_sam",
    );
    for (seat, at_ms) in [(&viewer, 2000), (&presenter, 3000), (&speaker, 4000)] {
        admit(&db, &binding, seat).await;
        join(&db, &binding, seat, at_ms).await;
    }

    let records = lifecycle(&db).await;
    assert_eq!(joined_as(&records, &viewer), [MediaAccess::Viewer]);
    assert_eq!(joined_as(&records, &presenter), [MediaAccess::Publisher]);
    assert_eq!(joined_as(&records, &speaker), [MediaAccess::Publisher]);
    assert!(matches!(
        speaker.admission.subject,
        CallParticipant::Visitor(_)
    ));
    let stored = serde_json::to_value(
        records
            .iter()
            .find(|record| !joined_as(std::slice::from_ref(record), &viewer).is_empty())
            .expect("viewer join")
            .event(),
    )
    .expect("payload");
    assert_eq!(stored["event"], "participant_joined");
    assert_eq!(stored["media_access"], "viewer");
}

#[tokio::test]
async fn a_voice_change_during_the_call_is_recorded_once() {
    let db = Database::in_memory("viewer-audit-change")
        .await
        .expect("db");
    let binding = bind(&db).await;
    let vera = seat(
        "vera@owner.example",
        "owner.example",
        MediaAccess::Viewer,
        "PA_vera",
    );
    admit(&db, &binding, &vera).await;
    join(&db, &binding, &vera, 2000).await;

    // Voice granted. The drain may confirm the same grant again.
    assert!(voice_changed(&db, &binding, &vera, MediaAccess::Publisher, 3000).await);
    assert!(!voice_changed(&db, &binding, &vera, MediaAccess::Publisher, 3500).await);
    // Voice revoked.
    assert!(voice_changed(&db, &binding, &vera, MediaAccess::Viewer, 4000).await);

    let records = lifecycle(&db).await;
    assert_eq!(joined_as(&records, &vera), [MediaAccess::Viewer]);
    assert_eq!(
        changes(&records, &vera),
        [MediaAccess::Publisher, MediaAccess::Viewer]
    );
}

#[tokio::test]
async fn a_voice_change_before_the_join_shows_only_on_the_join_record() {
    let db = Database::in_memory("viewer-audit-prejoin")
        .await
        .expect("db");
    let binding = bind(&db).await;
    let vera = seat(
        "vera@owner.example",
        "owner.example",
        MediaAccess::Viewer,
        "PA_vera",
    );
    admit(&db, &binding, &vera).await;

    assert!(!voice_changed(&db, &binding, &vera, MediaAccess::Publisher, 1500).await);
    join(&db, &binding, &vera, 2000).await;

    let records = lifecycle(&db).await;
    assert_eq!(joined_as(&records, &vera), [MediaAccess::Publisher]);
    assert!(changes(&records, &vera).is_empty());
}

#[tokio::test]
async fn a_refreshed_token_with_another_grant_is_a_recorded_change() {
    let db = Database::in_memory("viewer-audit-refresh")
        .await
        .expect("db");
    let binding = bind(&db).await;
    let mut vera = seat(
        "vera@owner.example",
        "owner.example",
        MediaAccess::Publisher,
        "PA_vera",
    );
    admit(&db, &binding, &vera).await;
    join(&db, &binding, &vera, 2000).await;

    // Voice was revoked and the client asked for a new token before the
    // drain confirmed the revoke: the admission is the first to know.
    // The refresh must not hide the change from the confirmation that
    // follows, nor may a refresh derived before a change undo it.
    vera.admission.media_access = MediaAccess::Viewer;
    admit(&db, &binding, &vera).await;
    assert!(changes(&lifecycle(&db).await, &vera).is_empty());
    assert!(voice_changed(&db, &binding, &vera, MediaAccess::Viewer, 3000).await);
    vera.admission.media_access = MediaAccess::Publisher;
    admit(&db, &binding, &vera).await;
    assert!(!voice_changed(&db, &binding, &vera, MediaAccess::Viewer, 3500).await);

    let records = lifecycle(&db).await;
    assert_eq!(changes(&records, &vera), [MediaAccess::Viewer]);
}

/// A join receipt that could not be ordered is recorded later with the
/// receipt's own time. A revoke confirmed in between must not rewrite what
/// the participant could do when they joined.
#[tokio::test]
async fn a_change_during_an_unordered_join_follows_the_join_it_belongs_to() {
    use waddle_sfu::{LiveParticipant, RoomOccupancy};

    let db = Database::in_memory("viewer-audit-pending")
        .await
        .expect("db");
    let binding = bind(&db).await;
    let pia = seat(
        "pia@owner.example",
        "owner.example",
        MediaAccess::Publisher,
        "PA_first",
    );
    admit(&db, &binding, &pia).await;
    join(&db, &binding, &pia, 2000).await;
    let observed = |sid: &str| ObservedCallSids {
        binding_id: Some(binding.id),
        room_sid: Some(RoomSid::try_new("RM_room").expect("room sid")),
        participant_sid: Some(ParticipantSid::try_new(sid).expect("participant sid")),
        media_generation: pia.admission.generation,
        observed_event_at: chrono::DateTime::from_timestamp_millis(2000),
    };
    {
        let (binding, identity) = (binding.clone(), pia.admission.identity.clone());
        let (first, second) = (observed("PA_first"), observed("PA_second"));
        commit_in(&db, move |tx| {
            let actor = || AuditActor::Service(AuditService::SfuWebhook);
            assert_eq!(
                AuditTrailStore::observe_participant_leave(
                    tx,
                    &binding,
                    &identity,
                    &first,
                    2100,
                    actor(),
                    waddle_server::audit_trail::ParticipantLeaveReason::Left,
                )
                .expect("leave"),
                ParticipantObservation::Applied
            );
            // Same provider second as the first SID: no order can be proven.
            assert_eq!(
                AuditTrailStore::observe_participant_join(
                    tx,
                    &binding,
                    &identity,
                    &second,
                    2200,
                    actor()
                )
                .expect("unordered join"),
                ParticipantObservation::Ambiguous
            );
        })
        .await;
    }

    assert!(!voice_changed(&db, &binding, &pia, MediaAccess::Viewer, 3000).await);
    assert_eq!(
        joined_as(&lifecycle(&db).await, &pia),
        [MediaAccess::Publisher]
    );

    {
        let (binding, pia_live) = (
            binding.clone(),
            LiveParticipant {
                identity: pia.admission.identity.clone(),
                participant_sid: Some(ParticipantSid::try_new("PA_second").expect("sid")),
                media_generation: pia.admission.generation,
                binding_id: Some(binding.id),
                jti_hash: None,
                media_access: Some(MediaAccess::Viewer),
            },
        );
        commit_in(&db, move |tx| {
            let snapshot = AuditTrailStore::participant_snapshot(tx, &binding).expect("snapshot");
            let occupancy = RoomOccupancy {
                waddle: vec![pia_live],
                foreign: 0,
            };
            let room = RoomSid::try_new("RM_room").expect("room sid");
            AuditTrailStore::reconcile_participants(
                tx, &binding, &snapshot, &room, &occupancy, 4000,
            )
            .expect("provider confirms the second SID");
        })
        .await;
    }

    let records = lifecycle(&db).await;
    assert_eq!(
        joined_as(&records, &pia),
        [MediaAccess::Publisher, MediaAccess::Publisher]
    );
    assert_eq!(changes(&records, &pia), [MediaAccess::Viewer]);
}

#[tokio::test]
async fn an_identity_never_admitted_has_no_media_access_to_record() {
    let db = Database::in_memory("viewer-audit-unknown")
        .await
        .expect("db");
    let binding = bind(&db).await;
    let stranger = seat(
        "zed@owner.example",
        "owner.example",
        MediaAccess::Viewer,
        "PA_zed",
    );
    assert!(!voice_changed(&db, &binding, &stranger, MediaAccess::Publisher, 1500).await);
    assert!(lifecycle(&db).await.is_empty());
}

/// A join recorded before tenant schema v17 has no `media_access` in its
/// payload. It stays readable and says nothing about the access; it is not
/// read as a publisher's.
#[tokio::test]
async fn a_join_recorded_before_media_access_reads_as_unknown() {
    let db = Database::in_memory("viewer-audit-legacy")
        .await
        .expect("db");
    let vera = seat(
        "vera@owner.example",
        "owner.example",
        MediaAccess::Viewer,
        "PA_vera",
    );
    let legacy = AuditRecord::new_call(
        1500,
        CallId::try_new(ROOM).expect("call"),
        None,
        CallAuditEvent::ParticipantJoined {
            actor: AuditActor::Service(AuditService::SfuWebhook),
            subject: vera.admission.subject.clone(),
            media_access: None,
            result: AuditResult::Succeeded,
        },
    )
    .expect("record");
    let stored = serde_json::to_value(legacy.event()).expect("payload");
    assert!(
        stored.get("media_access").is_none(),
        "the stored payload is the one written before v17: {stored}"
    );
    {
        let legacy = legacy.clone();
        commit_in(&db, move |tx| {
            AuditTrailStore::append(tx, &legacy).expect("append");
        })
        .await;
    }
    assert_eq!(lifecycle(&db).await, vec![legacy]);
}
