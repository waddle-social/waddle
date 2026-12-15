//! A tenant's dedicated SFU (`calls.sfu`): the manifest builds it from the
//! tenant's secret files, an invalid block disables only its tenant, and the
//! router sends a call's mint, registry, TURN and teardown to the one SFU its
//! tenant uses.

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use jid::{BareJid, DomainPart, FullJid};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde_json::json;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_calls::InvalidTenantCalls;
use waddle_server::server::tenant_routing::{
    ResolvedTenant, TenantHostResolver, TenantRoutingError, TenantsReloadOutcome, TenantsReloader,
};
use waddle_server::server::tenant_sfu::{InvalidTenantSfu, TenantSfuEnvironment};
use waddle_sfu::{
    ApiKey, ApiSecret, CallId, CallRoomOwner, DedicatedSfus, Identity, LiveKitSfu,
    MediaCapabilities, SfuConfig, SfuRouter, SfuService, TenantSfu, TurnHost, TurnSharedSecret,
    WebsocketUrl,
};

const SHARED_KEY: &str = "APIshared";
const SHARED_SECRET: &str = "shared-api-secret-0123456789-abcdef";
const A_SECRET: &str = "tenant-a-api-secret-0123456789-abcd";
const A_WEBHOOK_SECRET: &str = "tenant-a-webhook-secret-0123456789-ab";

fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse("waddle.social").expect("tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str("waddle.social").expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::none(
            &DomainPart::from_str("waddle.social").expect("domain"),
        ),
    )
    .expect("default tenant")
}

fn sfu_block() -> serde_json::Value {
    json!({
        "wsUrl": "wss://livekit.a.example",
        "apiKey": "APItenantA",
        "apiSecretFile": "api-secret",
        "turnHost": "turn.a.example",
        "turnTlsPort": 5349,
        "turnUdpPort": 3479,
        "turnSharedSecretFile": "turn-secret",
    })
}

fn manifest(tenant_id: &str, sfu: Option<serde_json::Value>) -> TenantManifestSpec {
    let mut body =
        json!({"tenantId": tenant_id, "admins": [], "hostnames": [format!("chat.{tenant_id}")]});
    if let Some(sfu) = sfu {
        body["calls"] = json!({ "sfu": sfu });
    }
    serde_json::from_value(body).expect("manifest")
}

fn write_secret(dir: &Path, tenant: &str, file: &str, value: &str) {
    let tenant_dir = dir.join(tenant);
    std::fs::create_dir_all(&tenant_dir).expect("tenant dir");
    std::fs::write(tenant_dir.join(file), value).expect("secret file");
}

fn secrets_for_a(dir: &Path) {
    write_secret(dir, "a.example", "api-secret", A_SECRET);
    write_secret(dir, "a.example", "turn-secret", "tenant-a-turn-secret");
}

fn shared_sfu() -> Arc<LiveKitSfu> {
    let secret = ApiSecret::from_text(SHARED_SECRET).expect("secret");
    Arc::new(
        LiveKitSfu::try_new(SfuConfig {
            api_key: ApiKey::new(SHARED_KEY),
            api_secret: secret.clone(),
            webhook_api_key: None,
            webhook_secret: secret,
            ws_url: WebsocketUrl::try_new("wss://livekit.shared.example".parse().expect("url"))
                .expect("ws url"),
            turn_host: TurnHost::new("turn.shared.example"),
            turn_tls_port: 443,
            turn_udp_port: 3478,
            turn_shared_secret: TurnSharedSecret::from_text("shared-turn-secret"),
            token_ttl: chrono::Duration::seconds(600),
            turn_ttl: chrono::Duration::seconds(3600),
        })
        .expect("shared SFU"),
    )
}

fn resolver(
    dir: &Path,
    manifests: &[TenantManifestSpec],
) -> (
    Arc<TenantHostResolver>,
    Vec<waddle_server::server::tenant_routing::RejectedTenant>,
) {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        manifests,
        TenantSfuEnvironment::new(Some(dir.to_path_buf())),
        waddle_server::server::tenant_call_settings::DeploymentCallSettings::default(),
    );
    (Arc::new(resolver), rejected)
}

fn router(shared: &Arc<LiveKitSfu>, resolver: &Arc<TenantHostResolver>) -> SfuRouter {
    SfuRouter::new(
        Some(TenantSfu::new(Arc::clone(shared))),
        Arc::clone(resolver) as Arc<dyn DedicatedSfus>,
    )
}

fn call(room: &str) -> CallId {
    CallId::try_new(room).expect("call id")
}

fn identity(jid: &str) -> Identity {
    Identity::from_jid(FullJid::from_str(jid).expect("full jid"))
}

fn claims(jwt: &str, secret: &str) -> Option<serde_json::Value> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_aud = false;
    decode::<serde_json::Value>(
        jwt,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .ok()
    .map(|data| data.claims)
}

fn token_lifetime(jwt: &str) -> i64 {
    let claims = claims(jwt, A_SECRET).expect("dedicated token");
    claims["exp"].as_i64().expect("exp") - claims["iat"].as_i64().expect("iat")
}

fn assert_turn_lifetime(router: &SfuRouter, identity: &Identity, ttl: i64) {
    let before = chrono::Utc::now().timestamp();
    let credential = router
        .issue_turn_credentials(identity)
        .expect("credentials");
    let after = chrono::Utc::now().timestamp();
    let expiry = credential.expires_at.timestamp();
    assert!((before + ttl..=after + ttl).contains(&expiry));
    let (username_expiry, _) = credential
        .username
        .as_str()
        .split_once(':')
        .expect("expiry");
    assert_eq!(username_expiry.parse::<i64>().expect("timestamp"), expiry);
}

