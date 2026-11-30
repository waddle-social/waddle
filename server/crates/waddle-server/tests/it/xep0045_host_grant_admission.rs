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
use waddle_server::test_support::with_host_grant_admission_gate;
use waddle_xmpp::ingress::IngressEffectIntent;
use waddle_xmpp::Stanza;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const FORBIDDEN: (ErrorType, DefinedCondition) = (ErrorType::Auth, DefinedCondition::Forbidden);
const SERVICE_UNAVAILABLE: (ErrorType, DefinedCondition) =
    (ErrorType::Cancel, DefinedCondition::ServiceUnavailable);

/// A raw connection pool on the fixture's database, for observing and
/// holding locks from outside the server's own pool.
async fn observer(fixture: &GrantFixture) -> sqlx::PgPool {
    sqlx::PgPool::connect(fixture.ingress.db.database_url())
        .await
        .expect("observer connection")
}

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

/// Wait until some backend of this database waits for a lock another
/// backend holds. PostgreSQL reports the conflict itself; the interval only
/// spaces the polls.
async fn wait_for_blocked_backend(observer: &sqlx::PgPool) {
    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_catalog.pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock' \
               AND cardinality(pg_catalog.pg_blocking_pids(pid)) > 0",
        )
        .fetch_one(observer)
        .await
        .expect("lock observation");
        if blocked > 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no backend waited for the scope guard"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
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
async fn acceptance_first_makes_the_revoke_wait_and_keeps_the_accepted_children() {
    let Some(fixture) = GrantFixture::active("hg_acceptance_first").await else {
        return;
    };
    let observer = observer(&fixture).await;
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    let submission = fixture.room_submission("accepted-first", "accepted before the revoke");

    // The acceptance is admitted and holds the scope's guard.
    let mut acceptance = tokio::spawn({
        let uow = fixture.ingress.uow.clone();
        let submission = submission.clone();
        let (entered, proceed) = (Arc::clone(&entered), Arc::clone(&proceed));
        async move {
            with_host_grant_admission_gate(entered, proceed, async {
                commit_submission(&uow, &submission, 1).await
            })
            .await
        }
    });
    wait_for_gate(&entered, &mut acceptance).await;

    // The revoke cannot commit while the acceptance is unresolved.
    let command = fixture.command(OWNER, SENDER, RoomAffiliation::None).await;
    let revoke = tokio::spawn({
        let store = fixture.store.clone();
        let policy = fixture.policy.clone();
        let command = command.clone();
        async move { store.set_affiliation(&command, &policy).await }
    });
    wait_for_blocked_backend(&observer).await;
    assert!(!revoke.is_finished());
    assert_eq!(fixture.generation().await, command.expected_generation);

    proceed.notify_one();
    let decision = acceptance
        .await
        .expect("acceptance task")
        .expect("acceptance commits");
    assert_eq!(
        decision.class,
        IngressDecisionClass::Accepted,
        "{decision:?}"
    );
    let receipt = revoke.await.expect("revoke task").expect("revoke commits");
    assert!(matches!(receipt, MutationReceipt::Recorded(_)));
    assert_eq!(
        fixture.affiliations(SENDER).await,
        Some((RoomAffiliation::None, RoomAffiliation::None))
    );

    // The revoke erased nothing that was accepted: the manifest and its
    // children are as sealed, and a retransmission replays the acceptance
    // instead of deciding it again under today's policy.
    let key = decision.message_key.expect("key");
    let manifest = fixture.manifest(key).await.expect("sealed manifest");
    let replay = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("replayed acceptance");
    assert!(replay.class.advances());
    assert!(!matches!(
        replay.class,
        IngressDecisionClass::AuthorizationDenied | IngressDecisionClass::PolicyDenied
    ));
    assert_eq!(replay.message_key, Some(key));
    assert_eq!(fixture.manifest(key).await, Some(manifest));

    // A new stanza of the revoked sender is refused.
    let later = fixture.room_submission("after-the-revoke", "not accepted");
    let decision = commit_submission(&fixture.ingress.uow, &later, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::AuthorizationDenied);
    assert_eq!(refusal(&decision), FORBIDDEN);
    observer.close().await;
    fixture.close().await;
}

