//! Durable provider selection and call incarnation boundaries (#3302).
use waddle_server::call_binding::{
    BindingEndReason, CallBindingError, CallBindingStore, ProviderDescriptor, ProviderState,
};
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantSfuSpec;
use waddle_sfu::{ApiKey, CallId, WebsocketUrl};
use waddle_tenancy::tenant_db::{build_template, TenantDb, TenantDbOptions};
use waddle_tenancy::tenant_schema::{TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION};

fn shared(endpoint: &str) -> ProviderDescriptor {
    ProviderDescriptor::shared(
        WebsocketUrl::try_new(endpoint.parse().expect("URL")).expect("WebSocket URL"),
        &ApiKey::new("shared-key"),
    )
    .expect("shared provider descriptor")
}

fn dedicated(endpoint: &str, credential_file: &str) -> ProviderDescriptor {
    ProviderDescriptor::dedicated(&TenantSfuSpec {
        ws_url: endpoint.to_owned(),
        api_key: "dedicated-key".to_owned(),
        api_secret_file: credential_file.to_owned(),
        webhook_api_key: Some("hook-tenant-test".to_owned()),
        webhook_secret_file: None,
        turn_host: "turn.example".to_owned(),
        turn_tls_port: Some(443),
        turn_udp_port: Some(3478),
        turn_shared_secret_file: "turn-secret-file".to_owned(),
        token_ttl_seconds: None,
        turn_ttl_seconds: None,
    })
    .expect("dedicated provider descriptor")
}

fn with_lifetimes(
    descriptor: ProviderDescriptor,
    token_ttl_seconds: u32,
    turn_ttl_seconds: u32,
) -> ProviderDescriptor {
    let mut spec = descriptor.dedicated_spec().expect("dedicated").clone();
    spec.token_ttl_seconds = Some(token_ttl_seconds);
    spec.turn_ttl_seconds = Some(turn_ttl_seconds);
    ProviderDescriptor::dedicated(&spec).expect("valid lifetimes")
}

fn call(name: &str) -> CallId {
    CallId::try_new(name).expect("call")
}

