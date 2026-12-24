//! Exercise the writer fence at token publication and across a cold restart.

use std::path::Path;
use std::time::Duration;

use waddle_server::audit_trail::{AuthorizedParticipant, RoomOccupant};
use waddle_server::call_binding::{BindingEndReason, CallBinding, CallBindingError};
use waddle_server::call_binding_authority::CallBindingAuthorityError;
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::db::Database;
use waddle_server::test_support::{
    drain_bound_call_teardown_at, drain_terminal_muji_at_admission,
    websocket_state_with_durable_calls_on_database,
};
use waddle_server::time::now_ms;
use waddle_sfu::{CallId, Identity, LiveParticipant, ObservedCallSids, ParticipantSid, RoomSid};
use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::NS_CALL_LOCK;
use waddle_xmpp::xep::xep0421::OccupantId;
use waddle_xmpp_core::types::Role;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::super::participant_notices::{
    full_jid, join_call, join_call_response, join_room, room, Fixture,
};
use super::super::{manifest, member, provider};
use super::races::set_role;
use super::{completion_note, live_mute_fixture};
use crate::xep0050_call_mute_all_ws::{assert_error, set_lock};

async fn open_room_call(path: &Path) -> Fixture {
    let db = Database::from_tenant_db(
        "host-lock",
        TenantDb::open(
            path,
            TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION),
        )
        .await
        .expect("open database"),
    );
    let (descriptor, provider, _) = provider();
    let (state, db, manager) = websocket_state_with_durable_calls_on_database(
        descriptor,
        provider,
        &manifest(true),
        None,
        db,
        Duration::from_secs(60),
    )
    .await;
    Fixture::serve(state, db, manager).await
}

#[tokio::test]
async fn lock_and_reconnect_eligibility_survive_reopening_the_database() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("tenant.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("baseline");
    let call = CallId::try_new(room().as_str()).expect("call ID");
    let binding = {
        let fixture = open_room_call(&path).await;
        let mut host = fixture.creator().await;
        join_call(&mut host, "original-call").await;
        completion_note(set_lock(&mut host, NS_CALL_LOCK).await);
        let binding = fixture
            .manager
            .resolve_existing(&call)
            .await
            .expect("read")
            .expect("binding");
        let db = fixture.database.clone();
        drop(host);
        drop(fixture);
        db.close().await.expect("close database");
        binding
    };
    let fixture = open_room_call(&path).await;
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let returning = Identity::from_jid(
        "alice@example.com/phone"
            .parse()
            .expect("returning account"),
    );
    let newcomer = Identity::from_jid("bob@example.com/web".parse().expect("new account"));
    assert!(authority
        .admit_exact_for_participants(
            &call,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: &[returning],
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("returning account can reconnect from another device")
        .is_some());
    assert!(matches!(
        authority
            .admit_exact_for_participants(
                &call,
                binding.id,
                now_ms(),
                AdmissionRequest {
                    identities: std::slice::from_ref(&newcomer),
                    gate: AdmissionGate::Room(AccountStanding::Moderator)
                }
            )
            .await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::CallLocked
        ))
    ));
}

