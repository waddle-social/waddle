//! The host-grant model (ADR-0020 D5): grant subjects, issuance policy,
//! the actions each affiliation holds, error reporting and the projection
//! of a scope's rooms and grants. These cases need no database.
#![cfg(feature = "test-support")]

// The shared host-grant and ingress fixtures serve several suites; this one
// uses a subset of each.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;

use std::sync::Arc;
use std::time::Duration;

use host_grant_support::{
    bare, issuance_policy, served, subject, GrantFixture, OWNER, PEER, SENDER,
};
use jid::{BareJid, Jid};
use kameo::actor::Spawn;
use uuid::Uuid;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::permissions::host_grant::{
    affiliation_allows, grant_allows, honoured_affiliation, with_host_grant_commit_fault,
    Activation, AdmissionState, BootstrapGrant, ClosedReason, EnrollScope, EnrolledObject,
    GrantGeneration, GrantOperationId, GrantSubject, GrantSubjectError, HostGrantAction,
    HostGrantAttachment, HostGrantCommitFault, HostGrantError, HostGrantStore, IssuanceBasis,
    IssuancePolicy, IssuanceRefusal, ManagedRoom, MutationReceipt, OperationKind, OperationOutcome,
    PrincipalEvidence, PrincipalPolicy, PrincipalWitness, ProjectedGrant, ProjectionIntent,
    ProjectionMarker, ProjectionRefusal, RemoteRefusal, RestoreEpoch, RetireScope, RoomAffiliation,
    ScopeKey, ScopeLifecycleId, ServedAccountDomains, SubjectHome, HOST_GRANT_POLICY_VERSION,
    HOST_GRANT_SCOPE_MAX_GRANT_ROWS,
};
use waddle_server::permissions::{PermissionActor, PermissionError, MAX_AUTHZ_ID_BYTES};
use waddle_server::test_support::activate_host_grant_marker;
use waddle_xmpp::identity::{CanonicalBareJid, CanonicalDomain};

const CAROL: &str = "carol@example.com";

fn canonical_room(room: &BareJid) -> CanonicalBareJid {
    CanonicalBareJid::new(room.clone()).expect("canonical room address")
}

async fn admitted(fixture: &GrantFixture, account: &str, action: HostGrantAction) -> bool {
    fixture
        .store
        .candidate_admission(&fixture.scope.room, &subject(account), action, &served())
        .await
        .expect("candidate admission")
        .admitted
}

#[test]
fn a_grant_subject_is_a_canonical_bare_account_jid() {
    let full: Jid = "carol@example.com/phone".parse().expect("full JID");
    assert_eq!(
        GrantSubject::from_jid(&full),
        Err(GrantSubjectError::FullJid)
    );
    let service: Jid = "muc.example.com".parse().expect("service JID");
    assert_eq!(
        GrantSubject::from_jid(&service),
        Err(GrantSubjectError::ServiceIdentity)
    );
    assert_eq!(
        GrantSubject::new(bare("muc.example.com")),
        Err(GrantSubjectError::ServiceIdentity)
    );
    // The parser keeps a trailing dot; the identity profile's canonical form
    // has none, and the grant key is the canonical text.
    assert_eq!(
        GrantSubject::new(bare("carol@example.com.")),
        Err(GrantSubjectError::NotCanonical)
    );
    let account: Jid = CAROL.parse().expect("account JID");
    let accepted = GrantSubject::from_jid(&account).expect("canonical bare account JID");
    assert_eq!(accepted.as_str(), CAROL);
    assert_eq!(accepted.jid(), &bare(CAROL));
}

#[test]
fn issuance_refuses_service_identities_and_untrusted_privileged_grants() {
    let policy = issuance_policy(&["trusted.example"]);
    // A room or any other identity of a local service is not an account.
    assert_eq!(
        policy.check(&subject("room@muc.example.com"), RoomAffiliation::Member),
        Err(IssuanceRefusal::LocalService)
    );
    for affiliation in RoomAffiliation::ALL {
        assert_eq!(
            policy.check(&subject(CAROL), affiliation),
            Ok(IssuanceBasis::Local),
            "{affiliation:?}"
        );
        let privileged = matches!(affiliation, RoomAffiliation::Owner | RoomAffiliation::Admin);
        assert_eq!(affiliation.confers_privilege_or_moderation(), privileged);
        assert_eq!(
            policy.check(&subject("mallory@remote.example"), affiliation),
            if privileged {
                Err(IssuanceRefusal::UntrustedHome)
            } else {
                Ok(IssuanceBasis::Unprivileged)
            },
            "{affiliation:?}"
        );
        assert_eq!(
            policy.check(&subject("admin@trusted.example"), affiliation),
            Ok(if privileged {
                IssuanceBasis::TrustedHome
            } else {
                IssuanceBasis::Unprivileged
            }),
            "{affiliation:?}"
        );
        // Trusted-home entries match exactly: a subdomain is another home.
        assert_eq!(
            policy
                .check(&subject("admin@sub.trusted.example"), affiliation)
                .is_ok(),
            !privileged,
            "{affiliation:?}"
        );
    }

    let domain = |name: &str| CanonicalDomain::parse_exact(name).expect("canonical domain");
    assert_eq!(
        IssuancePolicy::new([domain("example.com")], [], [domain("example.com")]).err(),
        Some(IssuanceRefusal::TrustedHomeIsLocal)
    );
    for home in ["localhost", "192.0.2.1"] {
        assert_eq!(
            IssuancePolicy::new([domain("example.com")], [], [domain(home)]).err(),
            Some(IssuanceRefusal::InvalidTrustedHome),
            "{home}"
        );
    }
}

