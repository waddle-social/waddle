//! Integration tests for host-derived multi-tenant domain routing, cross-tenant
//! replay isolation, per-tenant OpenFGA authorization routing, and
//! `/etc/waddle/tenants` hot-reload reconciliation.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Extension;
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::{middleware, Json, Router};
use http_body_util::BodyExt;
use jid::{BareJid, DomainPart};
use kameo::actor::Spawn;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;
use url::Url;
use waddle_broker::authz::openfga::InProcessOpenFgaServer;
use waddle_broker_core::identity::TenantId;
use waddle_server::auth::identity::{IdentityClaims, IdentityService};
use waddle_server::auth::redirect::TrustedWebOrigins;
use waddle_server::auth::{
    AuthProviderConfig, AuthProviderKind, AuthProviderTokenEndpointAuthMethod,
};
use waddle_server::config::{
    AuthConfig, AuthzBackendSelection, BrokerRuntimeConfig, IngressConfig, LinkPreviewConfig,
    MaxWebSocketConnections, MultiTenantConfig, OpenFgaConfig, OpenFgaConsistencySetting,
    ServerConfig, ServerMode,
};
use waddle_server::db::actor::DbActor;
use waddle_server::db::Database;
use waddle_server::permissions::host_grant::{
    IssuancePolicy, PrincipalPolicy, RestoreEpoch, ServedAccountDomains,
};
use waddle_server::permissions::{
    CheckPermission, ForTenant, Object, ObjectType, Permission, PermissionActor, PermissionError,
    Relation, Subject, Tuple, WriteTuple,
};
use waddle_server::server::tenancy_bootstrap::{
    load_tenant_manifests_with_digest, TenantManifestSpec,
};
use waddle_server::server::tenant_routing::{
    reconcile_tenants_dir_once, resolve_tenant_host, ResolvedTenant, TenantHostResolver,
    TenantStorageProvisioner, TenantsReloadOutcome,
};
use waddle_server::server::tenant_services::TenantServicesFactory;
use waddle_xmpp::protocol::frame::{parse_frame, InboundFrame, ParseError};
use waddle_xmpp::protocol::KeepaliveConfig;
use waddle_xmpp::xep::xep0421::OccupantIdSecret;

fn default_fallback_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse("waddle.social").expect("valid tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("valid ws url"),
        DomainPart::from_str("waddle.social").expect("valid domain"),
        DomainPart::from_str("muc.waddle.social").expect("valid muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("valid spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::parse(
            &DomainPart::from_str("waddle.social").expect("valid domain"),
            &["admin@waddle.social"],
        )
        .expect("fallback tenant admins"),
    )
    .expect("fallback tenant")
}

fn allows_origin(resolver: &TenantHostResolver, host: &str, origin: &str) -> bool {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(header::HOST, host.parse().expect("host header"));
    resolver.allows_request_origin(&headers, &"/".parse().expect("uri"), origin)
}

/// A manifest whose administrators are the accounts `admins` (localparts) of the
/// tenant's own domain.
fn manifest(tenant_id: &str, hostnames: &[&str], admins: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins: admins
            .iter()
            .map(|localpart| format!("{localpart}@{tenant_id}"))
            .collect(),
        placement_mode: None,
        hostnames: hostnames.iter().map(|s| (*s).to_owned()).collect(),
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: Default::default(),
        rooms: None,
        ..Default::default()
    }
}

/// Provisions each tenant's database through the production
/// `TenantServicesFactory` (`<data_dir>/<tenant>.db`) and releases nothing:
/// eviction never purges a tenant's file.
struct FactoryProvisioner {
    factory: TenantServicesFactory,
}

#[async_trait::async_trait]
impl TenantStorageProvisioner for FactoryProvisioner {
    async fn ensure_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        self.factory.open(tenant_id).await?;
        Ok(())
    }

    async fn evict_tenant(&self, _tenant_id: &TenantId) -> anyhow::Result<()> {
        Ok(())
    }
}

