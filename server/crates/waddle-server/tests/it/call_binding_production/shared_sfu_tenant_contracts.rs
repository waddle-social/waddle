//! ADR-0023: defensive ownership contracts on one shared provider.
//!
//! Use separately provisioned tenants and authorized fixture participants.
//! Verify signed grants, independent registry entries and durable ownership.
use std::sync::Arc;
use std::time::Duration;

use waddle_server::audit_trail::{AuditTrailStore, CallAuditEvent};
use waddle_server::call_binding::CallBindingStore;
use waddle_server::call_binding_runtime::CallBindingManager;
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    livekit_application_router, publish_authorized_call_participant,
    websocket_state_with_durable_calls_across_tenants, WebSocketState,
};
use waddle_sfu::{
    CallBindingId, CallId, Identity, MediaCapabilities, ParticipantAttributes, SessionBinding,
    SfuReconciler, SfuService,
};
use waddle_xmpp_core::OccupancySessionGeneration;

use super::{deliver_audit_webhook, manifest, provider, SECRET};

fn room_teardown(call: CallId, binding_id: CallBindingId) -> waddle_sfu::CallTeardownIntentLite {
    waddle_sfu::CallTeardownIntentLite {
        call_id: call,
        binding_id: Some(binding_id),
        target: waddle_sfu::TeardownTargetLite::Room,
        generation: None,
        occupant_session: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: None,
        session: None,
    }
}

async fn teardown_rows(db: &Database) -> Vec<(String, String)> {
    let connection = db.guard().await.expect("database");
    let mut rows = connection
        .query("SELECT call_id, binding_id FROM call_teardown_outbox", ())
        .await
        .expect("outbox query");
    let mut result = Vec::new();
    while let Some(row) = rows.next().await.expect("query result") {
        result.push((
            row.get(0).expect("call ID"),
            row.get(1).expect("binding ID"),
        ));
    }
    result
}

async fn fail_teardown_insert(db: &Database) {
    db.guard()
        .await
        .expect("database")
        .execute_batch("CREATE TRIGGER fail_teardown_write BEFORE INSERT ON call_teardown_outbox BEGIN SELECT RAISE(ABORT, 'fixture temporary write failure'); END;")
        .await
        .expect("inject owning outbox write failure");
}

async fn restore_teardown_insert(db: &Database) {
    db.guard()
        .await
        .expect("database")
        .execute("DROP TRIGGER fail_teardown_write", ())
        .await
        .expect("restore owning outbox writes");
}

