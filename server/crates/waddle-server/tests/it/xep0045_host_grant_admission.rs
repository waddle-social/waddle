//! XEP-0045 groupchat acceptance in a room managed by an enrolled host-grant
//! scope (ADR-0020 D5, first slice).
//!
//! A managed members-only room accepts a fresh groupchat only when the
//! canonical PostgreSQL policy state admits the sender, and the decision is
//! made inside the acceptance transaction, under the scope's guard. The
//! acceptance is reduced to the admitted audience: whoever the plan names
//! and the policy does not admit is frozen no child, and does not keep the
//! stanza from the others. A refused stanza is answered with a committed
//! stanza error from the room to the sender: `forbidden` (type `auth`) when
//! the sender holds no grant that allows the send, and `service-unavailable`
//! (type `cancel`) when the scope admits nothing, the replica has not
//! verified its privileges on the grant store, or the acceptance is not one
//! a managed room takes. Rooms that no scope manages, and SQLite
//! deployments, keep their existing admission.
//!
//! The plans here are built by hand around the room route; the plans the
//! room planner itself produces are covered in
//! `xep0045_host_grant_audience.rs`.
//!
//! These cases run the production commit path against PostgreSQL. SpiceDB is
//! not involved in admission, and the cases that need to show so use the
//! local permission backend as a projection that never answers. The fixture
//! activates each scope in place of a verified projection; the projection
//! itself is covered in `host_grant_projection.rs`.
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
use std::time::{Duration, Instant};

use host_grant_support::{
    bare, issuance_policy, refusal, room_submission, sealed_manifest, served, subject,
    GrantFixture, OWNER, PEER, PEER_RESOURCE, SENDER,
};
use ingress_support::IngressFixture;
use kameo::actor::Spawn;
use kameo::error::SendError;
use tokio::sync::Notify;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::ExternalEffect;
use waddle_server::ingress::{IngressDecision, IngressDecisionClass, RoomExecutionPath};
use waddle_server::permissions::host_grant::{
    Activation, GrantOperationId, HostGrantAction, HostGrantAttachment, HostGrantAuthority,
    HostGrantError, HostGrantStore, MutationReceipt, Reconciliation, RestoreEpoch, RetireScope,
    RoomAffiliation,
};
use waddle_server::permissions::{
    DeleteTuple, Object, ObjectType, PermissionActor, PermissionError, Relation,
    ReplaceExclusiveRelation, Subject, SubjectType, SwapExclusiveRelation, Tuple, WriteTuple,
};
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::Stanza;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const FORBIDDEN: (ErrorType, DefinedCondition) = (ErrorType::Auth, DefinedCondition::Forbidden);
const SERVICE_UNAVAILABLE: (ErrorType, DefinedCondition) =
    (ErrorType::Cancel, DefinedCondition::ServiceUnavailable);

/// The accounts a decision's sealed manifest froze a child for, sorted. An
/// accepted room stanza always seals one.
async fn frozen_accounts(fixture: &GrantFixture, decision: &IngressDecision) -> Vec<String> {
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    let manifest = fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .expect("sealed manifest");
    let mut accounts: Vec<String> = manifest
        .children
        .iter()
        .filter_map(|child| {
            child
                .target
                .as_ref()
                .map(|target| target.to_bare().to_string())
        })
        .collect();
    accounts.sort();
    accounts.dedup();
    accounts
}

/// Wait until `acceptance` reached the host-grant admission gate. One that
/// finished first never reached it, and its outcome is the failure.
async fn wait_for_gate<T: std::fmt::Debug>(
    entered: &Notify,
    acceptance: &mut tokio::task::JoinHandle<T>,
) {
    tokio::select! {
        () = entered.notified() => {}
        outcome = acceptance => {
            panic!("the acceptance finished before the admission gate: {outcome:?}")
        }
        () = tokio::time::sleep(Duration::from_secs(10)) => {
            panic!("the acceptance did not reach the admission gate within 10 s")
        }
    }
}