fn make_openfga_server_config(
    endpoint: &str,
    tenants_dir: Option<std::path::PathBuf>,
) -> ServerConfig {
    ServerConfig {
        mode: ServerMode::HomeServer,
        base_url: "https://next.apps.waddle.chat".to_owned(),
        session_key: "test-session-key-32-bytes-minimum".to_owned(),
        auth: AuthConfig::default(),
        extensions: waddle_extensions::ExtensionConfig::default(),
        link_preview: LinkPreviewConfig::default(),
        ws_keepalive: KeepaliveConfig::default(),
        max_websocket_connections: MaxWebSocketConnections::default(),
        spicedb: None,
        openfga: Some(OpenFgaConfig {
            endpoint: endpoint.to_owned(),
            api_token: None,
            consistency: OpenFgaConsistencySetting::HigherConsistency,
            store_map: HashMap::new(),
        }),
        authz_backend: AuthzBackendSelection::Auto,
        broker: BrokerRuntimeConfig::default(),
        tenancy: MultiTenantConfig {
            default_tenant_id: Some(TenantId::parse("waddle.social").expect("tenant")),
            tenants_dir,
            ..Default::default()
        },
        occupant_id_secret: OccupantIdSecret::try_new(
            b"test-occupant-id-secret-32-bytes-long".to_vec(),
        )
        .expect("occupant secret"),
        ingress: IngressConfig::default(),
        apns: None,
        fcm: None,
        trusted_web_origins: TrustedWebOrigins::try_new("https://next.apps.waddle.chat", None)
            .expect("trusted origins"),
        gif_proxy_origin: None,
        host_grant_restore_epoch: RestoreEpoch::INITIAL,
    }
}

#[tokio::test]
async fn strict_host_routing_splits_operational_and_tenant_routes_and_derives_per_host_urls() {
    let resolver = Arc::new(
        TenantHostResolver::multi_tenant(
            default_fallback_tenant(),
            &[
                manifest(
                    "waddle.social",
                    &["waddle.social", "next.apps.waddle.chat"],
                    &["admin"],
                ),
                manifest("example.waddle.social", &[], &["alice"]),
                manifest("waddle.rawkode.chat", &["waddle.rawkode.chat"], &["bob"]),
            ],
        )
        .expect("multi-tenant resolver"),
    );

    // Mount operational endpoints outside the host-routing middleware, and
    // application routes behind `resolve_tenant_host` (matching `http.rs`).
    let app_routes = Router::new()
        .route(
            "/tenant-info",
            get(|Extension(tenant): Extension<ResolvedTenant>| async move {
                Json(json!({
                    "tenant_id": tenant.tenant_id.as_str(),
                    "canonical_host": tenant.canonical_host,
                    "base_url": tenant.base_url_str(),
                    "ws_url": tenant.public_ws_url.as_str(),
                    "callback_url": tenant.callback_url(),
                    "xmpp_domain": tenant.xmpp_domain.as_str(),
                    "muc_domain": tenant.muc_domain.as_str(),
                    "spaces_jid": tenant.spaces_jid.to_string(),
                    "owns_alice_example": tenant.owns_jid_str("alice@example.waddle.social"),
                    "owns_bob_byo": tenant.owns_jid_str("bob@waddle.rawkode.chat"),
                }))
            }),
        )
        .layer(middleware::from_fn_with_state(
            Arc::clone(&resolver),
            resolve_tenant_host,
        ));
    let router = Router::new()
        .route("/healthz", get(|| async { StatusCode::OK }))
        .route("/readyz", get(|| async { StatusCode::OK }))
        .route("/metrics", get(|| async { StatusCode::OK }))
        .merge(app_routes);

    // 1. Operational endpoints succeed with pod-IP Host header.
    for path in ["/healthz", "/readyz", "/metrics"] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::HOST, "10.42.0.5:3000")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "operational route {path} must accept pod-IP Host"
        );
    }

    // 2. App routes reject unknown host, IP literal, non-standard port with 421,
    //    and strictly ignore X-Forwarded-Host.
    let misdirected_cases = [
        ("evil.example.com", None),
        ("evil.example.com", Some("example.waddle.social")),
        ("example.waddle.social:8443", None),
        ("10.42.0.5:3000", None),
        ("[::1]:443", None),
    ];
    for (host, xfh) in misdirected_cases {
        let mut builder = Request::builder()
            .uri("/tenant-info")
            .header(header::HOST, host);
        if let Some(xfh_val) = xfh {
            builder = builder.header("x-forwarded-host", xfh_val);
        }
        let resp = router
            .clone()
            .oneshot(builder.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::MISDIRECTED_REQUEST,
            "host={host} xfh={xfh:?} must fail closed with 421"
        );
    }

    // 3. Duplicate Host header and missing Host header return 400 Bad Request.
    let dup_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/tenant-info")
                .header(header::HOST, "example.waddle.social")
                .header(header::HOST, "waddle.rawkode.chat")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(dup_resp.status(), StatusCode::BAD_REQUEST);

    let missing_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/tenant-info")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(missing_resp.status(), StatusCode::BAD_REQUEST);

    // 4. Valid tenant hosts (including uppercase + standard :443 port) resolve
    //    their exact tenant identity, per-host URLs, and JID ownership.
    for (host_header, expected_tenant, expected_base, expected_ws, owns_alice, owns_bob) in [
        (
            "next.apps.waddle.chat",
            "waddle.social",
            "https://next.apps.waddle.chat",
            "wss://next.apps.waddle.chat/ws",
            false,
            false,
        ),
        (
            "EXAMPLE.WADDLE.SOCIAL:443",
            "example.waddle.social",
            "https://example.waddle.social",
            "wss://example.waddle.social/ws",
            true,
            false,
        ),
        (
            "waddle.rawkode.chat",
            "waddle.rawkode.chat",
            "https://waddle.rawkode.chat",
            "wss://waddle.rawkode.chat/ws",
            false,
            true,
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/tenant-info")
                    .header(header::HOST, host_header)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        let info: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(info["tenant_id"].as_str(), Some(expected_tenant));
        assert_eq!(info["xmpp_domain"].as_str(), Some(expected_tenant));
        assert_eq!(info["base_url"].as_str(), Some(expected_base));
        assert_eq!(info["ws_url"].as_str(), Some(expected_ws));
        assert_eq!(
            info["callback_url"].as_str(),
            Some(format!("{expected_base}/api/auth/callback").as_str())
        );
        assert_eq!(
            info["muc_domain"].as_str(),
            Some(format!("muc.{expected_tenant}").as_str())
        );
        assert_eq!(
            info["spaces_jid"].as_str(),
            Some(format!("spaces.{expected_tenant}").as_str())
        );
        assert_eq!(info["owns_alice_example"].as_bool(), Some(owns_alice));
        assert_eq!(info["owns_bob_byo"].as_bool(), Some(owns_bob));
    }

    // 5. CORS: each host allows its own origin only, and domain->base_url resolution.
    for host in [
        "example.waddle.social",
        "waddle.rawkode.chat",
        "next.apps.waddle.chat",
    ] {
        assert!(allows_origin(&resolver, host, &format!("https://{host}")));
        assert!(!allows_origin(&resolver, host, "https://evil.example.com"));
    }
    assert!(!allows_origin(
        &resolver,
        "example.waddle.social",
        "https://waddle.rawkode.chat"
    ));
    assert_eq!(
        resolver
            .tenant_for_account_domain("example.waddle.social")
            .map(|tenant| tenant.base_url_str())
            .as_deref(),
        Some("https://example.waddle.social")
    );
    assert_eq!(
        resolver
            .tenant_for_account_domain("waddle.rawkode.chat")
            .map(|tenant| tenant.base_url_str())
            .as_deref(),
        Some("https://waddle.rawkode.chat")
    );

    // 6. Per-tenant TrustedWebOrigins is the tenant's own origin only.
    let example_trusted = TrustedWebOrigins::tenant_only(
        &Url::parse("https://example.waddle.social").expect("example base url"),
        &[],
    );
    assert!(example_trusted
        .resolve_return_url(Some("https://example.waddle.social/chat"))
        .is_ok());
    assert!(example_trusted
        .resolve_return_url(Some("https://evil.example.com/steal"))
        .is_err());
    assert!(
        example_trusted
            .resolve_return_url(Some("https://next.apps.waddle.chat/"))
            .is_err(),
        "the server's default tenant origin is not trusted by another tenant"
    );
}