#[tokio::test]
async fn replacement_and_disable_preserve_incumbent_calls_until_the_deadline() {
    let db = Database::in_memory("bindings").await.expect("db");
    let store = CallBindingStore::new(db.clone());
    let a = shared("wss://old.example");
    let b = dedicated("wss://replacement.example", "replacement-secret-file");
    let room_a = call("a@muc.example");
    let room_b = call("b@muc.example");
    let room_new = call("fresh@muc.example");

    let (provider_a, first) = {
        let a = a.clone();
        let room_a = room_a.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let provider_a = CallBindingStore::select_provider(tx, Some(&a), 10, 50)
                .expect("select shared")
                .expect("provider");
            let first = CallBindingStore::bind(tx, &room_a, 11).expect("call A");
            assert_eq!(first.provider_id, provider_a.id);
            (provider_a, first)
        })
        .await
    };

    let (provider_b, first, second) = {
        let b = b.clone();
        let provider_a = provider_a.clone();
        let room_a = room_a.clone();
        let room_b = room_b.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let provider_b = CallBindingStore::select_provider(tx, Some(&b), 20, 50)
                .expect("replace")
                .expect("provider");
            assert_ne!(provider_a.id, provider_b.id);
            let refreshed = CallBindingStore::bind(tx, &room_a, 21).expect("incumbent");
            assert_eq!(refreshed.id, first.id);
            assert_eq!(refreshed.provider_id, first.provider_id);
            assert_eq!(refreshed.last_admitted_at_ms, 21);
            let first = refreshed;
            let second = CallBindingStore::bind(tx, &room_b, 21).expect("new call");
            assert_eq!(second.provider_id, provider_b.id);
            (provider_b, first, second)
        })
        .await
    };
    assert_eq!(
        store.active_binding(&room_a).await.expect("lookup"),
        Some(first.clone())
    );
    assert_eq!(
        store
            .provider(provider_a.id)
            .await
            .expect("provider")
            .expect("exists")
            .state,
        ProviderState::Draining { deadline_ms: 50 }
    );
    assert!(store.due_bindings(49).await.expect("due").is_empty());
    assert_eq!(
        store.due_bindings(50).await.expect("due"),
        vec![first.clone()]
    );

    {
        let room_b = room_b.clone();
        let room_new = room_new.clone();
        let second = second.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            assert!(CallBindingStore::select_provider(tx, None, 30, 60)
                .expect("disable")
                .is_none());
            assert!(CallBindingStore::bind(tx, &room_new, 31).is_err());
            assert_eq!(
                CallBindingStore::bind(tx, &room_b, 31)
                    .expect("incumbent")
                    .id,
                second.id
            );
            // Repeated disable must not extend the first deadline.
            CallBindingStore::select_provider(tx, None, 40, 90).expect("disable again");
        })
        .await;
    }
    assert_eq!(
        store
            .provider(provider_a.id)
            .await
            .expect("provider")
            .expect("exists")
            .state,
        ProviderState::Draining { deadline_ms: 50 }
    );
    assert_eq!(
        store
            .provider(provider_b.id)
            .await
            .expect("provider")
            .expect("exists")
            .state,
        ProviderState::Draining { deadline_ms: 60 }
    );
    assert_eq!(store.due_bindings(60).await.expect("due").len(), 2);
    {
        let first = first.clone();
        let room_a = room_a.clone();
        let room_b = room_b.clone();
        waddle_server::test_support::rollback_in(&db, move |tx| {
            assert_eq!(
                CallBindingStore::bind(tx, &room_a, 49)
                    .expect("before deadline")
                    .id,
                first.id
            );
            assert!(matches!(
                CallBindingStore::bind(tx, &room_a, 50),
                Err(CallBindingError::DrainDeadlineReached)
            ));
            assert!(matches!(
                CallBindingStore::bind(tx, &room_b, 60),
                Err(CallBindingError::DrainDeadlineReached)
            ));
        })
        .await;
    }
    assert_eq!(
        store
            .active_binding(&room_a)
            .await
            .expect("teardown still sees binding"),
        Some(first)
    );
}

#[tokio::test]
async fn credentials_can_rotate_and_original_binding_recovers_after_database_reopen() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("tenant.db");
    build_template(&path, TENANT_BASELINE_SQL, TENANT_SCHEMA_VERSION)
        .await
        .expect("baseline");
    let opts = TenantDbOptions::default().with_expected_schema_version(TENANT_SCHEMA_VERSION);
    let db = Database::from_tenant_db(
        "restart",
        TenantDb::open(&path, opts.clone()).await.expect("open"),
    );
    let descriptor = with_lifetimes(dedicated("wss://original.example", "old-file"), 120, 7200);
    let rotated = with_lifetimes(
        dedicated("wss://original.example/", "rotated-file"),
        240,
        1800,
    );
    let replacement = with_lifetimes(
        dedicated("wss://replacement.example", "replacement-file"),
        3600,
        86400,
    );
    let room = call("a@muc.example");
    let (original, binding, next) = {
        let descriptor = descriptor.clone();
        let replacement = replacement.clone();
        let room = room.clone();
        let rotated = rotated.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let original = CallBindingStore::select_provider(tx, Some(&descriptor), 10, 45)
                .expect("select")
                .expect("provider");
            let binding = CallBindingStore::bind(tx, &room, 11).expect("bind");
            let rotated_provider = CallBindingStore::select_provider(tx, Some(&rotated), 12, 45)
                .expect("rotate")
                .expect("provider");
            assert_eq!(rotated_provider.id, original.id);
            assert_eq!(rotated_provider.state, ProviderState::Accepting);
            let refreshed = CallBindingStore::bind(tx, &room, 13).expect("bind");
            assert_eq!(refreshed.id, binding.id);
            assert_eq!(refreshed.provider_id, binding.provider_id);
            let binding = refreshed;
            let next = CallBindingStore::select_provider(tx, Some(&replacement), 20, 45)
                .expect("replace")
                .expect("provider");
            (original, binding, next)
        })
        .await
    };
    db.close().await.expect("close");
    drop(db);

    let reopened = Database::from_tenant_db(
        "restart",
        TenantDb::open(&path, opts).await.expect("reopen"),
    );
    let store = CallBindingStore::new(reopened);
    assert_eq!(
        store.active_binding(&room).await.expect("binding"),
        Some(binding.clone())
    );
    assert_eq!(
        store.binding(binding.id).await.expect("binding by id"),
        Some(binding)
    );
    let recovered = store
        .provider(original.id)
        .await
        .expect("provider")
        .expect("record");
    assert_eq!(recovered.state, ProviderState::Draining { deadline_ms: 45 });
    assert_eq!(
        recovered
            .descriptor
            .dedicated_spec()
            .expect("dedicated")
            .api_secret_file,
        "rotated-file"
    );
    let active = store
        .provider(next.id)
        .await
        .expect("provider")
        .expect("record");
    assert_eq!(recovered.descriptor, rotated);
    assert_eq!(active.state, ProviderState::Accepting);
    assert_eq!(active.descriptor, replacement);
    assert_eq!(store.providers().await.expect("providers").len(), 2);
}