#[tokio::test]
async fn a_backend_that_dies_before_commit_accepts_nothing() {
    let Some(fixture) = GrantFixture::active("hg_backend_death").await else {
        return;
    };
    let observer = observer(&fixture).await;
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    let submission = fixture.room_submission("backend-death", "never acknowledged");
    let mut acceptance = tokio::spawn({
        let uow = fixture.ingress.uow.clone();
        let submission = submission.clone();
        let (entered, proceed) = (Arc::clone(&entered), Arc::clone(&proceed));
        async move {
            with_host_grant_admission_gate(entered, proceed, async {
                commit_submission(&uow, &submission, 1).await
            })
            .await
        }
    });
    wait_for_gate(&entered, &mut acceptance).await;

    // The acceptance transaction has read the policy state and holds the
    // guard. Its backend is terminated before it records or commits.
    let backends: Vec<i32> = sqlx::query_scalar(
        "SELECT pid FROM pg_catalog.pg_stat_activity \
         WHERE datname = current_database() AND state = 'idle in transaction' \
           AND pid <> pg_catalog.pg_backend_pid()",
    )
    .fetch_all(&observer)
    .await
    .expect("acceptance backend");
    let [backend] = backends.as_slice() else {
        panic!("expected one open acceptance transaction, found {backends:?}");
    };
    let terminated: bool = sqlx::query_scalar("SELECT pg_catalog.pg_terminate_backend($1)")
        .bind(backend)
        .fetch_one(&observer)
        .await
        .expect("terminate the backend");
    assert!(terminated);
    proceed.notify_one();

    // No decision is returned, so nothing can execute an effect, and
    // nothing was accepted.
    let failure = acceptance
        .await
        .expect("acceptance task")
        .expect_err("the acceptance cannot commit");
    assert!(!failure.class().advances());
    assert_eq!(fixture.accepted_rows().await, [0, 0, 0, 0]);
    assert_eq!(fixture.ingress.count("ingress_origin_aliases").await, 0);
    // The guard died with the backend: a mutation is not held up.
    fixture
        .set(OWNER, "carol@example.com", RoomAffiliation::Member)
        .await
        .expect("mutation after the dead acceptance");

    // The retransmission is accepted once, on its own transaction.
    let decision = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("retransmission");
    assert_eq!(
        decision.class,
        IngressDecisionClass::Accepted,
        "{decision:?}"
    );
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_some());
    assert_eq!(fixture.ingress.count("ingress_messages").await, 1);
    observer.close().await;
    fixture.close().await;
}

