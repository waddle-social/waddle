//! Host-grant restore witnesses (ADR-0020): restore epochs, witness
//! resources, position witnesses and reconstruction of a projection. These
//! cases need no database.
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

use host_grant_support::{subject, OWNER, PEER, SENDER};
use waddle_server::permissions::host_grant::{
    head_witness_resource, latch_witness_resource, position_standing, position_witness_resource,
    reconstruction_targets, regression, room_witness_digest, room_witness_resource,
    AuthorityIncarnation, GrantOperationId, LatchKind, PositionAcknowledgement, PositionLatch,
    PositionStanding, PositionWitness, PostgresPosition, ProjectedGrant, ProjectedRelationship,
    ProjectionIntent, ProjectionMarker, ReconstructionTarget, RestoreEpoch, RoomAffiliation,
    ScopeLifecycleId,
};

const CAROL: &str = "carol@example.com";
const DAVE: &str = "dave@example.com";
const EVE: &str = "eve@example.com";

// Live tests share one SpiceDB with the other `spicedb-live` binaries, which
// empty it, so they run one at a time: this lock serializes them within the
// binary, and the nextest group serializes them across binaries.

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