#[tokio::test]
async fn removing_lifetimes_on_a_dedicated_sfu_restores_defaults_without_rebinding() {
    let db = Database::in_memory("provider-lifetimes").await.expect("db");
    let store = CallBindingStore::new(db.clone());
    let defaults = dedicated("wss://sfu.example", "secret-file");
    let configured = with_lifetimes(defaults.clone(), 240, 1800);
    let room = call("room@muc.example");
    let (provider, binding) = {
        let configured = configured.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let provider = CallBindingStore::select_provider(tx, Some(&configured), 10, 50)
                .expect("select")
                .expect("provider");
            let binding = CallBindingStore::bind(tx, &room, 11).expect("bind");
            (provider, binding)
        })
        .await
    };
    assert_eq!(
        store
            .provider(provider.id)
            .await
            .expect("provider")
            .expect("record")
            .descriptor,
        configured
    );
    {
        let defaults = defaults.clone();
        let provider_id = provider.id;
        waddle_server::test_support::commit_in(&db, move |tx| {
            let updated = CallBindingStore::select_provider(tx, Some(&defaults), 12, 50)
                .expect("update")
                .expect("provider");
            assert_eq!(updated.id, provider_id);
        })
        .await;
    }
    assert_eq!(
        store
            .provider(provider.id)
            .await
            .expect("provider")
            .expect("record")
            .descriptor,
        defaults
    );
    assert_eq!(
        store.active_binding(&room).await.expect("binding"),
        Some(binding)
    );
}

