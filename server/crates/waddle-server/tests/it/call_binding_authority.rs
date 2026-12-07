//! Durable binding authority and its synchronous SFU-routing projection.

use std::sync::Arc;

use jid::BareJid;
use waddle_server::call_binding::{BindingEndReason, ProviderDescriptor};
use waddle_server::call_binding_authority::CallBindingAuthority;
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