#[tokio::test]
async fn a_stalled_scope_fails_closed_within_bounds_and_other_rooms_progress() {
    let Some(fixture) = GrantFixture::active("hg_stalled_scope").await else {
        return;
    };
    let other = fixture.enroll_another().await;
    assert_eq!(
        fixture.activate_current(&other).await,
        Activation::Activated
    );
    let observer = observer(&fixture).await;

    // A writer holds the first scope's guard and does not finish.
    let mut stalled = observer.begin().await.expect("stalled transaction");
    sqlx::query("SELECT 1 FROM host_grant_scopes WHERE lifecycle_id = $1 FOR UPDATE")
        .bind(fixture.scope.lifecycle.to_storage())
        .execute(&mut *stalled)
        .await
        .expect("hold the scope guard");

    // Acceptance in that scope gives up after its bounded lock wait and
    // accepts nothing.
    let started = Instant::now();
    let blocked = fixture.room_submission("stalled-scope", "waits for nothing");
    let failure = commit_submission(&fixture.ingress.uow, &blocked, 1)
        .await
        .expect_err("the guard is held");
    assert_eq!(failure.class(), IngressDecisionClass::Timeout);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(fixture.accepted_rows().await, [0, 0, 0, 0]);

    // So does a mutation of that scope, with a typed result.
    let started = Instant::now();
    assert!(matches!(
        fixture.set(OWNER, PEER, RoomAffiliation::None).await,
        Err(HostGrantError::Busy)
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    // The policy read that prepares a command takes no lock.
    assert!(
        fixture
            .store
            .candidate_admission(
                &fixture.scope.room,
                &subject(SENDER),
                HostGrantAction::SendMessage,
                &served()
            )
            .await
            .expect("candidate admission")
            .admitted
    );

    // Another community and an unmanaged room are not held up.
    let elsewhere = room_submission(
        &fixture.ingress,
        &other.room,
        "other-scope",
        "another community",
        &[PEER_RESOURCE],
    );
    let decision = commit_submission(&fixture.ingress.uow, &elsewhere, 1)
        .await
        .expect("another scope");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    let unmanaged = room_submission(
        &fixture.ingress,
        &bare("open@muc.example.com"),
        "unmanaged-room",
        "local traffic",
        &[PEER_RESOURCE],
    );
    let decision = commit_submission(&fixture.ingress.uow, &unmanaged, 1)
        .await
        .expect("unmanaged room");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);

    // When the writer goes away, the same stanza is accepted.
    stalled.rollback().await.expect("release the scope guard");
    let decision = commit_submission(&fixture.ingress.uow, &blocked, 1)
        .await
        .expect("after the stall");
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    observer.close().await;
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

#[tokio::test]
async fn a_managed_room_accepts_nothing_without_an_admitted_manifest() {
    let Some(fixture) = GrantFixture::enrolled("hg_closed_scope").await else {
        return;
    };
    // Enrolled but never activated: the scope admits nothing.
    let early = fixture.room_submission("before-activation", "too early");
    let decision = commit_submission(&fixture.ingress.uow, &early, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert_eq!(
        fixture.activate_current(&fixture.scope).await,
        Activation::Activated
    );

    // An acceptance that freezes no manifest is not an admitted acceptance.
    let mut unsealed = fixture.room_submission("no-manifest", "no frozen children");
    let RoomExecutionPath::Local {
        manifest_snapshot, ..
    } = &mut unsealed.plan.room_execution
    else {
        panic!("local room plan");
    };
    *manifest_snapshot = None;
    let decision = commit_submission(&fixture.ingress.uow, &unsealed, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_none());

    // Nor is one whose plan holds no route of the room to stamp a manifest
    // with: the planner records that route only when it routed the
    // groupchat to a connection, as it does not for a sender relayed from
    // another node when no occupant is connected here.
    let mut unrouted = fixture.room_submission("no-room-route", "nobody routed");
    unrouted
        .plan
        .intents
        .retain(|intent| !matches!(intent, IngressEffectIntent::RouteMucGroupchat { .. }));
    let decision = commit_submission(&fixture.ingress.uow, &unrouted, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_none());
    assert_eq!(fixture.ingress.count("mam_messages").await, 0);

    // A retired scope does not hand its room back to unmanaged admission.
    let generation = fixture.generation().await;
    fixture
        .store
        .retire_scope(&RetireScope {
            operation: GrantOperationId::generate(),
            lifecycle: fixture.scope.lifecycle,
            expected_generation: generation,
        })
        .await
        .expect("retire");
    let retired = fixture.room_submission("after-retirement", "closed for good");
    let decision = commit_submission(&fixture.ingress.uow, &retired, 1)
        .await
        .expect("committed refusal");
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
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

#[tokio::test]
async fn a_restart_keeps_legacy_routes_refused_and_restores_no_grant() {
    let Some(fixture) = GrantFixture::active("hg_restart").await else {
        return;
    };
    fixture
        .set(OWNER, SENDER, RoomAffiliation::Outcast)
        .await
        .expect("ban the sender");
    fixture
        .set(OWNER, PEER, RoomAffiliation::None)
        .await
        .expect("revoke the peer");

    // A new process: its own pool, store and permission actor, with nothing
    // carried over in memory.
    let restarted_db = Database::from_config(
        "host-grant-restart",
        &DatabaseConfig::new(
            DatabaseDriver::Postgres,
            fixture.ingress.db.database_url().to_owned(),
        ),
    )
    .await
    .expect("restarted database");
    let restarted_store = HostGrantStore::open(restarted_db.clone()).expect("restarted store");
    let guarded = PermissionActor::spawn(
        PermissionActor::new_for_tests(Arc::new(restarted_db.clone()))
            .with_tenant_resolver(waddle_server::test_support::host_grant_tenant_resolver(&[]))
            .with_host_grant_store(restarted_store.clone()),
    );

    // Every legacy tuple route is refused for the scope's channel and Space,
    // which is how a configured owner or a restored actor would write.
    let channel = Object::new(ObjectType::Channel, fixture.scope.channel_id.as_str());
    let space = Object::new(ObjectType::Space, fixture.scope.space_node.as_str());
    let family: Vec<Relation> = ["owner", "admin", "member", "outcast"]
        .into_iter()
        .map(Relation::new)
        .collect();
    for object in [&channel, &space] {
        let tuple = Tuple::new(
            object.clone(),
            Relation::new("owner"),
            Subject::user(SENDER),
        );
        assert!(matches!(
            legacy_refusal(
                guarded
                    .ask(WriteTuple {
                        tuple: tuple.clone()
                    })
                    .await
            ),
            PermissionError::HostGrantScopeEnrolled
        ));
        assert!(matches!(
            legacy_refusal(guarded.ask(DeleteTuple { tuple }).await),
            PermissionError::HostGrantScopeEnrolled
        ));
        assert!(matches!(
            legacy_refusal(
                guarded
                    .ask(ReplaceExclusiveRelation {
                        object: object.clone(),
                        subject: Subject::user(SENDER),
                        family: family.clone(),
                        replacement: Some(Relation::new("owner")),
                    })
                    .await
            ),
            PermissionError::HostGrantScopeEnrolled
        ));
        assert!(matches!(
            legacy_refusal(
                guarded
                    .ask(SwapExclusiveRelation {
                        object: object.clone(),
                        subject: Subject::user(SENDER),
                        family: family.clone(),
                        expected: Some(Relation::new("outcast")),
                        replacement: Some(Relation::new("owner")),
                    })
                    .await
            ),
            PermissionError::HostGrantScopeEnrolled
        ));
    }
    // Attaching another channel to the scope's Space is such a write too.
    assert!(matches!(
        legacy_refusal(
            guarded
                .ask(WriteTuple {
                    tuple: Tuple::new(
                        Object::new(ObjectType::Channel, "some-other-channel"),
                        Relation::new("parent"),
                        Subject::userset(SubjectType::Space, fixture.scope.space_node.as_str(), ""),
                    ),
                })
                .await
        ),
        PermissionError::HostGrantScopeEnrolled
    ));
    // Objects outside every scope are written as before.
    guarded
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(ObjectType::Channel, "some-other-channel"),
                Relation::new("member"),
                Subject::user(SENDER),
            ),
        })
        .await
        .expect("unmanaged channel");

    // A writer that does not carry the guard can still leave tuples in the
    // legacy mirror. They grant nothing here: canonical state is unchanged
    // and admission keeps refusing.
    let unguarded = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
        restarted_db.clone(),
    )));
    unguarded
        .ask(WriteTuple {
            tuple: Tuple::new(
                channel.clone(),
                Relation::new("owner"),
                Subject::user(SENDER),
            ),
        })
        .await
        .expect("unguarded legacy write");
    assert_eq!(
        fixture.affiliations(SENDER).await,
        Some((RoomAffiliation::Outcast, RoomAffiliation::Outcast))
    );
    assert!(
        !restarted_store
            .candidate_admission(
                &fixture.scope.room,
                &subject(SENDER),
                HostGrantAction::SendMessage,
                &served()
            )
            .await
            .expect("candidate admission")
            .admitted
    );
    let after_restart = room_submission(
        &fixture.ingress,
        &fixture.scope.room,
        "after-restart",
        "still banned",
        &[],
    );
    let decision = commit_submission(&fixture.ingress.uow, &after_restart, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::AuthorizationDenied);
    assert_eq!(refusal(&decision), FORBIDDEN);

    drop(guarded);
    drop(unguarded);
    drop(restarted_store);
    drop(restarted_db);
    fixture.close().await;
}