#[tokio::test]
async fn a_room_no_scope_manages_keeps_its_admission() {
    // SQLite holds no canonical grant store: every room is unmanaged.
    let sqlite = IngressFixture::sqlite().await;
    let room = bare("open@muc.example.com");
    let submission = room_submission(&sqlite, &room, "sqlite-open", "hello", &[PEER_RESOURCE]);
    let decision = commit_submission(&sqlite.uow, &submission, 1)
        .await
        .expect("unmanaged room on SQLite");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    assert!(sealed_manifest(&sqlite, decision.message_key.expect("key"))
        .await
        .is_some());
    sqlite.close().await;

    // On PostgreSQL a room outside every scope is accepted as before, also
    // for a sender and an audience that hold no grant anywhere.
    let Some(fixture) = GrantFixture::active("hg_unmanaged_room").await else {
        return;
    };
    let submission = room_submission(
        &fixture.ingress,
        &room,
        "postgres-open",
        "hello",
        &["stranger@example.com/phone"],
    );
    let decision = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("unmanaged room on PostgreSQL");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_some());
    fixture.close().await;
}

#[tokio::test]
async fn a_member_is_admitted_and_the_manifest_freezes_the_admitted_audience() {
    let Some(fixture) = GrantFixture::active("hg_admitted").await else {
        return;
    };
    let submission = fixture.room_submission("admitted", "hello members");
    let decision = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("admitted groupchat");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    let manifest = fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .expect("sealed manifest");
    assert_eq!(manifest.room, fixture.scope.room);
    let mut targets: Vec<String> = manifest
        .children
        .iter()
        .filter_map(|child| child.target.as_ref().map(ToString::to_string))
        .collect();
    targets.sort();
    targets.dedup();
    assert_eq!(
        targets,
        vec![PEER_RESOURCE.to_owned(), submission.sender.to_string()]
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_revoke_committed_after_a_candidate_read_is_seen_by_acceptance() {
    let Some(fixture) = GrantFixture::active("hg_revoke_before").await else {
        return;
    };
    // The planner's view: the sender is a member, at this generation.
    let candidate = fixture
        .store
        .candidate_admission(
            &fixture.scope.room,
            &subject(SENDER),
            HostGrantAction::SendMessage,
            &served(),
        )
        .await
        .expect("candidate admission");
    assert!(candidate.admitted);
    assert_eq!(candidate.lifecycle, Some(fixture.scope.lifecycle));
    assert_eq!(candidate.generation, Some(fixture.generation().await));
    let submission = fixture.room_submission("stale-candidate", "sent after the revoke");

    // The revoke commits before acceptance begins.
    fixture
        .set(OWNER, SENDER, RoomAffiliation::None)
        .await
        .expect("revoke the sender");

    // Acceptance reads the policy state again, under the guard, and accepts
    // neither the manifest nor any child.
    let decision = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::AuthorizationDenied);
    assert_eq!(refusal(&decision), FORBIDDEN);
    let [ExternalEffect::Frame(frame)] = decision.external.as_slice() else {
        panic!("a refusal sends one frame");
    };
    let Stanza::Message(reply) = frame.as_ref() else {
        panic!("a refusal replies with a message");
    };
    // XEP-0045: the error comes from the room and goes to the sender.
    assert_eq!(reply.from, Some(fixture.scope.room.clone().into()));
    assert_eq!(reply.to, Some(submission.sender.clone().into()));
    let key = decision.message_key.expect("the refusal is committed");
    assert!(fixture.manifest(key).await.is_none());
    // The canonical row of the refusal and its one error-reply intent; no
    // archive row and no delivery child.
    assert_eq!(fixture.accepted_rows().await, [1, 1, 0, 0]);

    // A retransmission resolves to the recorded refusal and accepts nothing.
    let replay = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("replayed refusal");
    assert_eq!(replay.class, IngressDecisionClass::ExistingCommitted);
    assert_eq!(replay.message_key, Some(key));
    assert!(fixture.manifest(key).await.is_none());
    assert_eq!(fixture.accepted_rows().await, [1, 1, 0, 0]);
    fixture.close().await;
}

#[tokio::test]
async fn a_recipient_whose_grant_no_longer_allows_reading_is_never_frozen() {
    let Some(fixture) = GrantFixture::active("hg_recipient_revoked").await else {
        return;
    };
    fixture
        .set(OWNER, PEER, RoomAffiliation::None)
        .await
        .expect("revoke the peer");

    // The room still seats the revoked peer. The stanza is accepted for the
    // admitted audience, which is the sender alone: no child is frozen for
    // the peer, and the route the acceptance recorded does not name it.
    let seated = fixture.room_submission("peer-still-seated", "who reads this?");
    let decision = commit_submission(&fixture.ingress.uow, &seated, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![SENDER.to_owned()]
    );
    let manifest = fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .expect("sealed manifest");
    for intent in manifest.recorded_intents() {
        let IngressEffectIntent::RouteMucGroupchat { occupants, .. } = intent else {
            continue;
        };
        assert_eq!(occupants, &vec![seated.sender.clone()]);
    }
    // A retransmission replays that acceptance; it does not widen it.
    let replay = commit_submission(&fixture.ingress.uow, &seated, 1)
        .await
        .expect("replayed acceptance");
    assert_eq!(replay.message_key, decision.message_key);
    assert_eq!(
        fixture.manifest(decision.message_key.expect("key")).await,
        Some(manifest)
    );

    // Without the peer seated the outcome is the same.
    let unseated = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "peer-unseated",
        "members only",
        &[],
    );
    let decision = commit_submission(&fixture.ingress.uow, &unseated, 1)
        .await
        .expect("admitted groupchat");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![SENDER.to_owned()]
    );
    fixture.close().await;
}