#[test]
fn dedicated_credentials_use_the_sfu_lifetimes_and_the_tenant_cap_only_shortens() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let alice = identity("alice@a.example/web");
    let room = call("room@muc.a.example");
    for (configured, cap, token_ttl, turn_ttl) in [
        (false, None, 600, 3600),
        (true, None, 1234, 7200),
        (true, Some(300), 300, 7200),
        (true, Some(1800), 1234, 7200),
    ] {
        let mut block = sfu_block();
        if configured {
            block["tokenTtlSeconds"] = json!(1234);
            block["turnTtlSeconds"] = json!(7200);
        }
        let mut calls = json!({"sfu": block});
        if let Some(cap) = cap {
            calls["tokenTtlSeconds"] = json!(cap);
        }
        let manifest = serde_json::from_value(json!({
            "tenantId": "a.example", "admins": [], "hostnames": ["chat.a.example"],
            "calls": calls,
        }))
        .expect("manifest");
        let (resolver, rejected) = resolver(dir.path(), &[manifest]);
        assert!(rejected.is_empty(), "{rejected:?}");
        let router = router(&shared_sfu(), &resolver);
        let tenant = resolver
            .tenant_for_account_domain("a.example")
            .expect("tenant");
        let grant = tenant
            .calls
            .authorize(
                &router,
                tenant.xmpp_domain.as_str(),
                Some(tenant.muc_domain.as_str()),
                &room,
                &alice,
            )
            .expect("grant");
        let token = router
            .issue_join_token(&grant, MediaCapabilities::direct_call_peer())
            .expect("token");
        assert_eq!(token_lifetime(token.jwt.as_str()), token_ttl);
        assert_turn_lifetime(&router, &alice, turn_ttl);
    }
}

#[test]
fn changing_only_the_dedicated_sfu_lifetimes_preserves_its_registry_and_rotates_on_publish() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let (resolver, _) = resolver(dir.path(), &[manifest("a.example", Some(sfu_block()))]);
    let router = router(&shared_sfu(), &resolver);
    let room = call("room@muc.a.example");
    let alice = identity("alice@a.example/web");
    let mint = || {
        let token = router
            .issue_join_token(
                &waddle_sfu::MintGrant::unchecked(&room, &alice),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("token");
        token_lifetime(token.jwt.as_str())
    };
    assert_eq!(mint(), 600);
    router.register_call_participant(&room, &alice);
    let mut block = sfu_block();
    block["tokenTtlSeconds"] = json!(90);
    block["turnTtlSeconds"] = json!(1800);
    let (table, rejected) = resolver.build_table_isolated(&[manifest("a.example", Some(block))]);
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(mint(), 600);
    assert_turn_lifetime(&router, &alice, 3600);
    resolver.replace_table(table);
    assert!(router.has_call_participant(&room, &alice));
    assert_eq!(mint(), 90);
    assert_turn_lifetime(&router, &alice, 1800);
}

#[test]
fn a_dedicated_tenant_mints_with_its_own_key_and_url_and_others_use_the_shared_sfu() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let (resolver, rejected) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            manifest("b.example", None),
        ],
    );
    assert!(rejected.is_empty(), "{rejected:?}");
    let router = router(&shared_sfu(), &resolver);
    let caps = MediaCapabilities::direct_call_peer();

    let a = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(
                &call("room@muc.a.example"),
                &identity("alice@a.example/web"),
            ),
            caps,
        )
        .expect("tenant a token");
    assert_eq!(a.url.as_str(), "wss://livekit.a.example/");
    let a_claims = claims(a.jwt.as_str(), A_SECRET).expect("signed with tenant a's secret");
    assert_eq!(a_claims["iss"], "APItenantA");
    assert!(
        claims(a.jwt.as_str(), SHARED_SECRET).is_none(),
        "a tenant's token never verifies under the shared secret"
    );

    let b = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(
                &call("room@muc.b.example"),
                &identity("bob@b.example/web"),
            ),
            caps,
        )
        .expect("shared tenant token");
    assert_eq!(b.url.as_str(), "wss://livekit.shared.example/");
    assert_eq!(
        claims(b.jwt.as_str(), SHARED_SECRET).expect("shared secret")["iss"],
        SHARED_KEY
    );
    assert!(claims(b.jwt.as_str(), A_SECRET).is_none());

    // A 1:1 call routes by its initiator's domain.
    let one_to_one = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(
                &call("alice@a.example::sid-1"),
                &identity("alice@a.example/web"),
            ),
            caps,
        )
        .expect("1:1 token");
    assert_eq!(
        claims(one_to_one.jwt.as_str(), A_SECRET).expect("tenant a")["iss"],
        "APItenantA"
    );
}

#[tokio::test]
async fn a_call_is_counted_registered_and_torn_down_on_the_sfu_it_was_minted_on() {
    use waddle_sfu::{
        CallState, HangupPersistence, TeardownDisposition, TeardownOutbox,
        TeardownPersistenceOutcome, TeardownResolution, TeardownTargetLite,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let (resolver, _) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            manifest("b.example", None),
        ],
    );
    let shared = shared_sfu();
    let router = router(&shared, &resolver);
    let dedicated = resolver
        .for_room(CallRoomOwner::parse("room@muc.a.example").as_ref())
        .expect("tenant a's dedicated SFU");
    let a_call = call("room@muc.a.example");
    let b_call = call("room@muc.b.example");
    let alice = identity("alice@a.example/web");
    let bob = identity("bob@b.example/web");
    let caps = MediaCapabilities::direct_call_peer();

    router
        .issue_join_token(&waddle_sfu::MintGrant::unchecked(&a_call, &alice), caps)
        .expect("a");
    router
        .issue_join_token(&waddle_sfu::MintGrant::unchecked(&b_call, &bob), caps)
        .expect("b");
    router.register_call_participant(&a_call, &alice);
    router.register_call_participant(&b_call, &bob);

    assert!(dedicated.service.active_calls().contains(&a_call));
    assert!(!dedicated.service.active_calls().contains(&b_call));
    assert!(shared.active_calls().contains(&b_call));
    assert!(!shared.active_calls().contains(&a_call));
    let counted = router.active_calls();
    assert!(counted.contains(&a_call) && counted.contains(&b_call));
    assert_eq!(router.participants_for_call(&a_call), vec![alice.clone()]);
    assert!(router.has_call_participant(&a_call, &alice));

    // The durable teardown runs on the executor of the same SFU.
    assert!(
        resolver.for_room(None).is_none(),
        "the default tenant has none"
    );
    assert!(dedicated
        .teardown_executor
        .current_generation(&a_call)
        .is_some());
    assert!(dedicated
        .teardown_executor
        .current_generation(&b_call)
        .is_none());

    // Dedicated SFUs receive their outbox after the resolver builds them.
    // Accept the batch without contacting a real LiveKit admin endpoint.
    let (tx, mut batches) = tokio::sync::mpsc::unbounded_channel();
    resolver.bind_teardown_outbox(TeardownOutbox {
        track: Arc::new(|| Box::new(())),
        report: Arc::new(|_| Box::pin(async { TeardownPersistenceOutcome::Abandoned })),
        persist: Arc::new(move |intents, _| {
            tx.send(intents).expect("record teardown batch");
            Box::pin(async { HangupPersistence::Queued })
        }),
    });
    let TeardownDisposition::Pending(receipt) =
        router.unregister_call_participant(&a_call, &alice, None)
    else {
        panic!("dedicated SFU must wait for its outbox");
    };
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), receipt.wait())
            .await
            .expect("teardown acknowledgement"),
        TeardownResolution::Applied(CallState::Ended)
    );
    let batch = batches.try_recv().expect("dedicated SFU handoff");
    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|intent| intent.call_id == a_call));
    assert!(
        matches!(&batch[0].target, TeardownTargetLite::Participant { identity, .. } if identity == &alice)
    );
    assert!(matches!(batch[1].target, TeardownTargetLite::Room));
    assert!(!router.has_call_participant(&a_call, &alice));
    assert!(!dedicated.service.has_call_participant(&a_call, &alice));
    assert!(router.has_call_participant(&b_call, &bob), "b is untouched");
}

