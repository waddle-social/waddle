//! Restoring the canonical host-grant store (ADR-0020 D5 condition B7, gate
//! G13): the rows the restore slice owns in the host-grant design's
//! acceptance matrix.
//!
//! A restore of PostgreSQL brings back older grants, an older generation and
//! the `active` flag of every scope. These cases show that such a restore
//! cannot reopen authority that a later revoke or ban closed:
//!
//! - an undeclared restore is found by the fence a replica passes before it
//!   admits a managed room: the epoch, the lineage and the PostgreSQL
//!   position refuse the whole authority, and a projection marker or journal
//!   witness the restored journal does not record closes its scope;
//! - a declared restore closes every scope under a new incarnation, with no
//!   standing an initiator could use, so old commands, old activations, old
//!   projection passes and replicas attached before it admit nothing;
//! - a closed scope is reconstructed from the canonical rows, keeps the
//!   revokes and bans the projection shows the restore lost, grants nothing
//!   from the projection, and admits again only after an operator reopens
//!   it; an operator's revoke applies what SpiceDB cannot show;
//! - a replica that finds the authority changed verifies the fence again in
//!   place and refuses managed rooms while that fails; it reports itself not
//!   ready only while its configured restore epoch predates the declared
//!   one, and a runtime role corrected by the owner phase attaches it
//!   without a restart.
//!
//! A restore is simulated by copying every host-grant relation into a
//! schema of its own (the backup) and later rewriting the relations from
//! the copy in one transaction (the restore). The rest of the database and
//! its lineage stay as they are, as after a restore within the same cluster.
//! The simulation does not restart PostgreSQL or move its WAL position back,
//! so a changed server start is stood in for by an attachment bound to
//! another one, and a regressed position by a position witness written
//! ahead of the server.
//!
//! The cases without SpiceDB need the PostgreSQL test cluster; where they
//! verify the restore fence they use the local permission backend, which
//! holds no projection and no witness. With `WADDLE_TEST_REQUIRE_POSTGRES=1`
//! they fail rather than skip when the cluster is not configured. The
//! `live_spicedb_` cases are `#[ignore]`d like the other live suites: they
//! need `WADDLE_TEST_SPICEDB_ENDPOINT`, `WADDLE_TEST_SPICEDB_PRESHARED_KEY`
//! and `WADDLE_TEST_SPICEDB_DISPOSABLE=1` as well as the PostgreSQL test
//! cluster, and each empties the SpiceDB store first.
#![cfg(feature = "test-support")]

// The shared host-grant and ingress fixtures serve several suites; this one
// uses a subset of each.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "host_grant_support/live_spicedb.rs"]
mod live_spicedb;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use host_grant_support::{
    issuance_policy, room_submission, served, subject, GrantFixture, OWNER, PEER, PEER_RESOURCE,
    SENDER,
};
use ingress_support::IngressFixture;
use kameo::actor::{ActorRef, Spawn};
use live_spicedb::{disposable_spicedb_env, empty_disposable_store, mark_test_store};
use prescience::{
    Client, Consistency, ObjectReference, Relationship, RelationshipFilter, RelationshipUpdate,
    SubjectReference,
};
use tokio::sync::Mutex;
use uuid::Uuid;
use waddle_server::config::SpiceDbConfig;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::ingress::IngressDecisionClass;
use waddle_server::permissions::host_grant::{
    epoch_witness_resource, head_witness_resource, latch_witness_resource, position_standing,
    position_witness_resource, reconstruction_targets, regression, room_witness_digest,
    room_witness_resource, sync_position_witness, sync_witnesses_after_fence, verify_restore_fence,
    verify_restore_fence_with, with_host_grant_commit_fault, with_host_grant_witness_write_fault,
    Activation, AdmissionState, AuthorityIncarnation, BindSpace, ClosedReason, EnrolledScopes,
    FenceMemory, GrantGeneration, GrantOperationId, HostGrantAction, HostGrantAttachment,
    HostGrantAuthority, HostGrantCommitFault, HostGrantError, HostGrantGate, HostGrantStore,
    LatchKind, MutationReceipt, OperationKind, OperationOutcome, OperatorRevoke,
    PositionAcknowledgement, PositionLatch, PositionStanding, PositionWitness, PositionWriter,
    PostgresPosition, ProjectedGrant, ProjectedRelationship, ProjectionContradiction,
    ProjectionIntent, ProjectionMarker, ProjectionWrite, Reconciliation, ReconstructionTarget,
    ReopenReport, ReopenSelection, RestoreDeclaration, RestoreEpoch, RestoreFenceRefusal,
    RestoreFenceReport, RetireScope, RoomAffiliation, ScopeKey, ScopeLifecycleId,
    SetSpaceAffiliations, SpaceAffiliationChange, SpaceMembership, WitnessChange, WitnessSync,
    HOST_GRANT_PROJECTION_DEFINITION, HOST_GRANT_PROJECTION_MARKER_RELATION,
};
use waddle_server::permissions::{
    CheckPermission, ClearHostGrantWitnesses, EnsureAuthzCodecIncarnation, EnsureSchema, Object,
    ObjectType, Permission, PermissionActor, ReadHostGrantWitness, RecordAuthzSchemaVersion,
    Relation, ReplaceHostGrantWitnesses, Subject, Tuple,
};
use waddle_server::test_support::{activate_host_grant_marker, spicedb_wire};
use waddle_server::ServerConfig;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const CAROL: &str = "carol@example.com";
const DAVE: &str = "dave@example.com";
const EVE: &str = "eve@example.com";