#[tokio::test]
async fn admission_does_not_depend_on_the_projection() {
    let Some(fixture) = GrantFixture::active("hg_projection_absent").await else {
        return;
    };
    // A projection target that never gives an acknowledged answer.
    let unavailable = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
        fixture.ingress.db.clone(),
    )));
    let authority =
        HostGrantAuthority::new(fixture.store.clone(), unavailable, fixture.policy.clone());

    // A new grant is recorded and cannot become effective.
    let grant = fixture
        .command(OWNER, "carol@example.com", RoomAffiliation::Member)
        .await;
    authority.set_affiliation(&grant).await.expect("grant");
    assert_eq!(
        authority
            .reconcile(fixture.scope.lifecycle)
            .await
            .expect("reconciliation"),
        Reconciliation::ProjectionUnknown
    );
    assert_eq!(
        fixture.affiliations("carol@example.com").await,
        Some((RoomAffiliation::Member, RoomAffiliation::None))
    );
    let with_carol = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "pending-grant-seated",
        "carol is not admitted yet",
        &[PEER_RESOURCE, "carol@example.com/phone"],
    );
    let decision = commit_submission(&fixture.ingress.uow, &with_carol, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![PEER.to_owned(), SENDER.to_owned()]
    );

    // Grants that were effective keep admitting meanwhile.
    let members = fixture.room_submission("effective-grants", "still admitted");
    let decision = commit_submission(&fixture.ingress.uow, &members, 1)
        .await
        .expect("admitted groupchat");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);

    // A revoke takes effect at its commit, whatever the projection does.
    let revoke = fixture.command(OWNER, PEER, RoomAffiliation::None).await;
    authority.set_affiliation(&revoke).await.expect("revoke");
    let after_revoke = fixture.room_submission("revoked-peer", "the peer was revoked");
    let decision = commit_submission(&fixture.ingress.uow, &after_revoke, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![SENDER.to_owned()]
    );

    // A backlog of unprojected operations holds nothing up: mutations
    // commit, admission continues, and each pass reports the projection as
    // unknown without changing canonical state.
    for round in 0..12 {
        let affiliation = if round % 2 == 0 {
            RoomAffiliation::Outcast
        } else {
            RoomAffiliation::None
        };
        fixture
            .set(OWNER, "carol@example.com", affiliation)
            .await
            .expect("mutation with the projection behind");
    }
    let pending = authority.recover_pending().await.expect("recovery pass");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, fixture.scope.lifecycle);
    assert!(matches!(
        pending[0].1,
        Ok(Reconciliation::ProjectionUnknown)
    ));
    assert!(fixture.state(&fixture.scope).await.projection_pending());
    let alone = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "backlog",
        "admission continues",
        &[],
    );
    let decision = commit_submission(&fixture.ingress.uow, &alone, 1)
        .await
        .expect("admitted groupchat");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    fixture.close().await;
}