#[test]
fn tenant_cors_origins_are_allowed_and_trusted_only_for_that_tenant() {
    let rawkode = TenantManifestSpec {
        cors_origins: vec!["https://rawkode.chat".to_owned()],
        ..manifest("rawkode.chat", &["waddle.rawkode.chat"], &[])
    };
    let resolver = TenantHostResolver::multi_tenant(
        default_fallback_tenant(),
        &[rawkode, manifest("example.waddle.social", &[], &[])],
    )
    .expect("resolver");

    // CORS: the web client origin is allowed for its own tenant only.
    assert!(allows_origin(
        &resolver,
        "waddle.rawkode.chat",
        "https://rawkode.chat"
    ));
    assert!(allows_origin(
        &resolver,
        "waddle.rawkode.chat",
        "https://waddle.rawkode.chat"
    ));
    assert!(!allows_origin(
        &resolver,
        "waddle.rawkode.chat",
        "https://evil.example.com"
    ));
    assert!(
        !allows_origin(&resolver, "example.waddle.social", "https://rawkode.chat"),
        "another tenant's web origin must not get credentialed CORS"
    );

    let table = resolver.snapshot().expect("table");
    let rawkode_tenant = table
        .get_by_host("waddle.rawkode.chat")
        .expect("rawkode host");
    assert_eq!(rawkode_tenant.xmpp_domain.as_str(), "rawkode.chat");
    let example_tenant = table
        .get_by_host("example.waddle.social")
        .expect("example host");

    // Sign-in return URLs: trusted for the declaring tenant only.
    let rawkode_trusted = TrustedWebOrigins::tenant_only(
        &rawkode_tenant.public_base_url,
        &rawkode_tenant.cors_origins,
    );
    assert!(rawkode_trusted
        .resolve_return_url(Some("https://rawkode.chat/rooms"))
        .is_ok());
    let example_trusted = TrustedWebOrigins::tenant_only(
        &example_tenant.public_base_url,
        &example_tenant.cors_origins,
    );
    assert!(example_trusted
        .resolve_return_url(Some("https://rawkode.chat/rooms"))
        .is_err());
}