const SERVICE_UNAVAILABLE: (ErrorType, DefinedCondition) =
    (ErrorType::Cancel, DefinedCondition::ServiceUnavailable);

/// Every relation of the canonical host-grant store: what a restore of the
/// database brings back.
const AUTHORITY_RELATIONS: [&str; 14] = [
    "host_grant_authority",
    "host_grant_scope_lifecycles",
    "host_grant_scopes",
    "host_grant_rooms",
    "host_grants",
    "host_grant_operations",
    "host_grant_operation_changes",
    "host_grant_space_bindings",
    "host_grant_space_affiliations",
    "host_grant_space_operation_changes",
    "host_grant_space_deletions",
    "host_grant_space_deletion_audience",
    "host_grant_space_deletion_jobs",
    "host_grant_space_deletion_bindings",
];

// Live tests share one SpiceDB with the other `spicedb-live` binaries, which
// empty it, so they run one at a time: this lock serializes them within the
// binary, and the nextest group serializes them across binaries.
static LIVE_SPICEDB: Mutex<()> = Mutex::const_new(());

/// A copy of the canonical host-grant store, standing in for a backup.
struct AuthorityBackup {
    schema: String,
}

impl AuthorityBackup {}

/// A permission actor on the local backend, which holds no projection: the
/// restore fence then compares only the epoch and the lineage.
fn local_permissions(fixture: &GrantFixture) -> ActorRef<PermissionActor> {
    PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
        fixture.ingress.db.clone(),
    )))
}

async fn sql_admits(fixture: &GrantFixture, account: &str, action: HostGrantAction) -> bool {
    fixture
        .store
        .candidate_admission(&fixture.scope.room, &subject(account), action, &served())
        .await
        .expect("candidate admission")
        .admitted
}

async fn declare(fixture: &GrantFixture, epoch: u32) -> RestoreDeclaration {
    fixture
        .store
        .prepare_restore_incarnation(RestoreEpoch::new(epoch))
        .await
        .expect("restore declaration")
}

/// An operator's revoke (or ban) of `account` in the fixture's first room.
async fn operator_revoke(
    fixture: &GrantFixture,
    account: &str,
    ban: bool,
) -> Result<MutationReceipt, HostGrantError> {
    fixture
        .store
        .operator_revoke(
            &OperatorRevoke {
                operation: GrantOperationId::generate(),
                lifecycle: fixture.scope.lifecycle,
                room: fixture.scope.room.clone(),
                subject: subject(account),
                ban,
            },
            &served(),
        )
        .await
}

/// An operator's reopen of one scope, without confirming that what a
/// restore lost in it has been applied again.
async fn reopen(fixture: &GrantFixture, lifecycle: ScopeLifecycleId) -> ReopenReport {
    fixture
        .store
        .reopen_scopes(ReopenSelection::Scope {
            lifecycle,
            lost_operations_reapplied: false,
        })
        .await
        .expect("reopen")
}

/// An operator's reopen of one scope the restore lost operations in: it
/// is left closed without the confirmation, and reopens with it.
async fn reopen_after_reapplying(fixture: &GrantFixture, lifecycle: ScopeLifecycleId) {
    assert_eq!(
        reopen(fixture, lifecycle).await,
        ReopenReport {
            reopened: 0,
            not_reconstructed: 0,
            lost_operations: 1,
        }
    );
    let marked = fixture
        .store
        .scope(lifecycle)
        .await
        .expect("read scope")
        .expect("scope");
    assert!(marked.lost_operations);
    let report = fixture
        .store
        .reopen_scopes(ReopenSelection::Scope {
            lifecycle,
            lost_operations_reapplied: true,
        })
        .await
        .expect("reopen with the operator's confirmation");
    assert_eq!(report.reopened, 1);
}

/// Run the restore fence and, as a replica whose fence passed does, bring
/// the witnesses up to date; the first position witness is written so.
async fn fence_and_witness(
    store: &HostGrantStore,
    actor: &ActorRef<PermissionActor>,
    configured: RestoreEpoch,
) -> RestoreFenceReport {
    let report = verify_restore_fence(store, actor, configured)
        .await
        .expect("fence");
    sync_witnesses_after_fence(store, actor, &report, None).await;
    report
}

fn epoch_mismatch(error: HostGrantError) -> (RestoreEpoch, RestoreEpoch) {
    match error {
        HostGrantError::RestoreFence(RestoreFenceRefusal::EpochMismatch { configured, stored }) => {
            (configured, stored)
        }
        other => panic!("expected an epoch mismatch, got {other:?}"),
    }
}

fn fence_refusal(error: HostGrantError) -> RestoreFenceRefusal {
    match error {
        HostGrantError::RestoreFence(refusal) => refusal,
        other => panic!("expected a restore-fence refusal, got {other:?}"),
    }
}

/// The kind of the operation that recorded a scope's current generation.
async fn current_kind(fixture: &GrantFixture, lifecycle: ScopeLifecycleId) -> OperationKind {
    let state = fixture
        .store
        .scope(lifecycle)
        .await
        .expect("read scope")
        .expect("scope");
    match fixture
        .store
        .operation_outcome(state.operation)
        .await
        .expect("readback")
    {
        OperationOutcome::Committed(record) => record.kind,
        OperationOutcome::Absent => panic!("the current operation is recorded"),
    }
}

