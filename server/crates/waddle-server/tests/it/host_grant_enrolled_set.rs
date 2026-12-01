//! A replica's in-memory enrolled set (`EnrolledScopes`, ADR-0020 D5;
//! gates G11, G14): which room addresses and Spaces enrolled host-grant
//! scopes manage, as the host-grant gate and the permission actor's legacy
//! reads decide it. A room is keyed by its address and a Space by its
//! service and node, so another tenant's same-named channel or Space is not
//! managed by the scope.
//!
//! - The loaded set names every object of an enrolled scope and nothing
//!   else; a spelling of a managed room that is not canonical is undecided,
//!   while one of an unmanaged room keeps its legacy checks.
//! - A scope enrolled after a load is managed from the next refresh on, and
//!   a refresh that fails keeps the set loaded before.
//! - A room outside the set is decided without reading PostgreSQL, so it
//!   keeps its legacy checks while the grants cannot be read; a managed room
//!   is read from PostgreSQL for every decision and fails closed.
//! - A schema without the host-grant relations manages nothing.
//! - Until the set has loaded, every room and Space is undecided:
//!   the gate and the permission actor's legacy reads fail closed.
//!
//! The cases need PostgreSQL only. The fixture attaches the replica without
//! the runtime-privilege check, since its login owns the schema.
#![cfg(feature = "test-support")]

// The shared fixtures serve several host-grant suites; this binary uses a
// subset of each.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use host_grant_support::{bare, served, GrantFixture, OWNER, SENDER};
use jid::BareJid;
use kameo::actor::{ActorRef, Spawn};
use kameo::error::SendError;
use waddle_broker_core::identity::TenantId;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::permissions::host_grant::{
    EnrolledObject, EnrolledScopes, Enrollment, HostGrantAction, HostGrantAttachment,
    HostGrantError, HostGrantGate, HostGrantStore, RoomGate, ScopeKey, ENROLLED_SET_STALE_AFTER,
};
use waddle_server::permissions::{
    CheckPermission, ForTenant, ListRelations, ListSubjects, Object, ObjectType, Permission,
    PermissionActor, PermissionError, Relation, Subject, SubjectType, Tuple, WriteTuple,
};
use waddle_server::test_support::host_grant_tenant_resolver;
use waddle_xmpp::identity::CanonicalBareJid;

/// An account of the served domain with only legacy relationships.
const CAROL: &str = "carol@example.com";
/// Longest a case waits for a set's first load.
const LOAD: Duration = Duration::from_secs(10);

/// A room address with the trailing dot the `jid` parser keeps: the same
/// room in a spelling that is not canonical.
fn trailing_dot(room: &BareJid) -> BareJid {
    format!("{room}.").parse().expect("dotted room address")
}

fn canonical(room: &BareJid) -> CanonicalBareJid {
    CanonicalBareJid::new(room.clone()).expect("canonical room address")
}

/// An enrolled set of `store`, loaded.
async fn loaded(store: &HostGrantStore) -> EnrolledScopes {
    let scopes = EnrolledScopes::watch(store.clone());
    assert!(scopes.wait_loaded(LOAD).await, "the enrolled set loads");
    scopes
}

/// An enrolled set of `store` that nothing loads: built where no Tokio
/// runtime runs, so no background refresh is started.
fn never_loaded(store: &HostGrantStore) -> EnrolledScopes {
    let store = store.clone();
    std::thread::spawn(move || EnrolledScopes::watch(store))
        .join()
        .expect("enrolled set built outside the runtime")
}

/// A permission actor fenced by `store` that reads enrollment from `scopes`,
/// and an actor without the fence, both on `fixture`'s database.
fn actors(
    fixture: &GrantFixture,
    scopes: &EnrolledScopes,
) -> (ActorRef<PermissionActor>, ActorRef<PermissionActor>) {
    actors_serving(fixture, scopes, &[])
}

/// [`actors`] on a deployment that serves the tenants `tenants` besides its
/// default tenant `example.com`.
fn actors_serving(
    fixture: &GrantFixture,
    scopes: &EnrolledScopes,
    tenants: &[&str],
) -> (ActorRef<PermissionActor>, ActorRef<PermissionActor>) {
    let db = Arc::new(fixture.ingress.db.clone());
    let guarded = PermissionActor::spawn(
        PermissionActor::new_for_tests(Arc::clone(&db))
            .with_tenant_resolver(host_grant_tenant_resolver(tenants))
            .with_host_grant_authority(fixture.store.clone(), scopes.clone()),
    );
    let unguarded = PermissionActor::spawn(PermissionActor::new_for_tests(db));
    (guarded, unguarded)
}

async fn legacy_member(actor: &ActorRef<PermissionActor>, object: &Object) {
    actor
        .ask(WriteTuple {
            tuple: Tuple::new(
                object.clone(),
                Relation::new("member"),
                Subject::user(CAROL),
            ),
        })
        .await
        .expect("legacy relationship");
}