#[test]
fn tenant_cors_origins_reject_non_origin_entries() {
    for bad in [
        "https://rawkode.chat/path",
        "rawkode.chat",
        "ftp://rawkode.chat",
    ] {
        let spec = TenantManifestSpec {
            cors_origins: vec![bad.to_owned()],
            ..manifest("rawkode.chat", &["waddle.rawkode.chat"], &[])
        };
        assert!(
            TenantHostResolver::multi_tenant(default_fallback_tenant(), &[spec]).is_err(),
            "{bad} must be rejected"
        );
    }
}

#[test]
fn each_tenant_advertises_its_own_gif_proxy_origin() {
    let rawkode = TenantManifestSpec {
        gif_proxy_origin: Some("https://rawkode.chat".to_owned()),
        ..manifest("rawkode.chat", &["waddle.rawkode.chat"], &[])
    };
    let fallback = default_fallback_tenant().with_gif_proxy_origin(Some(
        Url::parse("https://waddle.chat").expect("origin").origin(),
    ));
    let resolver = TenantHostResolver::multi_tenant(
        fallback,
        &[rawkode, manifest("example.waddle.social", &[], &[])],
    )
    .expect("resolver");
    let table = resolver.snapshot().expect("table");

    let origin_of = |host: &str| {
        table
            .get_by_host(host)
            .expect("tenant host")
            .gif_proxy_origin
            .as_ref()
            .map(url::Origin::ascii_serialization)
    };
    assert_eq!(
        origin_of("waddle.rawkode.chat").as_deref(),
        Some("https://rawkode.chat")
    );
    // A tenant that names none is not given another tenant's proxy.
    assert_eq!(origin_of("example.waddle.social"), None);
    // The default tenant's fallback host keeps the server-wide setting.
    assert_eq!(
        origin_of("next.apps.waddle.chat").as_deref(),
        Some("https://waddle.chat")
    );

    for bad in ["https://rawkode.chat/api/giphy", "rawkode.chat"] {
        let spec = TenantManifestSpec {
            gif_proxy_origin: Some(bad.to_owned()),
            ..manifest("rawkode.chat", &["waddle.rawkode.chat"], &[])
        };
        assert!(
            TenantHostResolver::multi_tenant(default_fallback_tenant(), &[spec]).is_err(),
            "{bad} must be rejected"
        );
    }
}

#[tokio::test]
async fn permission_actor_for_tenant_isolates_openfga_stores_per_tenant() {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");

    let config = make_openfga_server_config(openfga.endpoint(), None);

    let (actor_instance, broker_backend) = PermissionActor::from_authz_config_with_broker_backend(
        &config.authz_config(),
        || config.tenancy.resolved_default_tenant_id("waddle.social"),
        &[],
    )
    .await
    .expect("boot OpenFGA permission actor");
    let broker_backend = broker_backend.expect("broker backend");

    let tenant_example = TenantId::parse("example.waddle.social").expect("tenant example");
    let tenant_byo = TenantId::parse("waddle.rawkode.chat").expect("tenant byo");
    let tenant_default = TenantId::parse("waddle.social").expect("tenant default");

    // Provision distinct OpenFGA stores for each tenant.
    broker_backend
        .provision_tenant_store(&tenant_example)
        .await
        .expect("provision example store");
    broker_backend
        .provision_tenant_store(&tenant_byo)
        .await
        .expect("provision byo store");

    let perm_actor = PermissionActor::spawn(actor_instance);
    let subject = Subject::user("alice@example.waddle.social");
    let object = Object::new(ObjectType::Server, "deployment");

    perm_actor
        .ask(ForTenant::new(
            tenant_example.clone(),
            WriteTuple {
                tuple: Tuple::new(object.clone(), Relation::new("owner"), subject.clone()),
            },
        ))
        .await
        .expect("write owner tuple for example tenant");

    let allowed_example = perm_actor
        .ask(ForTenant::new(
            tenant_example,
            CheckPermission {
                subject: subject.clone(),
                permission: Permission::Owner,
                object: object.clone(),
            },
        ))
        .await
        .expect("check example tenant");
    assert!(allowed_example.allowed);

    let allowed_byo = perm_actor
        .ask(ForTenant::new(
            tenant_byo,
            CheckPermission {
                subject: subject.clone(),
                permission: Permission::Owner,
                object: object.clone(),
            },
        ))
        .await
        .expect("check byo tenant");
    assert!(
        !allowed_byo.allowed,
        "owner tuple in example.waddle.social must not leak to waddle.rawkode.chat"
    );

    let allowed_default = perm_actor
        .ask(ForTenant::new(
            tenant_default,
            CheckPermission {
                subject,
                permission: Permission::Owner,
                object,
            },
        ))
        .await
        .expect("check default tenant");
    assert!(
        !allowed_default.allowed,
        "owner tuple in example.waddle.social must not leak to waddle.social"
    );
}