fn generation(value: i64) -> GrantGeneration {
    GrantGeneration::new(value).expect("generation")
}

#[test]
fn a_restore_epoch_is_spelled_in_decimal_digits_only() {
    assert_eq!(RestoreEpoch::parse("0"), Some(RestoreEpoch::INITIAL));
    assert_eq!(RestoreEpoch::parse("7"), Some(RestoreEpoch::new(7)));
    assert_eq!(
        RestoreEpoch::parse("4294967295"),
        Some(RestoreEpoch::new(u32::MAX))
    );
    for refused in ["", "-1", "+1", " 1", "1 ", "0x1", "4294967296", "1.0"] {
        assert_eq!(RestoreEpoch::parse(refused), None, "{refused:?}");
    }
    assert!(RestoreEpoch::INITIAL < RestoreEpoch::new(1));
}

#[test]
fn witness_resources_never_take_a_lifecycle_identity() {
    let lifecycle = ScopeLifecycleId::generate();
    let head = head_witness_resource(lifecycle);
    assert_eq!(head, format!("head_{}", lifecycle.to_storage()));
    assert!(ScopeLifecycleId::from_storage(&head).is_none());
    let room = |jid: &str| -> jid::BareJid { jid.parse().expect("room jid") };
    let digest = room_witness_digest(&room("channel-1@muc.a.example"));
    assert_eq!(digest.len(), 64);
    assert_ne!(
        digest,
        room_witness_digest(&room("channel-2@muc.a.example"))
    );
    // Two tenants' rooms of one channel id are witnessed apart, so a refused
    // witness for one never refuses the other.
    let (a, b) = (room("general@muc.a.example"), room("general@muc.b.example"));
    assert_ne!(room_witness_digest(&a), room_witness_digest(&b));
    assert_ne!(room_witness_resource(&a), room_witness_resource(&b));
    assert_eq!(room_witness_digest(&a), room_witness_digest(&a));
    let position = position_witness_resource(&"a".repeat(32));
    assert!(ScopeLifecycleId::from_storage(&position).is_none());
    let latch = latch_witness_resource(&"a".repeat(32));
    assert_eq!(latch, format!("latch_{}", "a".repeat(32)));
    assert!(ScopeLifecycleId::from_storage(&latch).is_none());
}