#[tokio::test]
async fn negative_overrides_win_over_alternate_grants_and_room_occupancy() {
    let Some(fixture) = GrantFixture::active("hg_negative_override").await else {
        return;
    };
    // Grants that other stores hold for the same room: the legacy tuple
    // mirror and the durable room affiliations. None of them is canonical.
    let alternate_grants = |account: &'static str| {
        let ingress = &fixture.ingress;
        let channel = fixture.scope.channel_id.clone();
        let room = fixture.scope.room.to_string();
        async move {
            for relation in ["owner", "member"] {
                ingress
                    .execute(
                        "INSERT INTO permission_tuples (id, tenant_id, object_type, object_id, \
                         relation, subject_type, subject_id) \
                         VALUES (?, 'example.com', 'channel', ?, ?, 'user', ?)",
                        waddle_server::db_params![
                            uuid::Uuid::new_v4().to_string(),
                            channel.as_str(),
                            relation,
                            account
                        ],
                    )
                    .await;
            }
            ingress
                .execute(
                    "INSERT INTO clustering_muc_room_affiliations (room_jid, member_jid, \
                     affiliation) VALUES (?, ?, 'owner') \
                     ON CONFLICT (room_jid, member_jid) DO UPDATE SET affiliation = 'owner'",
                    waddle_server::db_params![room.as_str(), account],
                )
                .await;
        }
    };

    // An account without any canonical affiliation is not a member of a
    // members-only room, whatever else names it and although the room seats
    // it.
    alternate_grants("dave@example.com").await;
    let with_stranger = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "unaffiliated-occupant",
        "members only",
        &[PEER_RESOURCE, "dave@example.com/phone"],
    );
    let decision = commit_submission(&fixture.ingress.uow, &with_stranger, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![PEER.to_owned(), SENDER.to_owned()]
    );

    // A banned recipient stays banned although it was an admin and other
    // stores still call it an owner.
    fixture
        .set(OWNER, PEER, RoomAffiliation::Admin)
        .await
        .expect("admin");
    assert_eq!(
        fixture.activate_current(&fixture.scope).await,
        Activation::Activated
    );
    fixture
        .set(OWNER, PEER, RoomAffiliation::Outcast)
        .await
        .expect("ban the admin");
    alternate_grants(PEER).await;
    let banned_peer = fixture.room_submission("banned-recipient", "not for the outcast");
    let decision = commit_submission(&fixture.ingress.uow, &banned_peer, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![SENDER.to_owned()]
    );

    // A banned sender is refused every send, which is how a correction or a
    // retraction of its own message would travel as well.
    fixture
        .set(OWNER, SENDER, RoomAffiliation::Outcast)
        .await
        .expect("ban the sender");
    alternate_grants(SENDER).await;
    for action in HostGrantAction::ALL {
        assert!(
            !fixture
                .store
                .candidate_admission(&fixture.scope.room, &subject(SENDER), action, &served())
                .await
                .expect("candidate admission")
                .admitted,
            "{action:?}"
        );
    }
    let banned_sender = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "banned-sender",
        "an outcast cannot send",
        &[],
    );
    let decision = commit_submission(&fixture.ingress.uow, &banned_sender, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::AuthorizationDenied);
    assert_eq!(refusal(&decision), FORBIDDEN);
    fixture.close().await;
}

/// The error a legacy tuple write is refused with.
fn legacy_refusal<T: std::fmt::Debug, M>(
    result: Result<T, SendError<M, PermissionError>>,
) -> PermissionError {
    match result {
        Err(SendError::HandlerError(error)) => error,
        Err(_) => panic!("the permission actor did not answer"),
        Ok(value) => panic!("the legacy write was not refused: {value:?}"),
    }
}