#[test]
fn turn_credentials_and_endpoint_come_from_the_requesters_tenant() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let (resolver, _) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            manifest("b.example", None),
        ],
    );
    let router = router(&shared_sfu(), &resolver);

    let a = identity("alice@a.example/web");
    let endpoint = router.turn_endpoint(&a).expect("endpoint");
    assert_eq!(endpoint.host.as_str(), "turn.a.example");
    assert_eq!((endpoint.tls_port, endpoint.udp_port), (5349, 3479));
    router.issue_turn_credentials(&a).expect("credentials");

    let b = router
        .turn_endpoint(&identity("bob@b.example/web"))
        .expect("endpoint");
    assert_eq!(b.host.as_str(), "turn.shared.example");
    assert_eq!((b.tls_port, b.udp_port), (443, 3478));
}

#[test]
fn turn_discovery_fails_closed_for_disabled_and_unavailable_accounts() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let disabled: TenantManifestSpec = serde_json::from_value(json!({
        "tenantId": "b.example", "admins": [], "hostnames": ["chat.b.example"],
        "calls": {"enabled": false},
    }))
    .expect("disabled manifest");
    let (resolver, _) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            disabled,
            manifest("c.example", None),
        ],
    );
    let router = router(&shared_sfu(), &resolver);
    let alice = identity("alice@a.example/web");
    let bob = identity("bob@b.example/web");
    let carol = identity("carol@c.example/web");
    assert!(router.discover_turn_endpoint(&alice).is_ok());
    assert!(router.discover_turn_endpoint(&bob).is_err());
    assert!(router.issue_turn_credentials_with_endpoint(&bob).is_err());
    assert!(router.discover_turn_endpoint(&carol).is_ok());
}

#[test]
fn the_webhook_secret_is_the_room_tenants_and_defaults_to_the_api_secret() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    write_secret(dir.path(), "a.example", "hook-secret", A_WEBHOOK_SECRET);
    let (with_default, _) = resolver(dir.path(), &[manifest("a.example", Some(sfu_block()))]);
    let owner = |room: &str| CallRoomOwner::parse(room);
    let router_default = router(&shared_sfu(), &with_default);
    assert_eq!(
        router_default
            .webhook_secret_for_room(owner("room@muc.a.example").as_ref())
            .expect("secret")
            .as_bytes(),
        A_SECRET.as_bytes()
    );
    assert_eq!(
        router_default
            .webhook_secret_for_room(owner("room@muc.b.example").as_ref())
            .expect("secret")
            .as_bytes(),
        SHARED_SECRET.as_bytes()
    );
    assert_eq!(
        router_default
            .webhook_secret_for_room(None)
            .expect("secret")
            .as_bytes(),
        SHARED_SECRET.as_bytes(),
        "no room: the default tenant, which has no dedicated SFU here"
    );

    let mut block = sfu_block();
    block["webhookSecretFile"] = json!("hook-secret");
    let (explicit, _) = resolver(dir.path(), &[manifest("a.example", Some(block))]);
    let router_explicit = router(&shared_sfu(), &explicit);
    assert_eq!(
        router_explicit
            .webhook_secret_for_room(owner("room@muc.a.example").as_ref())
            .expect("secret")
            .as_bytes(),
        A_WEBHOOK_SECRET.as_bytes()
    );
}