#[test]
fn the_position_witness_detects_regressions_and_unverified_timelines() {
    let at = |epoch: u32, system: u64, timeline: u32, lsn: u64| PositionWitness {
        epoch: RestoreEpoch::new(epoch),
        position: PostgresPosition {
            system_identifier: system,
            timeline,
            lsn,
        },
    };
    // Its spelling is canonical, a system identifier above i64::MAX included.
    for witness in [at(0, 7, 1, 0), at(3, u64::MAX, 9, u64::MAX)] {
        assert_eq!(PositionWitness::parse(&witness.stamp()), Some(witness));
    }
    for refused in [
        "",
        "0_7_1",
        "0_7_1_00",
        "0_7_1_1_1",
        "x_7_1_1",
        "0_+7_1_1",
        "0_-7_1_1",
    ] {
        assert_eq!(PositionWitness::parse(refused), None, "{refused:?}");
    }

    let current = at(1, 7, 2, 1_000);
    let ack = |witness: PositionWitness, system: u64, timeline: u32| PositionAcknowledgement {
        supersedes: witness,
        system_identifier: system,
        timeline,
    };
    let latch = |kind: LatchKind, witness: PositionWitness| PositionLatch { kind, witness };
    let standing = |witness: PositionWitness,
                    acknowledgement: Option<PositionAcknowledgement>,
                    latched: Option<PositionLatch>| {
        position_standing(
            Some(&witness),
            &current,
            acknowledgement.as_ref(),
            latched.as_ref(),
        )
    };
    assert_eq!(
        position_standing(None, &current, None, None),
        PositionStanding::Unrecorded
    );
    // A latch without its witness shows that a witness was written: it is
    // unverified until a restore is declared since the latched witness.
    assert_eq!(
        position_standing(
            None,
            &current,
            None,
            Some(&latch(LatchKind::OnTimeline, at(1, 7, 2, 5_000)))
        ),
        PositionStanding::Unverified
    );
    assert_eq!(
        position_standing(
            None,
            &current,
            None,
            Some(&latch(LatchKind::OnTimeline, at(0, 7, 2, 5_000)))
        ),
        PositionStanding::Rebased
    );
    // The same system and timeline: the position only moves forward.
    assert_eq!(
        standing(at(1, 7, 2, 1_000), None, None),
        PositionStanding::Current
    );
    assert_eq!(
        standing(at(1, 7, 2, 999), None, None),
        PositionStanding::Advanced
    );
    assert_eq!(
        standing(at(1, 7, 2, 1_001), None, None),
        PositionStanding::Regressed
    );
    // A declared restore since the witness replaces it; a witness of a
    // later declared epoch belongs to a database the current one predates.
    assert_eq!(
        standing(at(0, 7, 2, 5_000), None, None),
        PositionStanding::Rebased
    );
    assert_eq!(
        standing(at(2, 7, 2, 0), None, None),
        PositionStanding::Regressed
    );
    // Another timeline: below the witnessed position it cannot contain it;
    // otherwise the switch point decides, which only an operator can read.
    let branched = at(1, 7, 1, 2_000);
    let promoted = at(1, 7, 1, 500);
    let foreign = at(1, 8, 2, 500);
    assert_eq!(standing(branched, None, None), PositionStanding::Regressed);
    assert_eq!(standing(promoted, None, None), PositionStanding::Unverified);
    assert_eq!(standing(foreign, None, None), PositionStanding::Unverified);

    // An acknowledgement is bound to the witness it supersedes and to the
    // system and timeline the server writes on, for a later timeline.
    assert_eq!(
        standing(promoted, Some(ack(promoted, 7, 2)), None),
        PositionStanding::Acknowledged
    );
    assert_eq!(
        standing(promoted, Some(ack(at(1, 7, 1, 499), 7, 2)), None),
        PositionStanding::Unverified
    );
    assert_eq!(
        standing(promoted, Some(ack(promoted, 7, 3)), None),
        PositionStanding::Unverified
    );
    // A witness of a later timeline than the server's, or of another
    // system, takes a declared restore: no acknowledgement of it is
    // admissible.
    let later_timeline = at(1, 7, 3, 500);
    assert!(!ack(later_timeline, 7, 2).admissible(1_000));
    assert_eq!(
        standing(later_timeline, Some(ack(later_timeline, 7, 2)), None),
        PositionStanding::Unverified
    );
    assert!(!ack(foreign, 7, 2).admissible(1_000));
    assert_eq!(
        standing(foreign, Some(ack(foreign, 7, 2)), None),
        PositionStanding::Unverified
    );
    assert!(ack(promoted, 7, 2).admissible(1_000));
    // A later timeline below the witnessed position is a regression across
    // timelines, provable from the two positions: no acknowledgement of it
    // is admissible, and none would clear it.
    assert!(!ack(branched, 7, 2).admissible(1_000));
    assert!(ack(at(1, 7, 2, 1_001), 7, 2).admissible(1_000));
    // No acknowledgement clears a regression across timelines.
    assert_eq!(
        standing(branched, Some(ack(branched, 7, 2)), None),
        PositionStanding::Regressed
    );
    // A regression on the witnessed timeline yields to an acknowledgement
    // bound to that witness, and to no other.
    let rolled_back = at(1, 7, 2, 1_001);
    assert_eq!(
        standing(rolled_back, Some(ack(rolled_back, 7, 2)), None),
        PositionStanding::Acknowledged
    );
    assert_eq!(
        standing(rolled_back, Some(ack(at(1, 7, 2, 1_002), 7, 2)), None),
        PositionStanding::Regressed
    );

    // A latch keeps a regression after the server wrote past the witness
    // again; one on the witnessed timeline yields to an acknowledgement
    // bound to it, one across timelines only to a declared restore.
    let passed = at(1, 7, 2, 999);
    assert_eq!(standing(passed, None, None), PositionStanding::Advanced);
    assert_eq!(
        standing(passed, None, Some(latch(LatchKind::OnTimeline, passed))),
        PositionStanding::Regressed
    );
    assert_eq!(
        standing(
            passed,
            Some(ack(passed, 7, 2)),
            Some(latch(LatchKind::OnTimeline, passed))
        ),
        PositionStanding::Acknowledged
    );
    assert_eq!(
        standing(
            promoted,
            Some(ack(promoted, 7, 2)),
            Some(latch(LatchKind::AcrossTimelines, promoted))
        ),
        PositionStanding::Regressed
    );
    assert_eq!(
        position_standing(
            Some(&promoted),
            &at(2, 7, 2, 1_000),
            None,
            Some(&latch(LatchKind::AcrossTimelines, promoted))
        ),
        PositionStanding::Rebased
    );
    // A latch that names another witness is spent.
    assert_eq!(
        standing(
            passed,
            None,
            Some(latch(LatchKind::OnTimeline, at(1, 7, 2, 5)))
        ),
        PositionStanding::Advanced
    );
    assert_eq!(
        regression(&rolled_back, &current),
        Some(LatchKind::OnTimeline)
    );
    assert_eq!(
        regression(&branched, &current),
        Some(LatchKind::AcrossTimelines)
    );
    assert_eq!(regression(&passed, &current), None);
    assert_eq!(regression(&foreign, &current), None);
    assert_eq!(regression(&at(2, 7, 2, 5_000), &current), None);

    // The acknowledgement and the latch have one spelling each.
    let acknowledgement = ack(promoted, 7, 2);
    assert_eq!(acknowledgement.spelling(), "1_7_1_500/7_2");
    assert_eq!(
        PositionAcknowledgement::parse(&acknowledgement.spelling()),
        Some(acknowledgement)
    );
    for refused in [
        "1_7_1_500",
        "1_7_1_500/7",
        "1_7_1_500/7_02",
        "1_7_1_500/7_2/1",
    ] {
        assert_eq!(PositionAcknowledgement::parse(refused), None, "{refused:?}");
    }
    let across = latch(LatchKind::AcrossTimelines, promoted);
    assert_eq!(across.stamp(), "branch_1_7_1_500");
    for stored in [across, latch(LatchKind::OnTimeline, passed)] {
        assert_eq!(PositionLatch::parse(&stored.stamp()), Some(stored));
    }
    for refused in ["", "timeline", "other_1_7_1_500", "timeline_1_7_1"] {
        assert_eq!(PositionLatch::parse(refused), None, "{refused:?}");
    }
}