#[tokio::test]
async fn tenants_dir_hot_reload_provisions_before_swap_isolates_conflicts_and_evicts_without_purge()
{
    let temp = TempDir::new().expect("tempdir");
    let tenants_dir = temp.path().join("tenants");
    let turso_dir = temp.path().join("turso");
    std::fs::create_dir_all(&tenants_dir).expect("create tenants dir");
    std::fs::create_dir_all(&turso_dir).expect("create turso dir");

    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start openfga");
    let server_cfg = make_openfga_server_config(openfga.endpoint(), Some(tenants_dir.clone()));
    let (_, broker_backend) = PermissionActor::from_authz_config_with_broker_backend(
        &server_cfg.authz_config(),
        || {
            server_cfg
                .tenancy
                .resolved_default_tenant_id("waddle.social")
        },
        &[],
    )
    .await
    .expect("openfga backend");
    let broker_backend = broker_backend.expect("broker backend");

    // Seed only waddle.social initially.
    std::fs::write(
        tenants_dir.join("waddle.social.json"),
        json!({
            "tenantId": "waddle.social",
            "hostnames": ["waddle.social", "next.apps.waddle.chat"],
            "admins": ["admin@waddle.social"]
        })
        .to_string(),
    )
    .expect("write initial manifest");

    let (initial_digest, initial_manifests) = load_tenant_manifests_with_digest(&tenants_dir)
        .await
        .expect("load initial manifests")
        .expect("manifests present");
    let mut last_digest = Some(initial_digest);
    let default_tid = TenantId::parse("waddle.social").expect("default tid");
    let registry = FactoryProvisioner {
        factory: TenantServicesFactory::new(&turso_dir),
    };
    registry
        .ensure_tenant(&default_tid)
        .await
        .expect("provision default tenant");
    for spec in &initial_manifests {
        registry
            .ensure_tenant(&TenantId::parse(&spec.tenant_id).expect("manifest tenant id"))
            .await
            .expect("provision manifest tenant");
    }
    let resolver = Arc::new(
        TenantHostResolver::multi_tenant(default_fallback_tenant(), &initial_manifests)
            .expect("resolver"),
    );

    // Initially, example.waddle.social is unknown.
    assert!(resolver
        .snapshot()
        .expect("snapshot")
        .get_by_host("example.waddle.social")
        .is_none());

    // Add two new tenants (`example.waddle.social` and `waddle.rawkode.chat`).
    let example_store = broker_backend
        .provision_tenant_store(&TenantId::parse("example.waddle.social").expect("tid"))
        .await
        .expect("provision example store");
    let byo_store = broker_backend
        .provision_tenant_store(&TenantId::parse("waddle.rawkode.chat").expect("tid"))
        .await
        .expect("provision byo store");

    std::fs::write(
        tenants_dir.join("example.waddle.social.json"),
        json!({
            "tenantId": "example.waddle.social",
            "openfgaStoreId": example_store.store_id,
            "openfgaModelId": example_store.model_version,
            "admins": ["alice@example.waddle.social"]
        })
        .to_string(),
    )
    .expect("write example manifest");
    std::fs::write(
        tenants_dir.join("waddle.rawkode.chat.json"),
        json!({
            "tenantId": "waddle.rawkode.chat",
            "hostnames": ["waddle.rawkode.chat"],
            "openfgaStoreId": byo_store.store_id,
            "openfgaModelId": byo_store.model_version,
            "admins": ["bob@waddle.rawkode.chat"]
        })
        .to_string(),
    )
    .expect("write byo manifest");

    let changed = reconcile_tenants_dir_once(
        &tenants_dir,
        &mut last_digest,
        &resolver,
        Some(&registry),
        Some(&broker_backend),
    )
    .await
    .expect("reconcile add");
    assert!(
        matches!(changed, TenantsReloadOutcome::Reloaded { .. }),
        "digest changed so reconcile must swap table, got {changed:?}"
    );
    assert!(resolver
        .snapshot()
        .expect("snapshot")
        .get_by_host("example.waddle.social")
        .is_some());
    assert!(resolver
        .snapshot()
        .expect("snapshot")
        .get_by_host("waddle.rawkode.chat")
        .is_some());
    assert!(
        turso_dir.join("example.waddle.social.db").exists(),
        "Turso DB must be provisioned before swap"
    );
    assert!(
        turso_dir.join("waddle.rawkode.chat.db").exists(),
        "Turso DB must be provisioned before swap"
    );

    // No-op when directory is unchanged.
    let unchanged = reconcile_tenants_dir_once(
        &tenants_dir,
        &mut last_digest,
        &resolver,
        Some(&registry),
        Some(&broker_backend),
    )
    .await
    .expect("reconcile noop");
    assert_eq!(unchanged, TenantsReloadOutcome::Unchanged);

    // A manifest claiming another tenant's hostname disables only itself: the
    // tenant that serves the host keeps it and every other tenant reloads.
    std::fs::write(
        tenants_dir.join("conflict.waddle.social.json"),
        json!({
            "tenantId": "conflict.waddle.social",
            "hostnames": ["example.waddle.social"]
        })
        .to_string(),
    )
    .expect("write conflicting manifest");
    let conflict = reconcile_tenants_dir_once(
        &tenants_dir,
        &mut last_digest,
        &resolver,
        Some(&registry),
        Some(&broker_backend),
    )
    .await
    .expect("a conflicting manifest must not fail the reload");
    assert!(matches!(conflict, TenantsReloadOutcome::Reloaded { .. }));
    let table = resolver.snapshot().expect("snapshot");
    assert_eq!(
        table
            .get_by_host("example.waddle.social")
            .expect("host kept by its tenant")
            .tenant_id
            .as_str(),
        "example.waddle.social"
    );
    assert!(
        !table
            .tenant_ids()
            .contains(&TenantId::parse("conflict.waddle.social").expect("tid")),
        "the squatting tenant is disabled"
    );
    assert!(table.get_by_host("waddle.rawkode.chat").is_some());

    // Remove the conflicting file and remove `waddle.rawkode.chat.json`:
    // routing drops `waddle.rawkode.chat`, evicts it from storage, and
    // preserves `waddle.rawkode.chat.db` on disk (never purges!).
    std::fs::remove_file(tenants_dir.join("conflict.waddle.social.json")).expect("rm conflict");
    std::fs::remove_file(tenants_dir.join("waddle.rawkode.chat.json")).expect("rm byo");
    let removed = reconcile_tenants_dir_once(
        &tenants_dir,
        &mut last_digest,
        &resolver,
        Some(&registry),
        Some(&broker_backend),
    )
    .await
    .expect("reconcile remove");
    assert!(matches!(removed, TenantsReloadOutcome::Reloaded { .. }));
    assert!(resolver
        .snapshot()
        .expect("snapshot")
        .get_by_host("waddle.rawkode.chat")
        .is_none());
    assert!(
        turso_dir.join("waddle.rawkode.chat.db").exists(),
        "hot-reload removal must evict only and NEVER purge tenant DB on disk"
    );
}