#[test]
fn without_a_shared_sfu_only_a_tenant_with_its_own_sfu_and_calls_on_serves_calls() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    write_secret(dir.path(), "c.example", "api-secret", A_SECRET);
    write_secret(
        dir.path(),
        "c.example",
        "turn-secret",
        "tenant-c-turn-secret",
    );
    let mut c_sfu = sfu_block();
    c_sfu["apiKey"] = json!("APItenantC");
    let calls_off: TenantManifestSpec = serde_json::from_value(json!({
        "tenantId": "c.example", "admins": [], "hostnames": ["chat.c.example"],
        "calls": {"enabled": false, "sfu": c_sfu},
    }))
    .expect("calls-off manifest");
    let (resolver, rejected) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            manifest("b.example", None),
            calls_off,
        ],
    );
    assert!(rejected.is_empty(), "{rejected:?}");
    let router = SfuRouter::new(None, Arc::clone(&resolver) as Arc<dyn DedicatedSfus>);
    let account = |jid: &str| BareJid::from_str(jid).expect("bare jid");

    assert!(router.serves_calls(&account("alice@a.example")));
    assert!(
        !router.serves_calls(&account("bob@b.example")),
        "no SFU of its own"
    );
    assert!(
        !router.serves_calls(&account("carol@c.example")),
        "calls off"
    );
    assert!(
        !router.serves_calls(&account("dave@waddle.social")),
        "the default tenant has no SFU either"
    );

    let caps = MediaCapabilities::direct_call_peer();
    let a = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(
                &call("room@muc.a.example"),
                &identity("alice@a.example/web"),
            ),
            caps,
        )
        .expect("tenant a mints on its own SFU");
    assert_eq!(a.url.as_str(), "wss://livekit.a.example/");
    assert_eq!(
        claims(a.jwt.as_str(), A_SECRET).expect("tenant a's secret")["iss"],
        "APItenantA"
    );
    assert!(router
        .issue_turn_credentials_with_endpoint(&identity("alice@a.example/web"))
        .is_ok());

    let bob = identity("bob@b.example/web");
    assert!(matches!(
        router.issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&call("room@muc.b.example"), &bob),
            caps,
        ),
        Err(waddle_sfu::SfuError::BindingUnavailable)
    ));
    assert!(router.discover_turn_endpoint(&bob).is_err());
    assert!(router.issue_turn_credentials_with_endpoint(&bob).is_err());

    let owner = |room: &str| CallRoomOwner::parse(room);
    assert_eq!(
        router
            .webhook_secret_for_room(owner("room@muc.a.example").as_ref())
            .expect("tenant a's secret")
            .as_bytes(),
        A_SECRET.as_bytes()
    );
    assert!(router
        .webhook_secret_for_room(owner("room@muc.b.example").as_ref())
        .is_none());
    assert!(router.webhook_secret_for_room(None).is_none());
}

fn rejection_of<'a>(
    rejected: &'a [waddle_server::server::tenant_routing::RejectedTenant],
    tenant: &str,
) -> &'a InvalidTenantSfu {
    let rejection = rejected
        .iter()
        .find(|rejection| rejection.tenant_id == tenant)
        .unwrap_or_else(|| panic!("{tenant} was not rejected: {rejected:?}"));
    assert!(rejection.disabled);
    match &rejection.error {
        TenantRoutingError::InvalidCalls {
            source: InvalidTenantCalls::Sfu(error),
            ..
        } => error,
        other => panic!("unexpected rejection {other:?}"),
    }
}

#[test]
fn an_invalid_sfu_block_disables_only_its_own_tenant() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    write_secret(dir.path(), "short.example", "api-secret", "too-short");
    write_secret(dir.path(), "short.example", "turn-secret", "turn");
    write_secret(dir.path(), "path.example", "api-secret", A_SECRET);
    write_secret(dir.path(), "path.example", "turn-secret", "turn");
    write_secret(dir.path(), "ws.example", "api-secret", A_SECRET);
    write_secret(dir.path(), "ws.example", "turn-secret", "turn");

    let mut insecure = sfu_block();
    insecure["wsUrl"] = json!("ws://livekit.ws.example");
    let mut traversal = sfu_block();
    traversal["apiSecretFile"] = json!("../a.example/api-secret");
    let (resolver, rejected) = resolver(
        dir.path(),
        &[
            manifest("a.example", Some(sfu_block())),
            // No secret files at all.
            manifest("missing.example", Some(sfu_block())),
            manifest("short.example", Some(sfu_block())),
            manifest("path.example", Some(traversal)),
            manifest("ws.example", Some(insecure)),
        ],
    );

    assert_eq!(rejected.len(), 4, "{rejected:?}");
    assert!(
        matches!(
            rejection_of(&rejected, "missing.example"),
            InvalidTenantSfu::SecretFile {
                field: "apiSecretFile",
                ..
            }
        ),
        "a missing secret file disables the tenant"
    );
    assert_eq!(
        rejection_of(&rejected, "short.example"),
        &InvalidTenantSfu::WeakSecret {
            field: "apiSecretFile",
            minimum: 32
        }
    );
    assert_eq!(
        rejection_of(&rejected, "path.example"),
        &InvalidTenantSfu::SecretFileName {
            field: "apiSecretFile"
        }
    );
    assert_eq!(
        rejection_of(&rejected, "ws.example"),
        &InvalidTenantSfu::WsUrl
    );

    // The tenant with a valid block is served, and the invalid ones are not:
    // nothing falls back to the shared SFU for them.
    let router = router(&shared_sfu(), &resolver);
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(
                &call("room@muc.a.example"),
                &identity("alice@a.example/web"),
            ),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("tenant a");
    assert_eq!(
        claims(token.jwt.as_str(), A_SECRET).expect("tenant a's secret")["iss"],
        "APItenantA"
    );
    for tenant in [
        "missing.example",
        "short.example",
        "path.example",
        "ws.example",
    ] {
        assert!(
            resolver.tenant_for_account_domain(tenant).is_none(),
            "{tenant} is disabled"
        );
    }
}

#[test]
fn a_manifest_without_a_secrets_directory_cannot_name_secret_files() {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[manifest("a.example", Some(sfu_block()))],
    );
    assert!(matches!(
        rejected.as_slice(),
        [rejection] if matches!(
            &rejection.error,
            TenantRoutingError::InvalidCalls {
                source: InvalidTenantCalls::Sfu(InvalidTenantSfu::SecretFile { .. }),
                ..
            }
        )
    ));
    assert!(resolver.tenant_for_account_domain("a.example").is_none());
}

#[test]
fn an_unknown_sfu_field_is_a_parse_error() {
    let mut block = sfu_block();
    block["apiSecret"] = json!("never-in-a-manifest");
    let parsed = serde_json::from_value::<TenantManifestSpec>(json!({
        "tenantId": "a.example",
        "calls": {"sfu": block},
    }));
    let error = parsed.expect_err("unknown field").to_string();
    assert!(error.contains("apiSecret"), "{error}");
}