#[test]
fn reconstruction_lowers_only_and_records_subjects_only_the_projection_held() {
    let lifecycle = ScopeLifecycleId::generate();
    let marker = ProjectionMarker::parse(
        lifecycle,
        &format!(
            "{}_3_{}_{}",
            AuthorityIncarnation::generate().to_storage(),
            GrantOperationId::generate().to_storage(),
            "0".repeat(64)
        ),
    )
    .expect("marker");
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room jid");
    let grant = |subject_jid: &str, affiliation| ProjectedGrant {
        room: room.clone(),
        subject: subject(subject_jid),
        affiliation,
    };
    let intent = ProjectionIntent {
        marker,
        rooms: vec![room.clone()],
        grants: vec![
            grant(OWNER, RoomAffiliation::Owner),
            grant(SENDER, RoomAffiliation::Member),
            grant(PEER, RoomAffiliation::Member),
            grant(CAROL, RoomAffiliation::Member),
        ],
    };
    let held = |subject: &str, relation: &str| ProjectedRelationship {
        room: room.clone(),
        relation: relation.to_owned(),
        subject: subject.to_owned(),
    };
    // The projection of another state: the owner as the canonical rows hold
    // it, the sender and Carol holding nothing, the peer banned, and Dave
    // banned and Eve granted, whom the canonical rows do not name.
    let observed: BTreeSet<ProjectedRelationship> = [
        held(OWNER, "owner"),
        held(PEER, "outcast"),
        held(DAVE, "outcast"),
        held(EVE, "member"),
    ]
    .into_iter()
    .collect();
    let target = |subject: &str, affiliation| ReconstructionTarget {
        room: room.clone(),
        subject: subject.to_owned(),
        affiliation,
    };

    // The projection reflects operations the restore lost: every grant is
    // lowered to it, the subjects only it holds are recorded at `outcast` or
    // `none`, and nothing is raised.
    let mut lost = vec![
        target(CAROL, RoomAffiliation::None),
        target(DAVE, RoomAffiliation::Outcast),
        target(EVE, RoomAffiliation::None),
        target(PEER, RoomAffiliation::Outcast),
        target(SENDER, RoomAffiliation::None),
    ];
    lost.sort();
    assert_eq!(reconstruction_targets(&intent, &observed, true), lost);

    // The canonical rows are at least as new: they are kept, and only the
    // subjects the canonical rows do not name are recorded.
    let mut current = vec![
        target(DAVE, RoomAffiliation::Outcast),
        target(EVE, RoomAffiliation::None),
    ];
    current.sort();
    assert_eq!(reconstruction_targets(&intent, &observed, false), current);

    // A subject held at several relations counts at the lowest.
    let doubled: BTreeSet<ProjectedRelationship> = [
        held(OWNER, "owner"),
        held(OWNER, "outcast"),
        held(SENDER, "member"),
        held(PEER, "member"),
        held(CAROL, "member"),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        reconstruction_targets(&intent, &doubled, true),
        vec![target(OWNER, RoomAffiliation::Outcast)]
    );
    assert!(reconstruction_targets(&intent, &doubled, false).is_empty());
}