#[tokio::test]
async fn a_replica_admits_a_managed_room_only_after_it_verified_its_privileges() {
    let Some(fixture) = GrantFixture::active("hg_unattached").await else {
        return;
    };
    // A replica whose startup check did not pass holds no attachment. It
    // treats the enrolled scope as unavailable, for members too.
    let replica = fixture.ingress.authority().await;
    let refused = fixture.room_submission("unverified-replica", "not admitted here");
    let decision = replica.commit(&refused).await;
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_none());

    // A room no scope manages is not affected.
    let unmanaged = room_submission(
        &fixture.ingress,
        &bare("open@muc.example.com"),
        "unverified-unmanaged",
        "local traffic",
        &[PEER_RESOURCE],
    );
    assert_eq!(
        replica.commit(&unmanaged).await.class,
        IngressDecisionClass::Accepted
    );

    // The schema owner's login is not the restricted runtime role, so the
    // check a server runs when it starts yields no attachment for it.
    let permissions = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
        fixture.ingress.db.clone(),
    )));
    assert!(matches!(
        HostGrantAttachment::verify(
            &fixture.store,
            &permissions,
            served(),
            RestoreEpoch::INITIAL
        )
        .await,
        Err(HostGrantError::UnsafeRuntimePrivileges { .. })
    ));

    // Once the replica holds an attachment, a new stanza is admitted. The
    // attachment is set once.
    let attachment = || async {
        HostGrantAttachment::unfenced_for_test(&fixture.store, served())
            .await
            .expect("attachment")
    };
    assert!(replica.attach_host_grants(attachment().await));
    assert!(!replica.attach_host_grants(attachment().await));
    let admitted = fixture.room_submission("verified-replica", "admitted now");
    assert_eq!(
        replica.commit(&admitted).await.class,
        IngressDecisionClass::Accepted
    );
    // The earlier refusal is a recorded outcome: its retransmission is
    // answered with the same error.
    let replay = replica.commit(&refused).await;
    assert_eq!(replay.class, IngressDecisionClass::ExistingCommitted);
    assert_eq!(refusal(&replay), SERVICE_UNAVAILABLE);
    assert!(replica.drain_and_join(Duration::from_secs(5)).await);
    fixture.close().await;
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

#[tokio::test]
async fn a_room_address_that_is_not_canonical_is_refused_on_postgresql() {
    let Some(fixture) = GrantFixture::active("hg_noncanonical_room").await else {
        return;
    };
    // The managed room under a spelling the identity profile does not
    // accept: the rooted form of its domain. Room bindings are keyed by the
    // canonical address, so this spelling cannot be looked up, and it is
    // refused rather than treated as a room no scope manages.
    let rooted: jid::BareJid = format!("{}.", fixture.scope.room)
        .parse()
        .expect("rooted room address");
    assert_ne!(rooted, fixture.scope.room);
    let submission = room_submission(
        &fixture.ingress,
        &rooted,
        "rooted-room",
        "another spelling",
        &[PEER_RESOURCE],
    );
    let decision = commit_submission(&fixture.ingress.uow, &submission, 1)
        .await
        .expect("committed refusal");
    assert_eq!(decision.class, IngressDecisionClass::PolicyDenied);
    assert_eq!(refusal(&decision), SERVICE_UNAVAILABLE);
    assert!(fixture
        .manifest(decision.message_key.expect("key"))
        .await
        .is_none());
    fixture.close().await;
}