#[test]
fn xmpp_open_to_attribute_parses_domain_and_rejects_node_qualified_values() {
    let ok = parse_frame(
        r#"<open xmlns="urn:ietf:params:xml:ns:xmpp-framing" to="example.waddle.social" from="alice@example.waddle.social" version="1.0"/>"#,
    )
    .expect("valid open");
    match ok {
        InboundFrame::Open { from, to } => {
            assert_eq!(
                from,
                Some(BareJid::from_str("alice@example.waddle.social").expect("bare jid"))
            );
            assert_eq!(
                to,
                Some(DomainPart::from_str("example.waddle.social").expect("domain"))
            );
        }
        other => panic!("expected InboundFrame::Open, got {other:?}"),
    }

    let bad_node = parse_frame(
        r#"<open xmlns="urn:ietf:params:xml:ns:xmpp-framing" to="alice@example.waddle.social" version="1.0"/>"#,
    );
    assert!(matches!(bad_node, Err(ParseError::InvalidOpenTo)));

    let bad_upper = parse_frame(
        r#"<open xmlns="urn:ietf:params:xml:ns:xmpp-framing" to="Example.Waddle.Social" version="1.0"/>"#,
    );
    assert!(matches!(bad_upper, Err(ParseError::InvalidOpenTo)));
}