#[tokio::test]
async fn a_declared_restore_closes_every_scope_under_a_new_incarnation() {
    let Some(fixture) = GrantFixture::active("hg_restore_transition").await else {
        return;
    };
    let waiting = fixture.enroll_another().await;
    let retired = fixture.enroll_another().await;
    fixture
        .store
        .retire_scope(&RetireScope {
            operation: GrantOperationId::generate(),
            lifecycle: retired.lifecycle,
            expected_generation: fixture.state(&retired).await.generation,
        })
        .await
        .expect("retirement");
    let active_before = fixture.state(&fixture.scope).await;
    let waiting_before = fixture.state(&waiting).await;
    let retired_before = fixture.state(&retired).await;
    let previous = fixture
        .store
        .authority_incarnation()
        .await
        .expect("incarnation");
    assert!(sql_admits(&fixture, SENDER, HostGrantAction::SendMessage).await);

    // The first owner phase binds the incarnation to the lineage; the same
    // epoch again changes nothing.
    assert_eq!(declare(&fixture, 0).await, RestoreDeclaration::LineageBound);
    assert_eq!(declare(&fixture, 0).await, RestoreDeclaration::Unchanged);
    assert_eq!(
        fixture.store.authority_incarnation().await.expect("read"),
        previous
    );

    // A raised epoch declares a restore.
    let RestoreDeclaration::Transitioned {
        previous: replaced,
        incarnation,
        epoch,
        restored_scopes,
    } = declare(&fixture, 1).await
    else {
        panic!("a raised epoch is a transition");
    };
    assert_eq!(replaced, previous);
    assert_ne!(incarnation, previous);
    assert_eq!(epoch, RestoreEpoch::new(1));
    assert_eq!(restored_scopes, 2);
    for (scope, before) in [
        (&fixture.scope, &active_before),
        (&waiting, &waiting_before),
    ] {
        let after = fixture.state(scope).await;
        assert_eq!(after.authority_incarnation, incarnation);
        assert_eq!(Some(after.generation), before.generation.next());
        assert_eq!(after.admission, AdmissionState::Closed);
        assert_eq!(after.closed_reason, Some(ClosedReason::Restored));
        assert_eq!(after.projected_generation, before.projected_generation);
        assert_eq!(
            current_kind(&fixture, scope.lifecycle).await,
            OperationKind::Restore
        );
    }
    // A retired scope admits nothing either way and is left as it was.
    assert_eq!(fixture.state(&retired).await, retired_before);
    let binding = fixture.store.authority_binding().await.expect("binding");
    assert_eq!(binding.incarnation, incarnation);
    assert_eq!(binding.restore_epoch, RestoreEpoch::new(1));

    // Nothing admits. The recorded grants are kept and no effective standing
    // above `none` is left that an initiator could use.
    assert_eq!(
        fixture.affiliations(SENDER).await,
        Some((RoomAffiliation::Member, RoomAffiliation::None))
    );
    assert_eq!(
        fixture.affiliations(OWNER).await,
        Some((RoomAffiliation::Owner, RoomAffiliation::None))
    );
    for account in [OWNER, SENDER, PEER] {
        assert!(!sql_admits(&fixture, account, HostGrantAction::Read).await);
    }

    // The declared epoch is recorded: a rerun with it changes nothing, and a
    // configuration from before it is refused without a change.
    assert_eq!(declare(&fixture, 1).await, RestoreDeclaration::Unchanged);
    let (configured, stored) = epoch_mismatch(
        fixture
            .store
            .prepare_restore_incarnation(RestoreEpoch::INITIAL)
            .await
            .expect_err("an older epoch"),
    );
    assert_eq!(
        (configured, stored),
        (RestoreEpoch::INITIAL, RestoreEpoch::new(1))
    );
    assert_eq!(
        fixture.store.authority_incarnation().await.expect("read"),
        incarnation
    );

    // Both restored scopes wait for reconstruction; the retired one does not.
    let pending = fixture.store.pending_scopes(None).await.expect("pending");
    assert!(pending.contains(&fixture.scope.lifecycle));
    assert!(pending.contains(&waiting.lifecycle));
    assert!(!pending.contains(&retired.lifecycle));
    fixture.close().await;
}

#[tokio::test]
async fn a_transition_that_stopped_is_finished_by_the_next_owner_phase() {
    let Some(fixture) = GrantFixture::active("hg_restore_resume").await else {
        return;
    };
    let other = fixture.enroll_another().await;
    let previous = fixture.store.authority_incarnation().await.expect("read");

    // The new incarnation commits and the owner phase stops before any
    // scope is closed: the reply of the first commit is lost.
    assert!(matches!(
        with_host_grant_commit_fault(
            HostGrantCommitFault::ReplyLostAfterCommit,
            fixture
                .store
                .prepare_restore_incarnation(RestoreEpoch::new(1)),
        )
        .await,
        Err(HostGrantError::CommitOutcomeUnknown)
    ));
    let incarnation = fixture.store.authority_incarnation().await.expect("read");
    assert_ne!(incarnation, previous);
    // A scope still bound to the earlier incarnation admits nothing and
    // takes no mutation.
    let state = fixture.state(&fixture.scope).await;
    assert_eq!(state.authority_incarnation, previous);
    assert!(!sql_admits(&fixture, SENDER, HostGrantAction::Read).await);
    assert!(matches!(
        fixture.set(OWNER, PEER, RoomAffiliation::None).await,
        Err(HostGrantError::IncarnationChanged)
    ));

    // The rerun with the declared epoch closes what is left.
    assert_eq!(
        declare(&fixture, 1).await,
        RestoreDeclaration::Resumed { restored_scopes: 2 }
    );
    for scope in [&fixture.scope, &other] {
        let state = fixture.state(scope).await;
        assert_eq!(state.authority_incarnation, incarnation);
        assert_eq!(state.closed_reason, Some(ClosedReason::Restored));
    }
    assert_eq!(declare(&fixture, 1).await, RestoreDeclaration::Unchanged);
    fixture.close().await;
}

