//! Exercise the writer fence at token publication and across a cold restart.

use std::path::Path;
use std::time::Duration;

use waddle_server::audit_trail::{AuthorizedParticipant, RoomOccupant};
use waddle_server::call_binding::{BindingEndReason, CallBindingError};
use waddle_server::call_binding_authority::CallBindingAuthorityError;
use waddle_server::db::Database;
use waddle_server::test_support::{
    drain_terminal_muji_at_admission, websocket_state_with_durable_calls_on_database,
};
use waddle_server::time::now_ms;
use waddle_sfu::{CallId, Identity};
use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};
use waddle_xmpp::admin::NS_CALL_LOCK;
use waddle_xmpp::xep::xep0421::OccupantId;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::super::participant_notices::{join_call, room, Fixture};
use super::super::{manifest, member, provider};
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
        .admit_exact_for_participants(&call, binding.id, now_ms(), &[returning])
        .await
        .expect("returning account can reconnect from another device")
        .is_some());
    assert!(matches!(
        authority
            .admit_exact_for_participants(
                &call,
                binding.id,
                now_ms(),
                std::slice::from_ref(&newcomer)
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
        .admit_exact_for_participants(&call, successor.id, now_ms(), &[newcomer])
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
        .admit_exact_for_participants(call, binding.id, now_ms(), people)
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
    };
    let result = authority
        .publish_for_participants_with_subjects(
            call,
            binding.id,
            now_ms(),
            people,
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