#[tokio::test]
async fn same_oidc_identity_can_sign_into_multiple_tenants_on_sqlite() {
    let db = Database::in_memory("multi-tenant-identity")
        .await
        .expect("in-memory sqlite");
    let db_actor = DbActor::spawn(DbActor::new(db));
    let identity_service = IdentityService::new(db_actor);

    let provider = AuthProviderConfig {
        id: "github".to_owned(),
        display_name: "GitHub".to_owned(),
        kind: AuthProviderKind::Oidc,
        dynamic_client_registration: false,
        client_id: "client".to_owned(),
        client_secret: String::new(),
        token_endpoint_auth_method: AuthProviderTokenEndpointAuthMethod::NoAuthentication,
        require_dpop: false,
        scopes: vec!["openid".to_owned()],
        issuer: Some("https://idp.example.com".to_owned()),
        authorization_endpoint: None,
        token_endpoint: None,
        userinfo_endpoint: None,
        jwks_uri: None,
        subject_claim: "sub".to_owned(),
        username_claim: None,
        email_claim: None,
    };
    let claims = IdentityClaims {
        subject: "user-42".to_owned(),
        issuer: Some("https://idp.example.com".to_owned()),
        preferred_username: Some("rawkode".to_owned()),
        name: Some("Rawkode".to_owned()),
        email: Some("rawkode@example.com".to_owned()),
        email_verified: Some(true),
        avatar_url: None,
        raw_claims: json!({"sub": "user-42", "preferred_username": "rawkode"}),
    };

    let first = identity_service
        .resolve_or_create_user(&provider, &claims, "waddle.social")
        .await
        .expect("sign in on waddle.social");
    let second = identity_service
        .resolve_or_create_user(&provider, &claims, "example.waddle.social")
        .await
        .expect("same OIDC identity signs in on example.waddle.social");
    let third = identity_service
        .resolve_or_create_user(&provider, &claims, "waddle.rawkode.chat")
        .await
        .expect("same OIDC identity signs in on waddle.rawkode.chat");

    assert_eq!(first.user.jid, "rawkode@waddle.social");
    assert_eq!(second.user.jid, "rawkode@example.waddle.social");
    assert_eq!(third.user.jid, "rawkode@waddle.rawkode.chat");

    // Repeat sign-in on each tenant reconciles the exact same tenant account.
    let second_again = identity_service
        .resolve_or_create_user(&provider, &claims, "example.waddle.social")
        .await
        .expect("repeat sign in on example.waddle.social");
    assert_eq!(second_again.user.jid, "rawkode@example.waddle.social");
}