#[tokio::test]
async fn a_restored_scope_reopens_only_once_its_reconstruction_is_verified() {
    let Some(fixture) = GrantFixture::active("hg_restore_reopen").await else {
        return;
    };
    let lifecycle = fixture.scope.lifecycle;
    let never_activated = fixture.enroll_another().await;
    declare(&fixture, 1).await;

    // Nothing is reconstructed yet: an operator's reopen leaves every scope
    // closed, named or not.
    assert_eq!(
        reopen(&fixture, lifecycle).await,
        ReopenReport {
            reopened: 0,
            not_reconstructed: 1,
            lost_operations: 0,
        }
    );
    assert_eq!(
        fixture
            .store
            .reopen_scopes(ReopenSelection::All)
            .await
            .expect("reopen all"),
        ReopenReport {
            reopened: 0,
            not_reconstructed: 2,
            lost_operations: 0,
        }
    );
    assert!(matches!(
        fixture
            .store
            .reopen_scopes(ReopenSelection::Scope {
                lifecycle: ScopeLifecycleId::generate(),
                lost_operations_reapplied: false,
            })
            .await,
        Err(HostGrantError::UnknownScope)
    ));

    // One scope is reconstructed; a mutation after it (an operator's revoke)
    // leaves its latest operation unverified, and it is not reopened until
    // that is verified as well.
    let plan = fixture
        .store
        .projection_plan(lifecycle)
        .await
        .expect("plan");
    assert_eq!(
        activate_host_grant_marker(&fixture.store, plan.marker())
            .await
            .expect("activation"),
        Activation::Reconstructed
    );
    operator_revoke(&fixture, PEER, true)
        .await
        .expect("operator ban");
    assert_eq!(
        fixture
            .store
            .reopen_scopes(ReopenSelection::All)
            .await
            .expect("reopen all"),
        ReopenReport {
            reopened: 0,
            not_reconstructed: 2,
            lost_operations: 0,
        }
    );
    let plan = fixture
        .store
        .projection_plan(lifecycle)
        .await
        .expect("plan");
    assert!(!plan.is_restored());
    assert_eq!(
        activate_host_grant_marker(&fixture.store, plan.marker())
            .await
            .expect("activation"),
        Activation::Reconstructed
    );
    let before = fixture.state(&fixture.scope).await;
    assert_eq!(
        fixture
            .store
            .reopen_scopes(ReopenSelection::All)
            .await
            .expect("reopen all"),
        ReopenReport {
            reopened: 1,
            not_reconstructed: 1,
            lost_operations: 0,
        }
    );
    let after = fixture.state(&fixture.scope).await;
    assert_eq!(after.admission, AdmissionState::Active);
    assert_eq!(Some(after.generation), before.generation.next());
    assert_eq!(after.projected_generation, before.projected_generation);
    assert!(sql_admits(&fixture, SENDER, HostGrantAction::SendMessage).await);
    assert!(!sql_admits(&fixture, PEER, HostGrantAction::Read).await);
    // The reopen's own operation waits for its projection like any other.
    assert!(fixture
        .store
        .pending_scopes(None)
        .await
        .expect("pending")
        .contains(&lifecycle));
    assert_eq!(
        fixture.state(&never_activated).await.closed_reason,
        Some(ClosedReason::Restored)
    );
    fixture.close().await;
}

#[tokio::test]
async fn an_operator_revoke_never_raises_and_keeps_an_owner() {
    let Some(fixture) = GrantFixture::active("hg_restore_operator").await else {
        return;
    };
    declare(&fixture, 1).await;

    // A ban of an account without a row records one; a later revoke does
    // not lift it.
    operator_revoke(&fixture, DAVE, true)
        .await
        .expect("ban without a row");
    assert_eq!(
        fixture.affiliations(DAVE).await,
        Some((RoomAffiliation::Outcast, RoomAffiliation::Outcast))
    );
    operator_revoke(&fixture, DAVE, false)
        .await
        .expect("revoke of a banned account");
    assert_eq!(
        fixture.affiliations(DAVE).await,
        Some((RoomAffiliation::Outcast, RoomAffiliation::Outcast))
    );

    // The room keeps a recorded owner of a served account.
    assert!(matches!(
        operator_revoke(&fixture, OWNER, false).await,
        Err(HostGrantError::LastOwner)
    ));

    // An exact retry returns the recorded outcome; the same identity with
    // other input is a conflict.
    let command = OperatorRevoke {
        operation: GrantOperationId::generate(),
        lifecycle: fixture.scope.lifecycle,
        room: fixture.scope.room.clone(),
        subject: subject(SENDER),
        ban: false,
    };
    let recorded = fixture
        .store
        .operator_revoke(&command, &served())
        .await
        .expect("revoke");
    assert!(matches!(recorded, MutationReceipt::Recorded(_)));
    assert_eq!(
        fixture
            .store
            .operator_revoke(&command, &served())
            .await
            .expect("retry"),
        MutationReceipt::Replayed(recorded.record().clone())
    );
    assert!(matches!(
        fixture
            .store
            .operator_revoke(
                &OperatorRevoke {
                    ban: true,
                    ..command
                },
                &served()
            )
            .await,
        Err(HostGrantError::OperationConflict)
    ));

    // A retired scope takes none.
    fixture
        .store
        .retire_scope(&RetireScope {
            operation: GrantOperationId::generate(),
            lifecycle: fixture.scope.lifecycle,
            expected_generation: fixture.generation().await,
        })
        .await
        .expect("retirement");
    assert!(matches!(
        operator_revoke(&fixture, PEER, false).await,
        Err(HostGrantError::ScopeRetired)
    ));
    fixture.close().await;
}

/// One enrolled scope in a private PostgreSQL database, and the disposable
/// SpiceDB, emptied and started as a server starts it.
struct Live {
    fixture: GrantFixture,
    config: ServerConfig,
    raw: Client,
}

impl Live {
    /// A replica's permission actor: the production backend, started with
    /// the server's startup steps and guarding `store`'s scopes.
    async fn actor(&self, store: &HostGrantStore) -> ActorRef<PermissionActor> {
        let backend = PermissionActor::from_server_config(&self.config)
            .await
            .expect("production SpiceDB backend");
        let actor = PermissionActor::spawn(
            backend
                .with_tenant_resolver(waddle_server::test_support::host_grant_tenant_resolver(&[
                    "a.example",
                    "b.example",
                ]))
                .with_host_grant_store(store.clone()),
        );
        actor.ask(EnsureSchema).await.expect("built-in schema");
        actor
            .ask(EnsureAuthzCodecIncarnation)
            .await
            .expect("codec incarnation");
        actor
            .ask(RecordAuthzSchemaVersion)
            .await
            .expect("schema version");
        actor
    }