#[test]
fn debug_output_and_errors_never_print_secrets() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let (resolver, _) = resolver(dir.path(), &[manifest("a.example", Some(sfu_block()))]);
    let dedicated = resolver
        .for_room(CallRoomOwner::parse("room@muc.a.example").as_ref())
        .expect("dedicated SFU");
    let table = resolver.snapshot().expect("table");
    let rendered = format!(
        "{table:?} {dedicated:?} {:?}",
        router(&shared_sfu(), &resolver)
    );
    for secret in [A_SECRET, "tenant-a-turn-secret", SHARED_SECRET] {
        assert!(!rendered.contains(secret), "Debug leaked a secret");
    }

    let weak = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        &[manifest("a.example", Some(sfu_block()))],
        TenantSfuEnvironment::new(Some({
            let weak_dir = dir.path().join("weak");
            write_secret(&weak_dir, "a.example", "api-secret", "short-secret-value");
            write_secret(&weak_dir, "a.example", "turn-secret", "turn");
            weak_dir
        })),
        waddle_server::server::tenant_call_settings::DeploymentCallSettings::default(),
    )
    .1;
    let message = format!("{:?} {}", weak[0].error, weak[0].error);
    assert!(!message.contains("short-secret-value"), "{message}");
}

#[test]
fn an_unchanged_or_rotated_sfu_block_keeps_its_registry_until_endpoint_replacement() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let manifests = [manifest("a.example", Some(sfu_block()))];
    let (resolver, _) = resolver(dir.path(), &manifests);
    let shared = shared_sfu();
    let router = router(&shared, &resolver);
    let a_call = call("room@muc.a.example");
    let alice = identity("alice@a.example/web");
    router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&a_call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    router.register_call_participant(&a_call, &alice);

    let reload = |manifests: &[TenantManifestSpec]| {
        let (table, rejected) = resolver.build_table_isolated(manifests);
        assert!(rejected.is_empty(), "{rejected:?}");
        resolver.replace_table(table);
    };
    // A reload that leaves `calls.sfu` alone keeps the live registry.
    let mut unrelated = manifests[0].clone();
    unrelated.cors_origins = vec!["https://other.example".to_owned()];
    reload(&[unrelated]);
    assert!(router.has_call_participant(&a_call, &alice));

    // A rotated key, secret and TURN credentials at the same URL are not a
    // change of media provider. Preparing the next table is side-effect free.
    let rotated = "tenant-a-rotated-secret-0123456789-";
    write_secret(dir.path(), "a.example", "api-secret", rotated);
    write_secret(
        dir.path(),
        "a.example",
        "turn-secret",
        "rotated-turn-secret",
    );
    let mut rotated_block = sfu_block();
    rotated_block["apiKey"] = json!("APItenantArotated");
    rotated_block["turnHost"] = json!("turn.rotated.example");
    let mut rejected_candidate = manifest("a.example", Some(rotated_block.clone()));
    // Host validation runs after the SFU credential candidate is built.
    rejected_candidate.hostnames = vec!["not a hostname".to_owned()];
    let (_, rejected) = resolver.build_table_isolated(&[rejected_candidate]);
    assert!(!rejected.is_empty());
    let still_original = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&a_call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("rejected candidate must leave the running credentials untouched");
    assert!(claims(still_original.jwt.as_str(), A_SECRET).is_some());
    let candidate = [manifest("a.example", Some(rotated_block.clone()))];
    let (table, rejected) = resolver.build_table_isolated(&candidate);
    assert!(rejected.is_empty(), "{rejected:?}");
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&a_call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("original token before publish");
    assert!(claims(token.jwt.as_str(), A_SECRET).is_some());
    resolver.replace_table(table);
    assert!(router.has_call_participant(&a_call, &alice));
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&a_call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    assert_eq!(
        claims(token.jwt.as_str(), rotated).expect("rotated secret")["iss"],
        "APItenantArotated"
    );
    assert!(claims(token.jwt.as_str(), A_SECRET).is_none());
    assert_eq!(
        router
            .turn_endpoint(&alice)
            .expect("TURN endpoint")
            .host
            .as_str(),
        "turn.rotated.example"
    );

    // A different endpoint represents a new provider and must not reuse the
    // previous provider's local registry.
    rotated_block["wsUrl"] = json!("wss://replacement.a.example");
    rotated_block["apiKey"] = json!("APItenantAreplacement");
    let old = resolver
        .for_room(CallRoomOwner::parse(a_call.as_str()).as_ref())
        .expect("old provider");
    reload(&[manifest("a.example", Some(rotated_block))]);
    let replacement = resolver
        .for_room(CallRoomOwner::parse(a_call.as_str()).as_ref())
        .expect("new provider");
    assert!(!Arc::ptr_eq(&old, &replacement));
    assert!(!replacement.service.has_call_participant(&a_call, &alice));
    assert!(old.service.has_call_participant(&a_call, &alice));
}