async fn legacy_check(
    actor: &ActorRef<PermissionActor>,
    object: &Object,
) -> Result<bool, SendError<CheckPermission, PermissionError>> {
    actor
        .ask(CheckPermission {
            subject: Subject::user(CAROL),
            permission: Permission::Member,
            object: object.clone(),
        })
        .await
        .map(|response| response.allowed)
}

#[tokio::test]
async fn the_loaded_set_names_every_object_of_an_enrolled_scope_and_nothing_else() {
    let Some(fixture) = GrantFixture::active("hg_set_objects").await else {
        return;
    };
    let scope = &fixture.scope;
    let scopes = loaded(&fixture.store).await;

    assert_eq!(scopes.room(&scope.room), Enrollment::Enrolled);
    assert_eq!(scopes.space(&scope.space_key()), Enrollment::Enrolled);
    // The permission actor's legacy tuples name an object by a tenant's
    // channel id or Space node; it resolves them to these addresses.
    assert_eq!(
        scopes.object(&EnrolledObject::Room(canonical(&scope.room))),
        Enrollment::Enrolled
    );
    assert_eq!(
        scopes.object(&EnrolledObject::Space(scope.space_key())),
        Enrollment::Enrolled
    );
    let set = scopes.snapshot().expect("loaded set");
    assert_eq!(
        set.scope_rooms(scope.lifecycle),
        vec![scope.room.as_str().to_owned()]
    );

    let unmanaged_room = bare("unmanaged@muc.example.com");
    assert_eq!(scopes.room(&unmanaged_room), Enrollment::Unmanaged);
    assert_eq!(
        scopes.space(&ScopeKey::new(scope.service.clone(), "plain").expect("scope key")),
        Enrollment::Unmanaged
    );

    // A managed room is not served under another spelling; an unmanaged
    // room keeps its legacy checks whatever its spelling.
    assert_eq!(
        scopes.room(&trailing_dot(&scope.room)),
        Enrollment::Undecided
    );
    assert_eq!(
        scopes.room(&trailing_dot(&unmanaged_room)),
        Enrollment::Unmanaged
    );
    fixture.close().await;
}

/// Tenant A enrolled a scope whose channel and Space are `general`. The
/// permission actor refuses legacy writes and answers no legacy reads for
/// A's `general` only: tenant B's `general` channel and Space, and a Space
/// userset of B's, are B's own. A tenant the actor cannot resolve is refused.
#[tokio::test]
async fn legacy_refusals_are_decided_in_the_tenant_that_asks() {
    let Some(fixture) = GrantFixture::active("hg_set_actor_tenants").await else {
        return;
    };
    fixture
        .enroll_at(
            "spaces.a.example.com",
            "muc.a.example.com",
            "general",
            "general",
        )
        .await;
    let scopes = loaded(&fixture.store).await;
    let (guarded, _) = actors_serving(&fixture, &scopes, &["a.example.com", "b.example.com"]);
    let a = TenantId::parse("a.example.com").expect("tenant A");
    let b = TenantId::parse("b.example.com").expect("tenant B");
    let nowhere = TenantId::parse("nowhere.example.com").expect("unserved tenant");

    let channel = Object::new(ObjectType::Channel, "general");
    let space = Object::new(ObjectType::Space, "general");
    let unmanaged = Object::new(ObjectType::Channel, "unmanaged-room");
    let userset = Subject::userset(SubjectType::Space, "general", "member");
    let tuples = [
        Tuple::new(
            channel.clone(),
            Relation::new("member"),
            Subject::user(CAROL),
        ),
        Tuple::new(space.clone(), Relation::new("member"), Subject::user(CAROL)),
        Tuple::new(unmanaged.clone(), Relation::new("member"), userset),
    ];
    let write = |tenant: &TenantId, tuple: &Tuple| {
        guarded.ask(ForTenant::new(
            tenant.clone(),
            WriteTuple {
                tuple: tuple.clone(),
            },
        ))
    };
    let check = |tenant: &TenantId, object: &Object| {
        guarded.ask(ForTenant::new(
            tenant.clone(),
            CheckPermission {
                subject: Subject::user(CAROL),
                permission: Permission::Member,
                object: object.clone(),
            },
        ))
    };

    // Under A the objects, and a userset of A's Space, are enrolled.
    for tuple in &tuples {
        assert!(matches!(
            write(&a, tuple).await,
            Err(SendError::HandlerError(
                PermissionError::HostGrantScopeEnrolled
            ))
        ));
    }
    // Under B the same identifiers name B's own channel and Space.
    for tuple in &tuples {
        write(&b, tuple).await.expect("a write in tenant B");
    }
    assert!(!check(&a, &channel).await.expect("A's check").allowed);
    assert!(check(&b, &channel).await.expect("B's check").allowed);
    assert!(!check(&a, &space).await.expect("A's check").allowed);
    assert!(check(&b, &space).await.expect("B's check").allowed);
    // A tenant the deployment does not serve cannot be told.
    assert!(matches!(
        write(&nowhere, &tuples[0]).await,
        Err(SendError::HandlerError(
            PermissionError::HostGrantAuthorityUnavailable
        ))
    ));
    assert!(matches!(
        check(&nowhere, &channel).await,
        Err(SendError::HandlerError(
            PermissionError::HostGrantAuthorityUnavailable
        ))
    ));

    // A bare write reaches the default tenant, where `general` is not
    // enrolled and the fixture's own room is.
    legacy_member(&guarded, &Object::new(ObjectType::Channel, "bare-room")).await;
    assert!(matches!(
        guarded
            .ask(WriteTuple {
                tuple: Tuple::new(
                    Object::new(ObjectType::Channel, fixture.scope.channel_id.as_str()),
                    Relation::new("member"),
                    Subject::user(CAROL),
                ),
            })
            .await,
        Err(SendError::HandlerError(
            PermissionError::HostGrantScopeEnrolled
        ))
    ));
    fixture.close().await;
}