#[tokio::test]
async fn second_tenant_teardown_is_stored_only_in_its_database() {
    use waddle_server::test_support::enqueue_call_teardown;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("meeting@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    enqueue_call_teardown(&state, room_teardown(call.clone(), binding.id).into())
        .await
        .expect("producer persisted");
    assert!(teardown_rows(&default_db).await.is_empty());
    assert_eq!(
        teardown_rows(&owner_db).await,
        vec![(call.to_string(), binding.id.as_uuid().to_string())]
    );
}

#[tokio::test]
async fn second_tenant_teardown_retries_in_its_original_database_after_write_failure() {
    use waddle_server::test_support::enqueue_call_teardown;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("retry@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    fail_teardown_insert(&owner_db).await;

    assert!(
        enqueue_call_teardown(&state, room_teardown(call.clone(), binding.id).into())
            .await
            .is_err()
    );
    assert!(teardown_rows(&owner_db).await.is_empty());
    assert!(teardown_rows(&default_db).await.is_empty());
    restore_teardown_insert(&owner_db).await;

    let expected = vec![(call.to_string(), binding.id.as_uuid().to_string())];
    tokio::time::timeout(Duration::from_secs(15), async {
        // No second submission: the captured owning-tenant supervisor must
        // persist the work that the original producer handed off.
        while teardown_rows(&owner_db).await != expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owning-tenant retry commits");
    assert!(teardown_rows(&default_db).await.is_empty());
}

#[tokio::test]
async fn shared_sfu_failure_sink_waits_for_second_tenant_commit() {
    use waddle_server::test_support::call_teardown_failure_sink;
    use waddle_sfu::TeardownPersistenceOutcome;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("provider-retry@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    let sink = call_teardown_failure_sink(&state);
    fail_teardown_insert(&owner_db).await;

    let mut receipt = sink(room_teardown(call.clone(), binding.id));
    // The production failure sink must not acknowledge an in-memory handoff
    // or fall back to the deployment outbox while the real owner is blocked.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut receipt)
            .await
            .is_err()
    );
    assert!(teardown_rows(&owner_db).await.is_empty());
    assert!(teardown_rows(&default_db).await.is_empty());
    restore_teardown_insert(&owner_db).await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), receipt)
            .await
            .expect("owning-tenant sink commits"),
        TeardownPersistenceOutcome::Persisted
    );
    assert_eq!(
        teardown_rows(&owner_db).await,
        vec![(call.to_string(), binding.id.as_uuid().to_string())]
    );
    assert!(teardown_rows(&default_db).await.is_empty());
}

/// Both tenants use the same provider, but the authorized room names and
/// durable bindings remain distinct for direct and group calls.
#[tokio::test]
async fn shared_provider_mints_independent_room_scoped_tokens_for_each_tenant() {
    let (_state, _, _, manager) = two_tenants().await;
    for (room, user) in [
        ("meeting@muc.example.com", "alice@example.com/web"),
        ("meeting@muc.other.example", "bob@other.example/web"),
        ("alice@example.com::direct", "alice@example.com/web"),
        ("bob@other.example::direct", "bob@other.example/web"),
    ] {
        let call = CallId::try_new(room).expect("call");
        let identity = Identity::from_jid(user.parse().expect("identity"));
        let binding = manager.admit(&call, true).await.expect("admit");
        let first = manager
            .router()
            .issue_join_token(&call, &identity, MediaCapabilities::direct_call_peer())
            .expect("room-scoped token");
        let refreshed = manager
            .router()
            .issue_join_token_with_ttl(
                &call,
                &identity,
                MediaCapabilities::direct_call_peer(),
                Some(chrono::Duration::seconds(30)),
            )
            .expect("refreshed room-scoped token");
        assert_ne!(first.jti, refreshed.jti);
        for token in [first, refreshed] {
            let attributes = assert_signed_room_grant(&token, &call, &identity, binding.id);
            assert!(attributes.media_generation.is_none());
        }
        assert_eq!(manager.router().call_binding_id(&call), Some(binding.id));
    }
}

fn assert_signed_room_grant(
    token: &waddle_sfu::JoinToken,
    call: &CallId,
    identity: &Identity,
    binding: CallBindingId,
) -> ParticipantAttributes {
    #[derive(serde::Deserialize)]
    struct Claims {
        video: waddle_sfu::VideoGrant,
        attributes: ParticipantAttributes,
    }
    assert_eq!(&token.room, call);
    assert_eq!(&token.identity, identity);
    let claims = jsonwebtoken::decode::<Claims>(
        token.jwt.as_str(),
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    )
    .expect("verify signed token")
    .claims;
    assert!(claims.video.room_join);
    assert_eq!(claims.video.room, call.as_str());
    assert_eq!(claims.attributes.binding_id, Some(binding));
    claims.attributes
}

async fn two_tenants() -> (
    Arc<WebSocketState>,
    Database,
    Database,
    Arc<CallBindingManager>,
) {
    let default_db = Database::in_memory("shared-sfu-default")
        .await
        .expect("default DB");
    let other_db = Database::in_memory("shared-sfu-other")
        .await
        .expect("other DB");
    let other: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": "other.example",
        "admins": [],
        "hostnames": ["other.example"],
        "calls": {"enabled": true}
    }))
    .expect("other manifest");
    let (descriptor, provider, _) = provider();
    let (state, default_db, manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        provider,
        &manifest(true),
        None,
        default_db,
        Duration::from_secs(60),
        &[(other, other_db.clone())],
    )
    .await;
    (state, default_db, other_db, manager)
}

#[test]
fn configured_ownership_is_disjoint_for_group_and_direct_calls() {
    use waddle_sfu::CallTenantScope;
    let scopes = [
        CallTenantScope::new(
            "example.com".parse().expect("domain"),
            Some("muc.example.com".parse().expect("MUC domain")),
        ),
        CallTenantScope::new(
            "other.example".parse().expect("domain"),
            Some("muc.other.example".parse().expect("MUC domain")),
        ),
    ];
    for (room, expected) in [
        ("meeting@muc.example.com", [true, false]),
        ("meeting@muc.other.example", [false, true]),
        ("alice@example.com::direct", [true, false]),
        ("bob@other.example::direct", [false, true]),
    ] {
        let call = CallId::try_new(room).expect("call name");
        assert_eq!(
            scopes.each_ref().map(|scope| scope.owns_call(&call)),
            expected
        );
    }
}