#[tokio::test]
async fn a_secret_only_rotation_keeps_other_tenants_serving_during_a_secret_outage() {
    let secrets = tempfile::tempdir().expect("secrets");
    let manifests_dir = tempfile::tempdir().expect("manifests");
    secrets_for_a(secrets.path());
    const B_SECRET: &str = "tenant-b-api-secret-0123456789-abcd";
    write_secret(secrets.path(), "b.example", "api-secret", B_SECRET);
    write_secret(
        secrets.path(),
        "b.example",
        "turn-secret",
        "tenant-b-turn-secret",
    );
    let manifest = json!({"tenantId":"a.example", "admins":[], "hostnames":["chat.a.example"], "calls":{"sfu":sfu_block()}});
    std::fs::write(
        manifests_dir.path().join("a.example.json"),
        manifest.to_string(),
    )
    .expect("manifest");
    let mut b_sfu = sfu_block();
    b_sfu["wsUrl"] = json!("wss://livekit.b.example");
    b_sfu["apiKey"] = json!("APItenantB");
    let b_manifest = json!({"tenantId":"b.example", "admins":[], "hostnames":["chat.b.example"], "calls":{"sfu":b_sfu}});
    std::fs::write(
        manifests_dir.path().join("b.example.json"),
        b_manifest.to_string(),
    )
    .expect("manifest b");
    let specs = [
        serde_json::from_value(manifest).expect("spec"),
        serde_json::from_value(b_manifest).expect("spec b"),
    ];
    let (resolver, rejected) = resolver(secrets.path(), &specs);
    assert!(rejected.is_empty());
    let mut reloader = TenantsReloader::new(manifests_dir.path().to_path_buf(), None);
    reloader
        .reconcile(true, &resolver, None, None)
        .await
        .expect("initial scan");
    let shared = shared_sfu();
    let router = router(&shared, &resolver);
    let room = call("room@muc.a.example");
    let alice = identity("alice@a.example/web");
    let b_room = call("room@muc.b.example");
    let bob = identity("bob@b.example/web");
    router.register_call_participant(&room, &alice);
    router.register_call_participant(&b_room, &bob);
    let b_provider = resolver
        .for_room(CallRoomOwner::parse(b_room.as_str()).as_ref())
        .expect("b provider");
    let rotated = "tenant-a-rotated-secret-0123456789-";
    write_secret(secrets.path(), "a.example", "api-secret", rotated);
    // A kubelet secret symlink swap may leave another tenant's file
    // temporarily unreadable. Secret refresh must not evict that tenant.
    std::fs::remove_file(secrets.path().join("b.example/api-secret")).expect("temporary outage");
    assert!(matches!(
        reloader
            .reconcile(true, &resolver, None, None)
            .await
            .expect("refresh"),
        TenantsReloadOutcome::Reloaded { .. }
    ));
    assert!(router.has_call_participant(&room, &alice));
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&room, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("rotated token");
    assert!(claims(token.jwt.as_str(), rotated).is_some());
    assert!(claims(token.jwt.as_str(), A_SECRET).is_none());
    assert!(resolver.tenant_for_account_domain("b.example").is_some());
    assert!(router.has_call_participant(&b_room, &bob));
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&b_room, &bob),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("b still uses its accepted credentials");
    assert!(claims(token.jwt.as_str(), B_SECRET).is_some());
    let still_b = resolver
        .for_room(CallRoomOwner::parse(b_room.as_str()).as_ref())
        .expect("b retained");
    assert!(Arc::ptr_eq(&b_provider, &still_b));

    // A later valid scan applies B's own rotation, without replacing the
    // SFU or re-publishing A's previous credentials.
    const B_ROTATED: &str = "tenant-b-rotated-secret-0123456789-";
    write_secret(secrets.path(), "b.example", "api-secret", B_ROTATED);
    assert!(matches!(
        reloader
            .reconcile(true, &resolver, None, None)
            .await
            .expect("b recovers"),
        TenantsReloadOutcome::Reloaded { .. }
    ));
    assert!(router.has_call_participant(&b_room, &bob));
    let recovered_b = resolver
        .for_room(CallRoomOwner::parse(b_room.as_str()).as_ref())
        .expect("b recovered");
    assert!(Arc::ptr_eq(&b_provider, &recovered_b));
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&b_room, &bob),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("b rotated token");
    assert!(claims(token.jwt.as_str(), B_ROTATED).is_some());
    let token = router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&room, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("a unchanged token");
    assert!(claims(token.jwt.as_str(), rotated).is_some());
    assert_eq!(
        reloader
            .reconcile(true, &resolver, None, None)
            .await
            .expect("unchanged"),
        TenantsReloadOutcome::Unchanged
    );
}

#[test]
fn nonsecret_sfu_fields_are_validated_identically_before_loading_or_persisting_credentials() {
    use waddle_server::call_binding::ProviderDescriptor;
    use waddle_server::server::tenant_sfu::sfu_config_from_spec;

    let secrets = tempfile::tempdir().expect("secrets");
    secrets_for_a(secrets.path());
    let tenant = TenantId::parse("a.example").expect("tenant");
    let environment = TenantSfuEnvironment::new(Some(secrets.path().to_path_buf()));
    for (field, value, expected) in [
        (
            "wsUrl",
            json!("wss://user:password@livekit.a.example"),
            InvalidTenantSfu::WsUrl,
        ),
        (
            "wsUrl",
            json!("wss://livekit.a.example?key=secret"),
            InvalidTenantSfu::WsUrl,
        ),
        (
            "wsUrl",
            json!("wss://livekit.a.example#fragment"),
            InvalidTenantSfu::WsUrl,
        ),
        (
            "turnTlsPort",
            json!(0),
            InvalidTenantSfu::TurnPort {
                field: "turnTlsPort",
            },
        ),
        (
            "turnUdpPort",
            json!(0),
            InvalidTenantSfu::TurnPort {
                field: "turnUdpPort",
            },
        ),
        (
            "apiSecretFile",
            json!("../outside"),
            InvalidTenantSfu::SecretFileName {
                field: "apiSecretFile",
            },
        ),
        (
            "webhookSecretFile",
            json!(".."),
            InvalidTenantSfu::SecretFileName {
                field: "webhookSecretFile",
            },
        ),
        (
            "turnSharedSecretFile",
            json!("x/y"),
            InvalidTenantSfu::SecretFileName {
                field: "turnSharedSecretFile",
            },
        ),
    ] {
        let mut block = sfu_block();
        block[field] = value;
        let spec = serde_json::from_value(block).expect("spec");
        assert_eq!(
            sfu_config_from_spec(&environment, &tenant, &spec).expect_err("invalid manifest"),
            expected
        );
        assert!(
            ProviderDescriptor::dedicated(&spec).is_err(),
            "{field} must not persist"
        );
    }
    let spec = serde_json::from_value(sfu_block()).expect("valid spec");
    let config = sfu_config_from_spec(&environment, &tenant, &spec).expect("valid config");
    let descriptor = ProviderDescriptor::dedicated(&spec).expect("valid descriptor");
    assert_eq!(&config.ws_url, descriptor.endpoint());
}