#[test]
fn outcast_and_unaffiliated_subjects_hold_no_action_in_the_policy() {
    use HostGrantAction::{
        Delete, DeleteOwnMessage, EditOwnMessage, Manage, Moderate, Read, SendMessage, View,
    };
    for action in HostGrantAction::ALL {
        assert!(!affiliation_allows(RoomAffiliation::Outcast, action));
        assert!(!affiliation_allows(RoomAffiliation::None, action));
        // No explicit affiliation deletes a channel.
        assert_eq!(
            affiliation_allows(RoomAffiliation::Owner, action),
            action != Delete
        );
        assert_eq!(
            affiliation_allows(RoomAffiliation::Admin, action),
            action != Delete
        );
        assert_eq!(
            affiliation_allows(RoomAffiliation::Member, action),
            matches!(
                action,
                View | Read | SendMessage | EditOwnMessage | DeleteOwnMessage
            )
        );
    }
    assert!(!affiliation_allows(RoomAffiliation::Member, Moderate));
    assert!(!affiliation_allows(RoomAffiliation::Member, Manage));
}

#[test]
fn with_s2s_off_only_a_served_account_s_grants_are_honoured() {
    // A replica that runs no S2S snapshot admits no remote domain, so a
    // remote account's grant contributes nothing, member-level grants
    // included; a ban is still a ban. A served account's grants are
    // honoured as stored.
    let principals = PrincipalPolicy::local(served());
    let local = principals.witness(&bare(OWNER), &PrincipalEvidence::NoStream);
    assert_eq!(local, PrincipalWitness::Served);
    for affiliation in RoomAffiliation::ALL {
        assert_eq!(honoured_affiliation(affiliation, &local), affiliation);
        for remote in ["owner@sub.example.com", "owner@trusted.example"] {
            let witness = principals.witness(&bare(remote), &PrincipalEvidence::NoStream);
            assert_eq!(
                witness.remote().map(|witness| witness.admission()),
                Some(Err(RemoteRefusal::S2sDisabled)),
                "{remote}"
            );
            let expected = if affiliation == RoomAffiliation::Outcast {
                RoomAffiliation::Outcast
            } else {
                RoomAffiliation::None
            };
            assert_eq!(honoured_affiliation(affiliation, &witness), expected);
            for action in HostGrantAction::ALL {
                assert!(
                    !grant_allows(affiliation, affiliation, &witness, action),
                    "{remote} {affiliation:?} {action:?}"
                );
            }
        }
        // A recorded ban denies whatever the effective column says.
        for action in HostGrantAction::ALL {
            assert_eq!(
                grant_allows(affiliation, affiliation, &local, action),
                affiliation != RoomAffiliation::Outcast && affiliation_allows(affiliation, action),
                "{affiliation:?} {action:?}"
            );
            assert!(!grant_allows(
                RoomAffiliation::Outcast,
                affiliation,
                &local,
                action
            ));
        }
    }
    let served = ServedAccountDomains::new([
        CanonicalDomain::parse_exact("example.com").expect("canonical domain")
    ]);
    assert_eq!(served.home_of(&bare(OWNER)), SubjectHome::Served);
    // Domains match exactly: neither a subdomain nor a parent is served.
    for remote in [
        "owner@sub.example.com",
        "owner@com",
        "owner@trusted.example",
    ] {
        assert_eq!(
            served.home_of(&bare(remote)),
            SubjectHome::Remote,
            "{remote}"
        );
    }
    assert_eq!(
        ServedAccountDomains::default().home_of(&bare(OWNER)),
        SubjectHome::Remote
    );
}

#[test]
fn an_error_names_its_kind_and_quotes_nothing_it_wraps() {
    // A wrapped failure can quote stored values; the error's own message and
    // its kind never do.
    let wrapped = HostGrantError::ProjectionStore(PermissionError::SpiceDbError(
        "channel room-1@muc.example.com for owner@example.com".to_owned(),
    ));
    assert_eq!(wrapped.kind(), "projection_store");
    let message = wrapped.to_string();
    assert!(!message.contains("example.com"), "{message}");
    assert!(std::error::Error::source(&wrapped).is_some());

    for (error, kind) in [
        (HostGrantError::Busy, "busy"),
        (
            HostGrantError::CommitOutcomeUnknown,
            "commit_outcome_unknown",
        ),
        (HostGrantError::OwnerPhaseRequired, "owner_phase_required"),
        (HostGrantError::ScopeRetired, "scope_retired"),
        (
            HostGrantError::UnsafeRuntimePrivileges {
                component: "host_grants",
            },
            "unsafe_runtime_privileges",
        ),
        (
            HostGrantError::Issuance(IssuanceRefusal::UntrustedHome),
            "issuance",
        ),
        (
            HostGrantError::Projection(ProjectionRefusal::Repeated),
            "projection_refused",
        ),
    ] {
        assert_eq!(error.kind(), kind);
        assert!(!error.to_string().contains('@'), "{error}");
    }
}