/// An actor with no tenant resolver cannot tell which tenant's room or Space
/// an identifier names, and refuses it rather than guess.
#[tokio::test]
async fn a_fenced_actor_without_a_tenant_resolver_refuses_channels_and_spaces() {
    let Some(fixture) = GrantFixture::active("hg_set_actor_no_resolver").await else {
        return;
    };
    let scopes = loaded(&fixture.store).await;
    let guarded = PermissionActor::spawn(
        PermissionActor::new_for_tests(Arc::new(fixture.ingress.db.clone()))
            .with_host_grant_authority(fixture.store.clone(), scopes),
    );
    for object in [
        Object::new(ObjectType::Channel, "unmanaged-room"),
        Object::new(ObjectType::Space, "unmanaged-space"),
    ] {
        assert!(matches!(
            guarded
                .ask(WriteTuple {
                    tuple: Tuple::new(
                        object.clone(),
                        Relation::new("member"),
                        Subject::user(CAROL)
                    ),
                })
                .await,
            Err(SendError::HandlerError(
                PermissionError::HostGrantAuthorityUnavailable
            ))
        ));
        assert!(matches!(
            legacy_check(&guarded, &object).await,
            Err(SendError::HandlerError(
                PermissionError::HostGrantAuthorityUnavailable
            ))
        ));
    }
    // Objects no scope can enrol need no tenant.
    assert!(
        legacy_check(&guarded, &Object::new(ObjectType::Server, "deployment"))
            .await
            .is_ok()
    );
    fixture.close().await;
}

#[tokio::test]
async fn a_scope_enrolled_after_a_load_is_managed_from_the_next_refresh() {
    let Some(fixture) = GrantFixture::active("hg_set_refresh").await else {
        return;
    };
    // Refreshed only by the case itself, so that no background refresh
    // lands between the enrollment and the reads before the refresh.
    let scopes = never_loaded(&fixture.store);
    scopes.refresh().await.expect("first load");
    let (guarded, unguarded) = actors(&fixture, &scopes);

    let another = fixture.enroll_another().await;
    let channel = Object::new(ObjectType::Channel, another.channel_id.as_str());
    legacy_member(&unguarded, &channel).await;

    // Until the set is refreshed, the replica does not know the scope: its
    // room keeps the legacy answers. Enrollment waits one refresh interval
    // before the scope is relied on for that reason.
    assert_eq!(scopes.room(&another.room), Enrollment::Unmanaged);
    assert_eq!(legacy_check(&guarded, &channel).await.ok(), Some(true));

    scopes.refresh().await.expect("refresh");
    assert_eq!(scopes.room(&another.room), Enrollment::Enrolled);
    assert_eq!(scopes.space(&another.space_key()), Enrollment::Enrolled);
    assert_eq!(legacy_check(&guarded, &channel).await.ok(), Some(false));
    fixture.close().await;
}

#[tokio::test]
async fn the_set_ages_while_refreshes_fail_and_a_reload_resets_it() {
    let Some(fixture) = GrantFixture::active("hg_set_age").await else {
        return;
    };
    let scopes = loaded(&fixture.store).await;
    scopes.refresh().await.expect("refresh");
    let age = scopes.age().expect("a loaded set has an age");
    assert!(age < LOAD, "a set loaded just now is {age:?} old");
    assert!(
        !scopes.older_than(ENROLLED_SET_STALE_AFTER),
        "a set loaded just now is past the warning bound"
    );

    // The lifecycle ledger cannot be read: the refresh fails, the set
    // keeps aging from its last load and is past any bound it has crossed.
    fixture
        .ingress
        .execute(
            "ALTER TABLE host_grant_scope_lifecycles RENAME TO host_grant_scope_lifecycles_hidden",
            (),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(scopes.refresh().await.is_err());
    assert!(scopes.age().expect("age") >= Duration::from_millis(50));
    assert!(scopes.older_than(Duration::from_millis(10)));
    assert!(
        !scopes.older_than(ENROLLED_SET_STALE_AFTER),
        "the warning bound is not yet reached"
    );

    // A successful reload makes the set fresh again.
    fixture
        .ingress
        .execute(
            "ALTER TABLE host_grant_scope_lifecycles_hidden RENAME TO host_grant_scope_lifecycles",
            (),
        )
        .await;
    scopes.refresh().await.expect("refresh");
    assert!(!scopes.older_than(Duration::from_millis(10)));
    fixture.close().await;
}