#[cfg(feature = "test-support")]
#[tokio::test(start_paused = true)]
async fn companion_sweeps_follow_manifest_changes_and_recover_without_ending_calls() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;
    use waddle_server::server::{companion_report_for_test, spawn_companion_probes_for_test};
    use waddle_sfu::{
        CaptionWorkerName, Companion, CompanionProbeApi, CompanionProbeFuture, CompanionStatus,
    };
    use waddle_xmpp::telemetry::test_support;

    struct Api {
        recorder_ready: Arc<AtomicBool>,
        caption_checks: Arc<AtomicUsize>,
    }
    impl CompanionProbeApi for Api {
        fn probe<'a>(
            &'a self,
            sfu: &'a TenantSfu,
            companion: Companion,
            _worker: Option<&'a CaptionWorkerName>,
        ) -> CompanionProbeFuture<'a> {
            Box::pin(async move {
                if companion == Companion::Captions {
                    self.caption_checks.fetch_add(1, Ordering::SeqCst);
                }
                if companion == Companion::Recorder
                    && sfu.endpoint().as_str() == "wss://livekit.a.example/"
                    && !self.recorder_ready.load(Ordering::SeqCst)
                {
                    CompanionStatus::failing("recorder unavailable")
                } else {
                    CompanionStatus::ready("verified")
                }
            })
        }
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("expected probe observation");
    }

    let metrics = test_support::acquire().await;
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    let manifests = [
        manifest("a.example", Some(sfu_block())),
        manifest("b.example", None),
    ];
    let (resolver, rejected) = resolver(dir.path(), &manifests);
    assert!(rejected.is_empty());
    let shared = shared_sfu();
    let shared_handle = Arc::new(TenantSfu::new(Arc::clone(&shared)));
    let router = router(&shared, &resolver);
    let alice: BareJid = "alice@a.example".parse().expect("jid");
    let bob: BareJid = "bob@b.example".parse().expect("jid");
    let recorder = Companion::Recorder;
    assert!(!router.companion_ready(&alice, recorder));
    assert!(!router.companion_ready(&bob, recorder));
    // Before the first pass the report says nothing, so the operator keeps
    // the last status instead of a placeholder.
    let report =
        companion_report_for_test(resolver.clone(), Some(shared_handle.clone())).expect("report");
    assert!(report.get("companions").is_none(), "{report}");
    let ready = Arc::new(AtomicBool::new(true));
    let caption_checks = Arc::new(AtomicUsize::new(0));
    let stop = CancellationToken::new();
    let interval = Duration::from_secs(60);
    let task = spawn_companion_probes_for_test(
        resolver.clone(),
        Some(shared_handle.clone()),
        stop.clone(),
        Api {
            recorder_ready: ready.clone(),
            caption_checks: caption_checks.clone(),
        },
        CaptionWorkerName::new("caption-agent"),
        interval,
    );
    wait_for(|| router.companion_ready(&alice, recorder) && router.companion_ready(&bob, recorder))
        .await;
    assert_eq!(caption_checks.load(Ordering::SeqCst), 2);

    let call_id = call("room@muc.a.example");
    let participant = identity("alice@a.example/web");
    router
        .issue_join_token(
            &waddle_sfu::MintGrant::unchecked(&call_id, &participant),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    router.register_call_participant(&call_id, &participant);

    // A manifest publication triggers another pass before the timer expires.
    ready.store(false, Ordering::SeqCst);
    let (table, rejected) = resolver.build_table_isolated(&manifests);
    assert!(rejected.is_empty());
    resolver.replace_table(table);
    wait_for(|| !router.companion_ready(&alice, recorder)).await;
    assert_eq!(caption_checks.load(Ordering::SeqCst), 2);
    assert!(router.companion_ready(&bob, recorder));
    assert!(router.companion_ready(&alice, Companion::Captions));
    assert!(router.serves_calls(&alice));
    assert!(router.has_call_participant(&call_id, &participant));
    let report =
        companion_report_for_test(resolver.clone(), Some(shared_handle.clone())).expect("report");
    assert_eq!(report["companions"]["a.example"]["sfu"], "dedicated");
    assert!(report["companions"]["a.example"].get("version").is_none());
    assert_eq!(
        report["companions"]["a.example"]["recorder"],
        json!({"state": "failing", "reason": "recorder unavailable"})
    );
    assert_eq!(report["companions"]["b.example"]["sfu"], "shared");
    assert_eq!(
        report["companions"]["b.example"]["recorder"]["state"],
        "ready"
    );

    // The scheduled pass recovers the same gate without another manifest change.
    ready.store(true, Ordering::SeqCst);
    tokio::time::advance(interval).await;
    wait_for(|| router.companion_ready(&alice, recorder)).await;
    assert!(router.has_call_participant(&call_id, &participant));
    let report = companion_report_for_test(resolver.clone(), Some(shared_handle)).expect("report");
    assert_eq!(
        report["companions"]["a.example"]["recorder"]["state"],
        "ready"
    );
    assert_eq!(caption_checks.load(Ordering::SeqCst), 2);
    tokio::time::advance(Duration::from_secs(300)).await;
    wait_for(|| caption_checks.load(Ordering::SeqCst) == 4).await;

    let (table, rejected) = resolver.build_table_isolated(&manifests[1..]);
    assert!(rejected.is_empty());
    resolver.replace_table(table);
    tokio::time::advance(Duration::from_secs(300)).await;
    wait_for(|| caption_checks.load(Ordering::SeqCst) == 5).await;

    // The cumulative reader can retain the last observation of a retired SFU.
    // A later sweep must leave that observation alone.
    let ready_samples = metrics
        .gauge_samples("waddle.call.companion.ready")
        .expect("companion status samples");
    assert!(ready_samples.contains(&(
        1,
        vec![
            ("companion".into(), "recorder".into()),
            ("sfu".into(), "dedicated".into()),
            ("tenant".into(), "a.example".into()),
        ],
    )));
    stop.cancel();
    task.await.expect("probe task stops");
}