#[tokio::test]
async fn a_locked_call_ends_without_locking_the_next_call_in_the_room() {
    // Terminal Muji cleanup needs a live room actor. The cold-restart
    // fixture exercises durable admission before the room has reloaded.
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);
    let call = binding.call_id.clone();
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let newcomer = Identity::from_jid("bob@example.com/web".parse().expect("new account"));
    assert!(fixture
        .manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("end call"));
    drain_terminal_muji_at_admission(&fixture.state, &call)
        .await
        .expect("cleanup");
    let successor = fixture
        .manager
        .admit(&call, true)
        .await
        .expect("subsequent call");
    assert_ne!(successor.id, binding.id);
    assert!(authority
        .admit_exact_for_participants(
            &call,
            successor.id,
            now_ms(),
            AdmissionRequest {
                identities: &[newcomer],
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("lock ended with call")
        .is_some());
}

#[tokio::test]
async fn a_lock_that_wins_after_initial_admission_prevents_token_publication() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let newcomer = Identity::from_jid("bob@example.com/web".parse().expect("account"));
    let people = std::slice::from_ref(&newcomer);
    let call = &binding.call_id;
    fixture.database.guard().await.expect("tenant DB").execute(
        "CREATE TRIGGER fail_lock BEFORE INSERT ON audit_records WHEN NEW.event_type='host_lock' BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
        (),
    ).await.expect("inject audit failure");
    assert_error(
        set_lock(&mut host, NS_CALL_LOCK).await,
        DefinedCondition::InternalServerError,
    );
    fixture
        .database
        .guard()
        .await
        .expect("tenant DB")
        .execute("DROP TRIGGER fail_lock", ())
        .await
        .expect("restore audit");
    assert!(authority
        .admit_exact_for_participants(
            call,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: people,
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("failed lock did not take effect")
        .is_some());

    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);
    let subject = AuthorizedParticipant {
        identity: newcomer.clone(),
        generation: None,
        subject: member(
            newcomer.as_jid(),
            Some(RoomOccupant {
                room: room(),
                occupant_id: OccupantId::new("bob"),
            }),
        ),
        media_access: waddle_sfu::MediaAccess::Publisher,
    };
    let result = authority
        .publish_for_participants_with_subjects(
            call,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: people,
                gate: AdmissionGate::Room(AccountStanding::Moderator),
            },
            &[subject],
            || -> Option<()> { panic!("the token mint must never run") },
        )
        .await;
    assert!(matches!(
        result,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::CallLocked
        ))
    ));
}

fn in_sfu(client: &WsXmppClient, binding: &CallBinding, sid: &str) -> LiveParticipant {
    LiveParticipant {
        identity: Identity::from_jid(full_jid(client)),
        participant_sid: Some(ParticipantSid::try_new(sid).expect("sid")),
        media_generation: None,
        binding_id: Some(binding.id),
        jti_hash: None,
        media_access: None,
    }
}

#[tokio::test]
async fn a_credential_from_before_the_lock_is_ejected_when_it_connects() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    join_call(&mut bob, "bob-joined").await;
    // The SFU holds Carol, but her join report never arrived.
    let carol = in_sfu(&fixture.client("carol").await, &binding, "PA_carol");
    // Dave holds an old credential and has not connected yet.
    let dave = in_sfu(&fixture.client("dave").await, &binding, "PA_dave");
    let bob = in_sfu(&bob, &binding, "PA_bob");
    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .extend([bob.clone(), carol.clone()]);
    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);

    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(dave.clone());
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    for participant in [&bob, &carol, &dave] {
        let mut evidence = ObservedCallSids::new(
            Some(RoomSid::try_new("RM_removal").expect("room")),
            participant.participant_sid.clone(),
        );
        evidence.binding_id = Some(binding.id);
        authority
            .observe_join_without_credential(
                &binding.call_id,
                binding.id,
                &participant.identity,
                &evidence,
                now_ms(),
            )
            .await
            .expect("observed join");
    }
    let outbox = fixture
        .manager
        .binding_outbox(&binding.call_id)
        .expect("outbox");
    assert_eq!(outbox.queue_stats().await.expect("stats").queued_count, 1);
    drain_bound_call_teardown_at(&fixture.state, &outbox, now_ms())
        .await
        .expect("eject");
    assert_eq!(*admin.occupancy.lock().expect("occupancy"), [bob, carol]);
}

#[tokio::test]
async fn a_room_moderator_outside_a_locked_call_can_still_join_it() {
    let (fixture, mut host, _, _) = live_mute_fixture().await;
    let mut moderator = fixture.client("bob").await;
    let mut member = fixture.client("carol").await;
    join_room(&mut moderator, "bob").await;
    join_room(&mut member, "carol").await;
    set_role(&mut host, "bob", Role::Moderator).await;
    completion_note(set_lock(&mut host, NS_CALL_LOCK).await);

    let refused = join_call_response(&mut member, "member-join").await;
    assert!(
        refused
            .last()
            .is_some_and(|frame| frame.contains("forbidden") && frame.contains("locked this call")),
        "{refused:?}"
    );
    join_call(&mut moderator, "moderator-join").await;
    // The entry is durable: the same account passes from another device.
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let call = CallId::try_new(room().as_str()).expect("call ID");
    let binding = fixture
        .manager
        .resolve_existing(&call)
        .await
        .expect("read")
        .expect("binding");
    let phone = Identity::from_jid("bob@example.com/phone".parse().expect("device"));
    assert!(authority
        .admit_exact_for_participants(
            &call,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: &[phone],
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("moderator's other device")
        .is_some());
}