    /// A production actor without the host-grant guard: a guarded actor
    /// answers no legacy read of an enrolled scope's objects.
    async fn unguarded_actor(&self) -> ActorRef<PermissionActor> {
        let backend = PermissionActor::from_server_config(&self.config)
            .await
            .expect("production SpiceDB backend");
        PermissionActor::spawn(backend)
    }

    /// The authorization object of the scope's room: its canonical JID.
    fn channel(&self) -> Object {
        Object::new(ObjectType::Channel, self.fixture.scope.room.as_str())
    }

    /// The stamps SpiceDB holds under one resource of the marker definition.
    async fn stamps_of(&self, resource: &str) -> Vec<String> {
        let mut stream = self
            .raw
            .read_relationships(
                RelationshipFilter::new(HOST_GRANT_PROJECTION_DEFINITION).resource_id(resource),
            )
            .consistency(Consistency::FullyConsistent)
            .send()
            .await
            .expect("read markers");
        let mut stamps = Vec::new();
        while let Some(item) = stream.next().await {
            let relationship = item.expect("marker row").relationship;
            assert_eq!(relationship.relation, HOST_GRANT_PROJECTION_MARKER_RELATION);
            stamps.push(relationship.subject.object().object_id().to_owned());
        }
        stamps.sort();
        stamps
    }

    /// The marker stamps SpiceDB holds for the fixture's lifecycle.
    async fn stamps(&self) -> Vec<String> {
        self.stamps_of(&self.fixture.scope.lifecycle.to_storage())
            .await
    }

    /// The marker the canonical store expects in the projection now.
    async fn current_marker(&self) -> ProjectionMarker {
        self.fixture
            .store
            .projection_plan(self.fixture.scope.lifecycle)
            .await
            .expect("projection plan")
            .marker()
            .clone()
    }

    /// Remove the fixture scope's projection marker, as a SpiceDB that lost
    /// it holds it.
    async fn delete_marker(&self) {
        self.raw
            .delete_relationships(
                RelationshipFilter::new(HOST_GRANT_PROJECTION_DEFINITION)
                    .resource_id(self.fixture.scope.lifecycle.to_storage()),
            )
            .await
            .expect("delete the marker");
    }

    /// Write `accounts` as members of the fixture's room beside the
    /// projection, in one request, as a holder of the key without the scope
    /// guard could.
    async fn write_strays(&self, accounts: &[String]) {
        let updates: Vec<RelationshipUpdate> = accounts
            .iter()
            .map(|account| {
                RelationshipUpdate::touch(wire_relationship(&Tuple::new(
                    self.channel(),
                    Relation::new("member"),
                    Subject::user(account.as_str()),
                )))
            })
            .collect();
        self.raw
            .write_relationships(updates)
            .await
            .expect("stray relationships");
    }

    /// Add `stamp` to one resource of the marker definition beside what it
    /// holds, as a writer that does not condition on it could.
    async fn touch_stamp(&self, resource: &str, stamp: &str) {
        let relationship = Relationship::new(
            ObjectReference::new(HOST_GRANT_PROJECTION_DEFINITION, resource).expect("resource"),
            HOST_GRANT_PROJECTION_MARKER_RELATION,
            SubjectReference::new(
                ObjectReference::new(HOST_GRANT_PROJECTION_DEFINITION, stamp).expect("stamp"),
                None::<String>,
            )
            .expect("subject"),
        );
        self.raw
            .write_relationships(vec![RelationshipUpdate::touch(relationship)])
            .await
            .expect("touch the stamp");
    }

    async fn close(self) {
        self.fixture.close().await;
    }
}

/// Replace one witness resource's stamp, conditioned on exactly `previous`.
async fn replace_witness(
    actor: &ActorRef<PermissionActor>,
    resource: String,
    previous: Option<String>,
    next: Option<String>,
) {
    let written = actor
        .ask(ReplaceHostGrantWitnesses {
            changes: vec![WitnessChange {
                resource,
                previous,
                next,
            }],
        })
        .await
        .expect("write the witness")
        .expect("a SpiceDB backend");
    assert_eq!(written, ProjectionWrite::Applied);
}

/// `tuple` as a SpiceDB relationship, through the production codec.
fn wire_relationship(tuple: &Tuple) -> Relationship {
    let wire = spicedb_wire::relationship(tuple).expect("wire relationship");
    Relationship::new(
        ObjectReference::new(wire.resource.object_type, wire.resource.object_id).expect("resource"),
        wire.relation,
        SubjectReference::new(
            ObjectReference::new(wire.subject.object_type, wire.subject.object_id)
                .expect("subject"),
            wire.subject.relation,
        )
        .expect("subject reference"),
    )
}

/// What SpiceDB itself answers for a channel permission, read through an
/// actor without the host-grant guard.
async fn spicedb_allows(
    live: &Live,
    account: &str,
    permission: Permission,
    channel: &Object,
) -> bool {
    live.unguarded_actor()
        .await
        .ask(CheckPermission {
            subject: Subject::user(account),
            permission,
            object: channel.clone(),
        })
        .await
        .expect("permission check")
        .allowed
}