#[test]
fn dedicated_sfu_lifetime_bounds_are_validated_before_loading_or_persisting_credentials() {
    use waddle_server::call_binding::ProviderDescriptor;
    use waddle_server::server::tenant_sfu::sfu_config_from_spec;
    use waddle_sfu::MIN_TENANT_TOKEN_TTL_SECONDS;

    let dir = tempfile::tempdir().expect("secrets");
    secrets_for_a(dir.path());
    let tenant = TenantId::parse("a.example").expect("tenant");
    let environment = TenantSfuEnvironment::new(Some(dir.path().to_path_buf()));
    for (field, seconds, minimum, maximum, expected) in [
        (
            "tokenTtlSeconds",
            MIN_TENANT_TOKEN_TTL_SECONDS - 1,
            MIN_TENANT_TOKEN_TTL_SECONDS,
            3600,
            InvalidTenantSfu::TokenTtlSeconds,
        ),
        (
            "tokenTtlSeconds",
            3601,
            MIN_TENANT_TOKEN_TTL_SECONDS,
            3600,
            InvalidTenantSfu::TokenTtlSeconds,
        ),
        (
            "turnTtlSeconds",
            0,
            1,
            86400,
            InvalidTenantSfu::TurnTtlSeconds,
        ),
        (
            "turnTtlSeconds",
            86401,
            1,
            86400,
            InvalidTenantSfu::TurnTtlSeconds,
        ),
    ] {
        let mut block = sfu_block();
        block[field] = json!(seconds);
        let spec = serde_json::from_value(block.clone()).expect("spec");
        let err = sfu_config_from_spec(&environment, &tenant, &spec).expect_err("invalid TTL");
        assert_eq!(err, expected);
        assert_eq!(
            err.to_string(),
            format!("calls.sfu.{field} must be {minimum}..={maximum} seconds")
        );
        assert!(ProviderDescriptor::dedicated(&spec).is_err());
        let (resolver, rejected) = resolver(
            dir.path(),
            &[
                manifest("a.example", Some(block)),
                manifest("b.example", None),
            ],
        );
        assert_eq!(rejection_of(&rejected, "a.example"), &expected);
        assert!(resolver.tenant_for_account_domain("a.example").is_none());
        assert!(resolver.tenant_for_account_domain("b.example").is_some());
    }
    for (token, turn) in [(MIN_TENANT_TOKEN_TTL_SECONDS, 1), (3600, 86400)] {
        let mut block = sfu_block();
        block["tokenTtlSeconds"] = json!(token);
        block["turnTtlSeconds"] = json!(turn);
        let spec = serde_json::from_value(block).expect("spec");
        let config = sfu_config_from_spec(&environment, &tenant, &spec).expect("valid TTLs");
        assert_eq!(config.token_ttl.num_seconds(), token);
        assert_eq!(config.turn_ttl.num_seconds(), turn);
        assert!(ProviderDescriptor::dedicated(&spec).is_ok());
    }
}

#[test]
fn conflicting_signer_names_are_rejected_before_any_ambiguous_route_is_published() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    write_secret(dir.path(), "b.example", "api-secret", A_SECRET);
    write_secret(
        dir.path(),
        "b.example",
        "turn-secret",
        "tenant-b-turn-secret",
    );
    let mut b = sfu_block();
    b["apiKey"] = json!("APItenantB");
    b["webhookApiKey"] = json!("APItenantA");
    let a = manifest("a.example", Some(sfu_block()));
    let b = manifest("b.example", Some(b));
    let (routing, rejected) = resolver(dir.path(), &[a.clone(), b.clone()]);
    assert_eq!(rejected.len(), 2);
    assert!(rejected.iter().all(|rejection| matches!(
        rejection.error,
        TenantRoutingError::InvalidCalls {
            source: InvalidTenantCalls::Sfu(InvalidTenantSfu::DuplicateKey),
            ..
        }
    )));
    assert!(routing.all().is_empty());
    let (routing, rejected) = resolver(dir.path(), std::slice::from_ref(&a));
    assert!(rejected.is_empty());
    let (next, rejected) = routing.build_table_isolated(&[b, a]);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].tenant_id, "b.example");
    routing.replace_table(next);
    assert_eq!(routing.all().len(), 1);
}

#[test]
fn a_draining_endpoint_keeps_its_signer_across_successive_reloads_until_the_last_binding_ends() {
    let dir = tempfile::tempdir().expect("tempdir");
    secrets_for_a(dir.path());
    write_secret(dir.path(), "b.example", "api-secret", SHARED_SECRET);
    write_secret(
        dir.path(),
        "b.example",
        "turn-secret",
        "tenant-b-turn-secret",
    );
    let mut first = sfu_block();
    first["webhookApiKey"] = json!("old-issuer");
    let (routing, rejected) = resolver(dir.path(), &[manifest("a.example", Some(first))]);
    assert!(rejected.is_empty());
    let router = router(&shared_sfu(), &routing);
    let room = call("meeting@muc.a.example");
    let binding = waddle_sfu::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let provider = router.current_sfu(&room).expect("original provider");
    router
        .install_binding(room.clone(), binding, provider)
        .expect("bind");

    let mut replacement = sfu_block();
    replacement["wsUrl"] = json!("wss://replacement.a.example");
    replacement["apiKey"] = json!("replacement-api");
    let a = manifest("a.example", Some(replacement));
    let (table, rejected) = routing.build_table_isolated(std::slice::from_ref(&a));
    assert!(rejected.is_empty());
    routing.replace_table(table);

    let mut contender = sfu_block();
    contender["wsUrl"] = json!("wss://livekit.b.example");
    contender["apiKey"] = json!("tenant-b-api");
    contender["webhookApiKey"] = json!("old-issuer");
    let proposed = [a, manifest("b.example", Some(contender))];
    let (table, rejected) = routing.build_table_isolated(&proposed);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].tenant_id, "b.example");
    routing.replace_table(table);
    let key = ApiKey::new("old-issuer");
    let signer = router.webhook_signer(&key).expect("still draining");
    assert!(router.accepts_webhook(&room, &key, &signer));

    assert!(router.release_binding(&room, binding));
    let (table, rejected) = routing.build_table_isolated(&proposed);
    assert!(rejected.is_empty());
    routing.replace_table(table);
    assert!(!router.accepts_webhook(&room, &key, &signer));
    assert_eq!(
        router
            .webhook_signer(&key)
            .expect("reassigned")
            .scope
            .expect("dedicated")
            .account_domain(),
        "b.example"
    );
}