#[tokio::test]
async fn rollback_and_incarnation_compare_and_set_prevent_stale_end() {
    let db = Database::in_memory("incarnations").await.expect("db");
    let store = CallBindingStore::new(db.clone());
    let other_db = Database::in_memory("another-tenant").await.expect("db");
    let other = CallBindingStore::new(other_db);
    let room = call("a@muc.example");
    let a = shared("wss://first.example");
    let b = shared("wss://second.example");

    let (first_provider, first) = {
        let a = a.clone();
        let room = room.clone();
        waddle_server::test_support::rollback_in(&db, move |tx| {
            let first_provider = CallBindingStore::select_provider(tx, Some(&a), 10, 20)
                .expect("select")
                .expect("provider");
            let first = CallBindingStore::bind(tx, &room, 11).expect("bind");
            (first_provider, first)
        })
        .await
    };
    assert!(store.binding(first.id).await.expect("lookup").is_none());
    assert!(store
        .provider(first_provider.id)
        .await
        .expect("provider")
        .is_none());

    let (first_provider, first, second) = {
        let a = a.clone();
        let b = b.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let first_provider = CallBindingStore::select_provider(tx, Some(&a), 10, 20)
                .expect("select")
                .expect("provider");
            let first = CallBindingStore::bind(tx, &room, 11).expect("bind");
            let second_provider = CallBindingStore::select_provider(tx, Some(&b), 12, 20)
                .expect("select")
                .expect("provider");
            assert!(!CallBindingStore::retire_provider(tx, first_provider.id).expect("retire"));
            assert!(
                CallBindingStore::end(tx, first.id, 20, BindingEndReason::SfuDrained).expect("end")
            );
            let second = CallBindingStore::bind(tx, &room, 21).expect("bind again");
            assert_ne!(second.id, first.id);
            assert_eq!(second.provider_id, second_provider.id);
            assert!(
                !CallBindingStore::end(tx, first.id, 22, BindingEndReason::Completed)
                    .expect("stale end")
            );
            assert!(CallBindingStore::retire_provider(tx, first_provider.id).expect("retire"));
            (first_provider, first, second)
        })
        .await
    };
    assert_eq!(
        store.active_bindings().await.expect("bindings"),
        vec![second]
    );
    assert_eq!(
        store
            .binding(first.id)
            .await
            .expect("old binding")
            .expect("exists")
            .end
            .expect("ended")
            .reason,
        BindingEndReason::SfuDrained
    );
    assert_eq!(
        store
            .provider(first_provider.id)
            .await
            .expect("provider")
            .expect("exists")
            .state,
        ProviderState::Retired
    );
    assert!(other
        .active_bindings()
        .await
        .expect("other tenant")
        .is_empty());
    assert!(other
        .provider(first_provider.id)
        .await
        .expect("other tenant")
        .is_none());
}

#[test]
fn descriptors_reject_embedded_credentials_and_escaping_secret_refs() {
    for raw in [
        "wss://user:password@host.example/",
        "wss://host.example/?secret=x",
        "wss://host.example/#token",
    ] {
        let endpoint = WebsocketUrl::try_new(raw.parse().expect("URL")).expect("WebSocket URL");
        assert!(ProviderDescriptor::shared(endpoint, &ApiKey::new("public-key")).is_err());
    }
    let descriptor = dedicated("wss://provider.example", "credential-file");
    let mut spec = descriptor.dedicated_spec().expect("dedicated").clone();
    spec.api_secret_file = "../other-tenant/secret".to_owned();
    assert!(ProviderDescriptor::dedicated(&spec).is_err());
}

#[tokio::test]
async fn a_provider_cannot_change_kind_at_the_same_endpoint() {
    let db = Database::in_memory("provider-kind-conflict")
        .await
        .expect("db");
    let store = CallBindingStore::new(db.clone());
    let shared_sfu = shared("wss://provider.example");
    let dedicated_sfu = dedicated("wss://provider.example/", "dedicated-file");
    let room = call("room@muc.example");
    let (first, binding) = {
        let dedicated_sfu = dedicated_sfu.clone();
        let room = room.clone();
        let shared_sfu = shared_sfu.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let first = CallBindingStore::select_provider(tx, Some(&shared_sfu), 10, 40)
                .expect("select")
                .expect("provider");
            let binding = CallBindingStore::bind(tx, &room, 11).expect("bind");
            assert!(matches!(
                CallBindingStore::select_provider(tx, Some(&dedicated_sfu), 12, 45),
                Err(CallBindingError::ProviderKindConflict)
            ));
            (first, binding)
        })
        .await
    };
    assert_eq!(store.providers().await.expect("providers"), vec![first]);
    assert_eq!(
        store.active_binding(&room).await.expect("binding"),
        Some(binding)
    );
}

