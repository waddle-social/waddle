//! Durable binding authority and its synchronous SFU-routing projection.

use std::sync::Arc;

use jid::BareJid;
use waddle_server::call_binding::{BindingEndReason, CallBindingError, ProviderDescriptor};
use waddle_server::call_binding_authority::{CallBindingAuthority, CallBindingAuthorityError};
use waddle_server::db::Database;
use waddle_sfu::{
    ApiKey, ApiSecret, CallId, CallRoomOwner, DedicatedSfus, Identity, LiveKitSfu,
    MediaCapabilities, SfuConfig, SfuRouter, SfuService, TenantSfu, TurnHost, TurnSharedSecret,
    WebsocketUrl,
};

struct NoDedicated;

impl DedicatedSfus for NoDedicated {
    fn for_room(&self, _: Option<&CallRoomOwner>) -> Option<Arc<TenantSfu>> {
        None
    }
    fn for_account(&self, _: &BareJid) -> Option<Arc<TenantSfu>> {
        None
    }
    fn all(&self) -> Vec<Arc<TenantSfu>> {
        Vec::new()
    }
}

fn provider(endpoint: &str) -> (ProviderDescriptor, Arc<TenantSfu>) {
    let config = SfuConfig {
        api_key: ApiKey::new("api-key"),
        api_secret: ApiSecret::from_text("test-only-api-secret-at-least-32-bytes").expect("secret"),
        webhook_secret: ApiSecret::from_text("test-only-webhook-secret-at-least-32-bytes")
            .expect("secret"),
        ws_url: WebsocketUrl::try_new(endpoint.parse().expect("url")).expect("endpoint"),
        turn_host: TurnHost::new("turn.example"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("test-turn"),
        token_ttl: chrono::Duration::seconds(60),
        turn_ttl: chrono::Duration::seconds(60),
    };
    let descriptor =
        ProviderDescriptor::shared(config.ws_url.clone(), &config.api_key).expect("descriptor");
    let service = Arc::new(TenantSfu::new(Arc::new(
        LiveKitSfu::try_new(config).expect("sfu"),
    )));
    (descriptor, service)
}

fn call(room: &str) -> CallId {
    CallId::try_new(room).expect("room")
}

fn authority(db: Database, router: Arc<SfuRouter>) -> CallBindingAuthority {
    CallBindingAuthority::new(
        db,
        router,
        "example.test".parse().expect("domain"),
        Some("muc.example.test".parse().expect("muc")),
    )
}

#[tokio::test]
async fn a_bound_call_keeps_its_provider_until_a_confirmed_end() {
    let db = Database::in_memory("binding-router").await.expect("db");
    let (old_descriptor, old) = provider("wss://old.example.test/");
    let (new_descriptor, new) = provider("wss://new.example.test/");
    let router = Arc::new(SfuRouter::new((*new).clone(), Arc::new(NoDedicated)));
    let authority = authority(db, Arc::clone(&router));
    authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let room = call("room@muc.example.test");
    let original = authority
        .bind_authorized(&room, 11)
        .await
        .expect("bind call");
    authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace provider");
    assert_eq!(
        authority.bind_authorized(&room, 21).await.expect("rejoin"),
        original
    );
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    let token = router
        .issue_join_token(&room, &identity, MediaCapabilities::direct_call_peer())
        .expect("join");
    assert_eq!(token.url.as_str(), "wss://old.example.test/");
    let fresh = call("fresh@muc.example.test");
    authority
        .bind_authorized(&fresh, 22)
        .await
        .expect("new call");
    assert_eq!(
        router
            .issue_join_token(&fresh, &identity, MediaCapabilities::direct_call_peer())
            .expect("new token")
            .url
            .as_str(),
        "wss://new.example.test/"
    );
    assert!(authority
        .bind_authorized(&call("room@muc.foreign.test"), 23)
        .await
        .is_err());
    assert_eq!(
        authority.due_bindings(50).await.expect("due"),
        vec![original.clone()]
    );
    assert!(authority
        .end_confirmed(&original, 51, BindingEndReason::SfuDrained)
        .await
        .expect("end"));
    let next = authority
        .bind_authorized(&room, 52)
        .await
        .expect("reuse room");
    assert_ne!(original.id, next.id);
    assert!(!authority
        .end_confirmed(&original, 53, BindingEndReason::Completed)
        .await
        .expect("stale end"));
    assert_eq!(router.binding_id(&room), Some(next.id));
}

#[tokio::test]
async fn rehydration_never_routes_an_unavailable_old_provider_to_the_new_one() {
    let db = Database::in_memory("binding-recovery").await.expect("db");
    let (old_descriptor, old) = provider("wss://old.example.test/");
    let (new_descriptor, new) = provider("wss://new.example.test/");
    let room = call("room@muc.example.test");
    let original_authority = authority(
        db.clone(),
        Arc::new(SfuRouter::new((*old).clone(), Arc::new(NoDedicated))),
    );
    original_authority
        .select_current(Some((&old_descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select old");
    let binding = original_authority
        .bind_authorized(&room, 11)
        .await
        .expect("bind");
    original_authority
        .select_current(Some((&new_descriptor, Arc::clone(&new))), 20, 50)
        .await
        .expect("replace");
    drop(original_authority);

    let recovered_router = Arc::new(SfuRouter::new((*new).clone(), Arc::new(NoDedicated)));
    let recovered = authority(db, Arc::clone(&recovered_router));
    recovered
        .recover(|record| {
            (record.descriptor.endpoint() == new.service.ws_url()).then(|| Arc::clone(&new))
        })
        .await
        .expect("recover");
    assert_eq!(recovered_router.binding_id(&room), Some(binding.id));
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert!(recovered_router
        .issue_join_token(&room, &identity, MediaCapabilities::direct_call_peer())
        .is_err());
    assert!(recovered.bind_authorized(&room, 21).await.is_err());
    recovered
        .recover(|record| {
            if record.descriptor.endpoint() == old.service.ws_url() {
                Some(Arc::clone(&old))
            } else if record.descriptor.endpoint() == new.service.ws_url() {
                Some(Arc::clone(&new))
            } else {
                None
            }
        })
        .await
        .expect("recover retained credentials");
    assert_eq!(
        recovered
            .bind_authorized(&room, 22)
            .await
            .expect("original"),
        binding
    );
    assert_eq!(
        recovered_router
            .issue_join_token(&room, &identity, MediaCapabilities::direct_call_peer())
            .expect("join old")
            .url
            .as_str(),
        "wss://old.example.test/"
    );
}

#[tokio::test]
async fn stale_projection_reconciles_only_when_its_exact_incarnation_has_ended() {
    let db = Database::in_memory("binding-replicas").await.expect("db");
    let (old_descriptor, old_a) = provider("wss://old.example.test/");
    let (new_descriptor, new_a) = provider("wss://new.example.test/");
    let (_, old_b) = provider("wss://old.example.test/");
    let (_, new_b) = provider("wss://new.example.test/");
    let router_a = Arc::new(SfuRouter::new((*new_a).clone(), Arc::new(NoDedicated)));
    let router_b = Arc::new(SfuRouter::new((*new_b).clone(), Arc::new(NoDedicated)));
    let authority_a = authority(db.clone(), Arc::clone(&router_a));
    let authority_b = authority(db, Arc::clone(&router_b));
    let room = call("room@muc.example.test");
    authority_a
        .select_current(Some((&old_descriptor, Arc::clone(&old_a))), 10, 50)
        .await
        .expect("select old");
    let first = authority_a
        .bind_authorized(&room, 11)
        .await
        .expect("initial binding");
    authority_a
        .select_current(Some((&new_descriptor, Arc::clone(&new_a))), 12, 50)
        .await
        .expect("replace");
    authority_b
        .recover(|record| {
            if record.descriptor.endpoint() == old_b.service.ws_url() {
                Some(Arc::clone(&old_b))
            } else if record.descriptor.endpoint() == new_b.service.ws_url() {
                Some(Arc::clone(&new_b))
            } else {
                None
            }
        })
        .await
        .expect("recover on second authority");

    // A different process ends the old room and reuses its name on the
    // replacement provider. This process still has the old projection.
    assert!(authority_b
        .end_confirmed(&first, 20, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    let second = authority_b
        .bind_authorized(&room, 21)
        .await
        .expect("remote reuse");
    assert_eq!(router_a.binding_id(&room), Some(first.id));
    assert_ne!(first.id, second.id);
    assert_eq!(
        authority_a
            .bind_authorized(&room, 22)
            .await
            .expect("incumbent on replica A"),
        second
    );
    assert_eq!(router_a.binding_id(&room), Some(second.id));
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert_eq!(
        router_a
            .issue_join_token(&room, &identity, MediaCapabilities::direct_call_peer())
            .expect("join")
            .url
            .as_str(),
        "wss://new.example.test/"
    );
    assert!(!authority_a
        .end_confirmed(&first, 23, BindingEndReason::Completed)
        .await
        .expect("stale end"));
    assert_eq!(router_a.binding_id(&room), Some(second.id));

    // A delayed end for this exact cached incarnation releases it even
    // when another process has already won the durable terminal CAS.
    assert!(authority_b
        .end_confirmed(&second, 24, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    assert!(!authority_a
        .end_confirmed(&second, 25, BindingEndReason::Completed)
        .await
        .expect("duplicate end"));
    assert_eq!(router_a.binding_id(&room), None);

    // Resolve also replaces a stale incumbent and clears it when the
    // durable store proves that exact incarnation is terminal.
    let third = authority_b
        .bind_authorized(&room, 26)
        .await
        .expect("third call");
    assert_eq!(
        authority_a.resolve_existing(&room).await.expect("resolve"),
        Some(third.clone())
    );
    assert!(authority_b
        .end_confirmed(&third, 27, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    let fourth = authority_b
        .bind_authorized(&room, 28)
        .await
        .expect("fourth call");
    assert_eq!(router_a.binding_id(&room), Some(third.id));
    assert_eq!(
        authority_a
            .resolve_existing(&room)
            .await
            .expect("resolve replacement"),
        Some(fourth.clone())
    );
    assert_eq!(router_a.binding_id(&room), Some(fourth.id));
    assert!(authority_b
        .end_confirmed(&fourth, 29, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    assert_eq!(
        authority_a
            .resolve_existing(&room)
            .await
            .expect("resolve ended"),
        None
    );
    assert_eq!(router_a.binding_id(&room), None);

    // Recovery on an already-live replica must reconcile the same stale
    // route, both when a new incumbent exists and when none exists.
    let fifth = authority_b
        .bind_authorized(&room, 30)
        .await
        .expect("fifth call");
    authority_a.recover(|_| None).await.expect("project fifth");
    assert_eq!(router_a.binding_id(&room), Some(fifth.id));
    assert!(authority_b
        .end_confirmed(&fifth, 31, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    let sixth = authority_b
        .bind_authorized(&room, 32)
        .await
        .expect("sixth call");
    authority_a
        .recover(|_| None)
        .await
        .expect("replace stale during recovery");
    assert_eq!(router_a.binding_id(&room), Some(sixth.id));
    assert!(authority_b
        .end_confirmed(&sixth, 33, BindingEndReason::Completed)
        .await
        .expect("remote end"));
    authority_a
        .recover(|_| None)
        .await
        .expect("clear stale during recovery");
    assert_eq!(router_a.binding_id(&room), None);
}

#[tokio::test]
async fn absent_durable_evidence_does_not_release_a_projected_call() {
    let db = Database::in_memory("binding-no-terminal-proof")
        .await
        .expect("db");
    let (_, provider) = provider("wss://provider.example.test/");
    let router = Arc::new(SfuRouter::new((*provider).clone(), Arc::new(NoDedicated)));
    let authority = authority(db, Arc::clone(&router));
    let room = call("room@muc.example.test");
    let unknown = waddle_sfu::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    router
        .install_unavailable_binding(room.clone(), unknown)
        .expect("install reservation");
    assert!(authority.resolve_existing(&room).await.is_err());
    assert_eq!(router.binding_id(&room), Some(unknown));
}

#[tokio::test]
async fn disabling_a_provider_retains_only_incumbents_until_the_drain_cutoff() {
    let db = Database::in_memory("binding-disabled").await.expect("db");
    let (descriptor, old) = provider("wss://old.example.test/");
    let (_, fallback) = provider("wss://fallback.example.test/");
    let router = Arc::new(SfuRouter::new((*fallback).clone(), Arc::new(NoDedicated)));
    let authority = authority(db, Arc::clone(&router));
    authority
        .select_current(Some((&descriptor, Arc::clone(&old))), 10, 50)
        .await
        .expect("select");
    let room = call("room@muc.example.test");
    let incumbent = authority.bind_authorized(&room, 11).await.expect("bind");
    assert!(authority
        .select_current(None, 20, 50)
        .await
        .expect("disable")
        .is_none());
    let fresh = call("fresh@muc.example.test");
    assert!(matches!(
        authority.bind_authorized(&fresh, 21).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::NoAcceptingProvider
        ))
    ));
    assert!(router.binding_id(&fresh).is_none());
    assert_eq!(
        authority
            .bind_authorized(&room, 49)
            .await
            .expect("incumbent"),
        incumbent
    );
    let identity = Identity::from_jid("alice@example.test/device".parse().expect("jid"));
    assert_eq!(
        router
            .issue_join_token(&room, &identity, MediaCapabilities::direct_call_peer())
            .expect("join")
            .url
            .as_str(),
        "wss://old.example.test/"
    );
    assert!(matches!(
        authority.bind_authorized(&room, 50).await,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::DrainDeadlineReached
        ))
    ));
    assert_eq!(
        authority.due_bindings(50).await.expect("due"),
        vec![incumbent.clone()]
    );
    assert_eq!(router.binding_id(&room), Some(incumbent.id));
    assert!(authority
        .end_confirmed(&incumbent, 51, BindingEndReason::SfuDrained)
        .await
        .expect("end"));
    assert!(authority
        .due_bindings(51)
        .await
        .expect("due after end")
        .is_empty());
    assert!(router.binding_id(&room).is_none());
}