#[tokio::test]
async fn permission_actor_with_tenant_resolver_routes_bare_ops_admits_tenant_privileges_and_is_idempotent(
) {
    let openfga = InProcessOpenFgaServer::start()
        .await
        .expect("start in-process OpenFGA");
    let config = make_openfga_server_config(openfga.endpoint(), None);

    let (actor_instance, broker_backend) = PermissionActor::from_authz_config_with_broker_backend(
        &config.authz_config(),
        || config.tenancy.resolved_default_tenant_id("waddle.social"),
        &[],
    )
    .await
    .expect("boot OpenFGA permission actor");
    let broker_backend = broker_backend.expect("broker backend");

    let tenant_example = TenantId::parse("example.waddle.social").expect("tenant example");
    let tenant_byo = TenantId::parse("waddle.rawkode.chat").expect("tenant byo");
    broker_backend
        .provision_tenant_store(&tenant_example)
        .await
        .expect("provision example store");
    broker_backend
        .provision_tenant_store(&tenant_byo)
        .await
        .expect("provision byo store");

    let resolver = Arc::new(
        TenantHostResolver::multi_tenant(
            default_fallback_tenant(),
            &[
                manifest("waddle.social", &["next.apps.waddle.chat"], &["admin"]),
                manifest("example.waddle.social", &[], &["alice"]),
                manifest("waddle.rawkode.chat", &["waddle.rawkode.chat"], &["bob"]),
            ],
        )
        .expect("resolver"),
    );

    // Build privileged issuance restricted to the default domain (`waddle.social`),
    // mirroring `lifecycle.rs::replica_privileged_issuance`.
    let default_domain =
        waddle_xmpp::identity::CanonicalDomain::parse_canonical("waddle.social").expect("domain");
    let principals = PrincipalPolicy::new(ServedAccountDomains::new([default_domain]), None);
    let policy = IssuancePolicy::for_principals(
        &principals,
        [
            waddle_xmpp::identity::CanonicalDomain::parse_canonical("muc.waddle.social")
                .expect("muc"),
            waddle_xmpp::identity::CanonicalDomain::parse_canonical("spaces.waddle.social")
                .expect("spaces"),
        ],
    )
    .expect("issuance policy");

    let perm_actor = PermissionActor::spawn(
        actor_instance
            .with_tenant_resolver(Arc::clone(&resolver))
            .with_privileged_issuance(policy),
    );

    // 1. Privileged Channel owner write for a non-default tenant succeeds via bare WriteTuple
    //    AND routes automatically to example.waddle.social's OpenFGA store!
    let alice = Subject::user("alice@example.waddle.social");
    let channel = Object::new(ObjectType::Channel, "general@muc.example.waddle.social");
    let owner_tuple = Tuple::new(channel.clone(), Relation::new("owner"), alice.clone());
    perm_actor
        .ask(WriteTuple {
            tuple: owner_tuple.clone(),
        })
        .await
        .expect("first privileged write for non-default tenant");

    // 2. Duplicate WriteTuple (repeat / second-device login) succeeds idempotently!
    perm_actor
        .ask(WriteTuple { tuple: owner_tuple })
        .await
        .expect("duplicate OpenFGA write must succeed idempotently");

    // 3. Bare CheckPermission routes to example.waddle.social's store (allowed),
    //    while explicit check on waddle.rawkode.chat is denied (isolated store!).
    let allowed = perm_actor
        .ask(CheckPermission {
            subject: alice.clone(),
            permission: Permission::Owner,
            object: channel.clone(),
        })
        .await
        .expect("bare check");
    assert!(allowed.allowed);

    let byo_allowed = perm_actor
        .ask(ForTenant::new(
            tenant_byo,
            CheckPermission {
                subject: alice,
                permission: Permission::Owner,
                object: channel.clone(),
            },
        ))
        .await
        .expect("byo check");
    assert!(
        !byo_allowed.allowed,
        "tuple written via bare WriteTuple must land in example.waddle.social store, not waddle.rawkode.chat"
    );

    // 4. Untrusted external domain is STILL rejected with UntrustedPrivilegedSubject!
    let mallory = Subject::user("mallory@evil.example");
    let err = perm_actor
        .ask(WriteTuple {
            tuple: Tuple::new(channel, Relation::new("owner"), mallory),
        })
        .await
        .expect_err("untrusted domain must be refused");
    assert!(matches!(
        err,
        kameo::error::SendError::HandlerError(PermissionError::UntrustedPrivilegedSubject)
    ));
}

#[test]
fn single_tenant_server_trusts_waddle_cors_origins_for_cors_and_return_urls() {
    let trusted = TrustedWebOrigins::try_new(
        "http://localhost:3000",
        Some("https://waddle.chat,http://localhost:4321"),
    )
    .expect("trusted origins");
    let resolver = TenantHostResolver::single_tenant_trusting(
        ResolvedTenant::from_static_defaults(
            TenantId::parse("localhost").expect("tenant id"),
            "http://localhost:3000",
            &Url::parse("ws://localhost:3000/ws").expect("ws url"),
            DomainPart::from_str("localhost").expect("domain"),
            DomainPart::from_str("muc.localhost").expect("muc"),
            BareJid::from_str("spaces.localhost").expect("spaces"),
            waddle_server::server::tenant_admins::TenantAdmins::none(
                &DomainPart::from_str("localhost").expect("domain"),
            ),
        )
        .expect("tenant"),
        &trusted,
    );

    for origin in [
        "https://waddle.chat",
        "http://localhost:4321",
        "http://localhost:3000",
    ] {
        assert!(
            allows_origin(&resolver, "localhost:3000", origin),
            "{origin}"
        );
    }
    assert!(!allows_origin(
        &resolver,
        "localhost:3000",
        "https://evil.example.com"
    ));

    let tenant = resolver.fallback_tenant();
    let origins = TrustedWebOrigins::tenant_only(&tenant.public_base_url, &tenant.cors_origins);
    assert!(origins
        .resolve_return_url(Some("https://waddle.chat/rooms"))
        .is_ok());
    assert!(origins
        .resolve_return_url(Some("https://evil.example.com/"))
        .is_err());
}