#[tokio::test]
async fn due_drain_request_is_atomic_and_survives_provider_reactivation() {
    let db = Database::in_memory("drain-fence").await.expect("db");
    let store = CallBindingStore::new(db.clone());
    let a = shared("wss://old.example");
    let b = shared("wss://replacement.example");
    let room = call("room@muc.example");
    let (first_provider, binding) = {
        let a = a.clone();
        let b = b.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            let first_provider = CallBindingStore::select_provider(tx, Some(&a), 10, 50)
                .expect("select")
                .expect("provider");
            let binding = CallBindingStore::bind(tx, &room, 11).expect("bind");
            CallBindingStore::select_provider(tx, Some(&b), 20, 50).expect("replace");
            assert!(!CallBindingStore::begin_due_drain(tx, binding.id, 49).expect("not due"));
            // A provider reactivated before the due CAS cannot be drained by a
            // delayed observation of its prior deadline.
            CallBindingStore::select_provider(tx, Some(&a), 49, 80).expect("reactivate");
            assert!(!CallBindingStore::begin_due_drain(tx, binding.id, 50).expect("not draining"));
            assert_eq!(
                CallBindingStore::bind(tx, &room, 50).expect("admission").id,
                binding.id
            );
            CallBindingStore::select_provider(tx, Some(&b), 51, 60).expect("replace again");
            (first_provider, binding)
        })
        .await
    };

    {
        let binding = binding.clone();
        waddle_server::test_support::rollback_in(&db, move |tx| {
            assert!(CallBindingStore::begin_due_drain(tx, binding.id, 60).expect("mark"));
        })
        .await;
    }
    assert!(store
        .binding(binding.id)
        .await
        .expect("lookup")
        .expect("binding")
        .termination_requested_at_ms
        .is_none());

    {
        let a = a.clone();
        let binding = binding.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
    assert!(CallBindingStore::begin_due_drain(tx, binding.id, 60)
        .expect("mark"));
    assert!(!CallBindingStore::begin_due_drain(tx, binding.id, 61)
        .expect("already marked"));
    CallBindingStore::select_provider(tx, Some(&a), 62, 90)
        .expect("reactivate after mark");
    assert!(matches!(
        CallBindingStore::bind(tx, &room, 63),
        Err(CallBindingError::TerminationInProgress)
    ));
    // Ordinary completion (including a provider webhook racing the drain
    // RPC) does not free this room for another incarnation.
    assert!(
        !CallBindingStore::end(tx, binding.id, 63, BindingEndReason::Completed)
            .expect("ordinary end")
    );
        })
        .await;
    }
    let pending = store
        .active_binding(&room)
        .await
        .expect("active")
        .expect("still reserved");
    assert_eq!(pending.termination_requested_at_ms, Some(60));
    assert_eq!(pending.provider_id, first_provider.id);
    assert_eq!(
        store
            .due_bindings(63)
            .await
            .expect("retry despite reactivation"),
        vec![pending]
    );

    let next = {
        let binding = binding.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
            assert!(
                CallBindingStore::end_drained(tx, binding.id, 64).expect("confirmed forced end")
            );
            assert!(!CallBindingStore::end_drained(tx, binding.id, 65).expect("duplicate"));
            let next = CallBindingStore::bind(tx, &room, 66).expect("reuse name");
            assert_ne!(binding.id, next.id);
            assert!(!CallBindingStore::begin_due_drain(tx, binding.id, 67).expect("stale ID"));
            assert!(!CallBindingStore::end_drained(tx, binding.id, 67).expect("stale completion"));
            next
        })
        .await
    };
    assert_eq!(
        store.active_binding(&room).await.expect("active"),
        Some(next)
    );
    let ended = store
        .binding(binding.id)
        .await
        .expect("ended")
        .expect("record");
    assert_eq!(
        ended.end.expect("terminal").reason,
        BindingEndReason::SfuDrained
    );
}