#[tokio::test]
async fn authorized_reconnect_keeps_the_original_owner_and_independent_sessions() {
    let (state, default_db, other_db, manager) = two_tenants().await;
    let calls = [
        CallId::try_new("meeting@muc.example.com").expect("call"),
        CallId::try_new("meeting@muc.other.example").expect("call"),
    ];
    let identities = [
        Identity::from_jid("alice@example.com/web".parse().expect("identity")),
        Identity::from_jid("bob@other.example/web".parse().expect("identity")),
    ];
    let sessions = [
        SessionBinding::try_new("initial").expect("session"),
        SessionBinding::try_new("initial").expect("session"),
    ];
    let generations = [
        OccupancySessionGeneration::mint(),
        OccupancySessionGeneration::mint(),
    ];
    let mut bindings = Vec::new();
    for i in 0..calls.len() {
        let binding =
            publish_authorized_call_participant(&state, &calls[i], &identities[i], generations[i])
                .await;
        let expected = manager
            .router()
            .participant_registration_expectation(&calls[i], &identities[i])
            .expect("registration expectation");
        let token = manager
            .router()
            .issue_join_token_with_session(
                &calls[i],
                &identities[i],
                MediaCapabilities::direct_call_peer(),
                &sessions[i],
                generations[i],
                expected,
            )
            .expect("issue")
            .expect("publish");
        let attributes = assert_signed_room_grant(&token, &calls[i], &identities[i], binding.id);
        assert_eq!(attributes.media_generation, Some(generations[i]));
        bindings.push(binding);
    }
    let reconnect = SessionBinding::try_new("reconnected").expect("session");
    let expected = manager
        .router()
        .participant_registration_expectation(&calls[0], &identities[0])
        .expect("registration expectation");
    let token = manager
        .router()
        .issue_join_token_with_session(
            &calls[0],
            &identities[0],
            MediaCapabilities::direct_call_peer(),
            &reconnect,
            generations[0],
            expected,
        )
        .expect("reconnect")
        .expect("publish");
    let attributes = assert_signed_room_grant(&token, &calls[0], &identities[0], bindings[0].id);
    assert_eq!(attributes.media_generation, Some(generations[0]));
    assert_eq!(
        manager
            .router()
            .participant_session_binding(&calls[0], &identities[0]),
        Some(reconnect)
    );
    assert_eq!(
        manager
            .router()
            .participant_session_binding(&calls[1], &identities[1]),
        Some(sessions[1].clone())
    );
    for (i, db) in [&default_db, &other_db].into_iter().enumerate() {
        let persisted = CallBindingStore::new(db.clone())
            .active_bindings()
            .await
            .expect("bindings");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, bindings[i].id);
        assert_eq!(persisted[0].call_id, calls[i]);
        assert_eq!(
            manager
                .router()
                .participant_occupant_session(&calls[i], &identities[i]),
            Some(generations[i])
        );
    }
}

#[tokio::test]
async fn verified_observations_and_reconciliation_preserve_each_owning_database() {
    let (state, default_db, other_db, manager) = two_tenants().await;
    state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&state));
    let fixtures = [
        (
            "alice@example.com::direct",
            "alice@example.com/web",
            "RM_alpha",
            "PA_alpha",
            "EV_alpha",
        ),
        (
            "bob@other.example::direct",
            "bob@other.example/web",
            "RM_beta",
            "PA_beta",
            "EV_beta",
        ),
    ];
    let mut bindings = Vec::new();
    for (room, participant, room_sid, participant_sid, event_id) in fixtures {
        let call = CallId::try_new(room).expect("call");
        let identity = Identity::from_jid(participant.parse().expect("identity"));
        let binding = publish_authorized_call_participant(
            &state,
            &call,
            &identity,
            OccupancySessionGeneration::mint(),
        )
        .await;
        manager.router().register_call_participant(&call, &identity);
        assert_eq!(
            deliver_audit_webhook(
                &app,
                serde_json::json!({
                    "event": "participant_joined",
                    "id": event_id,
                    "createdAt": chrono::Utc::now().timestamp().to_string(),
                    "room": {"name": room, "sid": room_sid},
                    "participant": {"identity": participant, "sid": participant_sid,
                        "attributes": {"waddle.call_binding_id": binding.id.to_string()}}
                })
            )
            .await,
            axum::http::StatusCode::OK,
        );
        bindings.push(binding);
    }
    manager
        .refresh()
        .await
        .expect("refresh durable owner projections");
    let summary = manager
        .router()
        .reconcile_active_calls(chrono::Duration::hours(1))
        .await;
    assert_eq!(summary.rooms_examined, 2);
    assert!(summary.swept.is_empty());
    for (i, db) in [&default_db, &other_db].into_iter().enumerate() {
        let own = &bindings[i];
        let records = AuditTrailStore::new(db.clone())
            .read_call_lifecycle(100)
            .await
            .expect("audit");
        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| record.binding_id() == Some(own.id) && record.call_id() == &own.call_id));
        assert!(records
            .iter()
            .any(|record| matches!(record.event(), CallAuditEvent::ParticipantJoined { .. })));
        let persisted = CallBindingStore::new(db.clone())
            .active_bindings()
            .await
            .expect("bindings");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, own.id);
        assert!(persisted[0].observed_room_sid.is_some());
    }
}