#[test]
fn a_projection_states_each_room_and_each_grant_once() {
    let lifecycle = ScopeLifecycleId::generate();
    let stamp = format!(
        "{}_1_{}_{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple(),
        "0".repeat(64)
    );
    let marker = ProjectionMarker::parse(lifecycle, &stamp).expect("canonical stamp");
    let room =
        |name: &str| -> BareJid { format!("{name}@muc.example.com").parse().expect("room jid") };
    let grant = |channel: &str, account: &str, affiliation| ProjectedGrant {
        room: room(channel),
        subject: subject(account),
        affiliation,
    };
    let intent = |channels: &[&str], grants: Vec<ProjectedGrant>| ProjectionIntent {
        marker: marker.clone(),
        rooms: channels.iter().map(|channel| room(channel)).collect(),
        grants,
    };

    // One subject in two rooms and two subjects in one room are distinct.
    intent(
        &["room-a", "room-b"],
        vec![
            grant("room-a", OWNER, RoomAffiliation::Owner),
            grant("room-b", OWNER, RoomAffiliation::Member),
            grant("room-a", PEER, RoomAffiliation::Member),
        ],
    )
    .check_distinct()
    .expect("distinct rooms and grants");

    // A subject's grant stated twice for one room would update the same
    // relationships twice in one request, whatever the two affiliations
    // are; so would a room named twice.
    assert_eq!(
        intent(
            &["room-a"],
            vec![
                grant("room-a", OWNER, RoomAffiliation::Owner),
                grant("room-a", OWNER, RoomAffiliation::Outcast),
            ],
        )
        .check_distinct(),
        Err(ProjectionRefusal::Repeated)
    );
    assert_eq!(
        intent(&["room-a", "room-a"], Vec::new()).check_distinct(),
        Err(ProjectionRefusal::Repeated)
    );
}

#[test]
fn a_projection_keys_each_relationship_by_room_address() {
    let lifecycle = ScopeLifecycleId::generate();
    let stamp = format!(
        "{}_1_{}_{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple(),
        "0".repeat(64)
    );
    let marker = ProjectionMarker::parse(lifecycle, &stamp).expect("canonical stamp");
    let room = |jid: &str| -> BareJid { jid.parse().expect("room jid") };
    let general_a = room("general@muc.a.example");
    let general_b = room("general@muc.b.example");
    let grant = |room: &BareJid| ProjectedGrant {
        room: room.clone(),
        subject: subject(OWNER),
        affiliation: RoomAffiliation::Owner,
    };
    let intent = ProjectionIntent {
        marker,
        rooms: vec![general_a.clone(), general_b.clone()],
        grants: vec![grant(&general_a), grant(&general_b)],
    };

    // Two rooms of one channel id on two services are two rooms: the
    // projection states each and keeps their relationships apart.
    intent.check_distinct().expect("distinct room addresses");
    let relationships = intent.expected_relationships();
    assert_eq!(relationships.len(), 2);
    assert_eq!(
        relationships
            .iter()
            .map(|relationship| relationship.room.clone())
            .collect::<Vec<_>>(),
        vec![general_a.clone(), general_b.clone()]
    );

    // What a marker's digest binds differs with the room it is stated for.
    let relationships_of = |room: &BareJid| {
        let intent = ProjectionIntent {
            grants: vec![grant(room)],
            ..intent.clone()
        };
        intent.expected_relationships()
    };
    assert_ne!(relationships_of(&general_a), relationships_of(&general_b));
}

#[test]
fn a_managed_room_fits_its_authorization_object_by_its_address() {
    // The room JID is the authorization object id, so the whole address, not
    // the channel id alone, must fit the codec's limit.
    let domain = "muc.example.com";
    let fits = "a".repeat(MAX_AUTHZ_ID_BYTES - domain.len() - 1);
    let room: BareJid = format!("{fits}@{domain}").parse().expect("room jid");
    assert_eq!(room.as_str().len(), MAX_AUTHZ_ID_BYTES);
    ManagedRoom::new(room).expect("a room at the limit");

    let too_long = "a".repeat(MAX_AUTHZ_ID_BYTES - domain.len());
    let room: BareJid = format!("{too_long}@{domain}").parse().expect("room jid");
    assert!(too_long.len() <= MAX_AUTHZ_ID_BYTES);
    assert!(matches!(
        ManagedRoom::new(room),
        Err(HostGrantError::UnmanagedRoom)
    ));
}