/// The fixture's replica runs no S2S snapshot, so it admits no remote
/// domain: every grant of a remote account contributes nothing there. The
/// decisions with S2S on are covered in `host_grant_remote_principals.rs`.
#[tokio::test]
async fn with_s2s_off_no_grant_of_a_remote_account_contributes_at_admission() {
    let Some(fixture) = GrantFixture::active("hg_remote_privileged").await else {
        return;
    };
    let trusting = issuance_policy(&["trusted.example"]);
    let remote_admin = "admin@trusted.example";
    let remote_member = "guest@remote.example";
    // Issuance records an admin grant for a trusted home and a member grant
    // for any home; both are activated.
    for (account, affiliation) in [
        (remote_admin, RoomAffiliation::Admin),
        (remote_member, RoomAffiliation::Member),
    ] {
        let command = fixture.command(OWNER, account, affiliation).await;
        fixture
            .store
            .set_affiliation(&command, &trusting)
            .await
            .expect("remote grant");
        assert_eq!(
            fixture.activate_current(&fixture.scope).await,
            Activation::Activated
        );
        assert_eq!(
            fixture.affiliations(account).await,
            Some((affiliation, affiliation))
        );
    }

    // The stored admin grant is honoured as no grant: it confers neither
    // moderation nor the member-level read and send the table derives from
    // it. Neither is the member-level grant: its domain is not admitted.
    for action in HostGrantAction::ALL {
        assert!(
            !fixture
                .store
                .candidate_admission(
                    &fixture.scope.room,
                    &subject(remote_admin),
                    action,
                    &served()
                )
                .await
                .expect("candidate admission")
                .admitted,
            "{action:?}"
        );
    }
    for action in HostGrantAction::ALL {
        assert!(
            !fixture
                .store
                .candidate_admission(
                    &fixture.scope.room,
                    &subject(remote_member),
                    action,
                    &served()
                )
                .await
                .expect("candidate admission")
                .admitted,
            "{action:?}"
        );
    }

    // Acceptance decides the same under the guard: neither remote account
    // is frozen a child, and the served members are.
    let seated = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "remote-occupants",
        "who is admitted?",
        &[
            PEER_RESOURCE,
            "admin@trusted.example/desk",
            "guest@remote.example/phone",
        ],
    );
    let decision = commit_submission(&fixture.ingress.uow, &seated, 1)
        .await
        .expect("accepted for the admitted audience");
    assert_eq!(
        frozen_accounts(&fixture, &decision).await,
        vec![PEER.to_owned(), SENDER.to_owned()]
    );

    // A deployment that serves no account domain honours no privileged
    // grant at all, the room owner's included.
    let nowhere = waddle_server::permissions::host_grant::ServedAccountDomains::default();
    assert!(
        !fixture
            .store
            .candidate_admission(
                &fixture.scope.room,
                &subject(OWNER),
                HostGrantAction::Read,
                &nowhere
            )
            .await
            .expect("candidate admission")
            .admitted
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_managed_room_refuses_work_it_cannot_account_for() {
    let Some(fixture) = GrantFixture::active("hg_unclassified").await else {
        return;
    };
    // A plan that carries an occupant private message beside the room
    // route: work that is neither the room's own nor a copy of the
    // groupchat for a principal. The whole stanza is refused.
    let mut private = fixture.room_submission("unclassified-intent", "with a private copy");
    private
        .plan
        .intents
        .push(IngressEffectIntent::RouteOccupantPm {
            recipient: PEER_RESOURCE.parse().expect("recipient"),
            sender: private.sender.clone(),
        });
    let decision = commit_submission(&fixture.ingress.uow, &private, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_none());
    assert_eq!(fixture.ingress.count("mam_messages").await, 0);

    // Work for another archive than the room's is refused too.
    let mut foreign = fixture.room_submission("foreign-archive", "tombstoned elsewhere");
    foreign
        .plan
        .intents
        .push(IngressEffectIntent::RetractionTombstone {
            mutation: waddle_xmpp::ingress::RetractionTombstoneMutation {
                archive: bare(PEER),
                target_stanza_id: waddle_xmpp_core::xep0359::StanzaId::new(
                    "foreign-target",
                    bare(PEER).into(),
                ),
                retraction_stanza_id: waddle_xmpp_core::xep0359::StanzaId::new(
                    "foreign-retraction",
                    bare(PEER).into(),
                ),
            },
        });
    let decision = commit_submission(&fixture.ingress.uow, &foreign, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);

    // A sender who is not admitted learns only that, whatever the plan
    // holds.
    fixture
        .set(OWNER, SENDER, RoomAffiliation::None)
        .await
        .expect("revoke the sender");
    let mut both = fixture.room_submission("unclassified-and-revoked", "refused as forbidden");
    both.plan
        .intents
        .push(IngressEffectIntent::RouteOccupantPm {
            recipient: PEER_RESOURCE.parse().expect("recipient"),
            sender: both.sender.clone(),
        });
    let decision = commit_submission(&fixture.ingress.uow, &both, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::AuthorizationDenied);
    assert_eq!(refusal(&decision), FORBIDDEN);
    fixture.close().await;
}