#[tokio::test]
async fn pending_terminal_actor_cleanup_fences_only_fresh_binding_creation() {
    let db = Database::in_memory("terminal-actor-cleanup")
        .await
        .expect("db");
    let room = call("room@muc.example");
    let provider = shared("wss://provider.example");
    {
        let provider = provider.clone();
        let room = room.clone();
        waddle_server::test_support::commit_in(&db, move |tx| {
    CallBindingStore::select_provider(tx, Some(&provider), 10, 50)
        .expect("select provider");
    let first = CallBindingStore::bind(tx, &room, 11)
        .expect("bind");
    tx.execute(
        "INSERT INTO call_teardown_outbox (intent_id,call_id,room_jid,room_sid,binding_id,action,status,created_at_ms,updated_at_ms) VALUES ('terminal-sweep',?,?, 'room-sid',?,'muji_room_sweep','queued',12,12)",
        waddle_server::db_params![room.as_str(), room.as_str(), first.id.to_string()],
    ).expect("queued exact sweep");
    assert_eq!(
        CallBindingStore::bind(tx, &room, 13)
            .expect("incumbent")
            .id,
        first.id
    );
    assert!(
        CallBindingStore::end(tx, first.id, 14, BindingEndReason::Completed)
            .expect("end")
    );
    assert!(matches!(
        CallBindingStore::bind(tx, &room, 15),
        Err(CallBindingError::TerminalCleanupPending)
    ));
    tx.execute(
        "UPDATE call_teardown_outbox SET status='in-progress' WHERE intent_id='terminal-sweep'",
        (),
    )
    .expect("claimed cleanup");
    assert!(matches!(
        CallBindingStore::bind(tx, &room, 16),
        Err(CallBindingError::TerminalCleanupPending)
    ));
    tx.execute(
        "UPDATE call_teardown_outbox SET status='done' WHERE intent_id='terminal-sweep'",
        (),
    )
    .expect("finished cleanup");
    let next = CallBindingStore::bind(tx, &room, 17)
        .expect("name may be reused");
    assert_ne!(next.id, first.id);
    tx.execute(
        "UPDATE call_teardown_outbox SET status='queued' WHERE intent_id='terminal-sweep'",
        (),
    )
    .expect("requeued old cleanup");
    assert_eq!(
        CallBindingStore::bind(tx, &room, 18)
            .expect("active successor still joins")
            .id,
        next.id
    );
        })
        .await;
    }
}

#[tokio::test]
async fn provider_drain_and_binding_end_clamp_backwards_clock_steps() {
    let db = Database::in_memory("binding-clock-skew").await.expect("db");
    let store = CallBindingStore::new(db.clone());
    let (provider, binding) = {
        waddle_server::test_support::commit_in(&db, move |tx| {
    let provider =
        CallBindingStore::select_provider(tx, Some(&shared("wss://old.example")), 100, 200)
            .expect("select")
            .expect("provider");
    let room = call("room@muc.example");
    let binding = CallBindingStore::bind(tx, &room, 105)
        .expect("bind");
    CallBindingStore::select_provider(tx, None, 90, 95)
        .expect("disable under skew");
    assert!(CallBindingStore::begin_due_drain(tx, binding.id, 101)
        .expect("due under skew"));
    assert!(CallBindingStore::end_drained(tx, binding.id, 102)
        .expect("end under skew"));
    (provider, binding)
        })
        .await
    };
    assert_eq!(
        store
            .provider(provider.id)
            .await
            .expect("lookup")
            .expect("provider")
            .state,
        ProviderState::Draining { deadline_ms: 100 }
    );
    let terminal = store
        .binding(binding.id)
        .await
        .expect("lookup")
        .expect("binding");
    assert_eq!(terminal.termination_requested_at_ms, Some(105));
    assert_eq!(terminal.end.expect("ended").ended_at_ms, 105);
}
