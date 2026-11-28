//! Tenant trust boundaries of a multi-tenant server: no tenant is broken by,
//! trusts, or inherits from another tenant or a server-wide default.
//!
//! - A malformed, invalid or conflicting manifest disables only its own
//!   tenant, at boot and on reload.
//! - CORS is decided by the request's own tenant: its hosts and its
//!   manifest `corsOrigins`, never another tenant's or `WADDLE_CORS_ORIGINS`.
//! - Links the server generates for a tenant use that tenant's base URL.
//! - Password sign-in (SCRAM-SHA-256) is offered only on a tenant whose
//!   manifest turns it on (the default tenant follows the server setting).
//!
//! Sign-in return URLs and manifest-only owners are covered next to the
//! auth routes (`server::routes::auth::tenant_provider_tests`).
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::str::FromStr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use jid::{BareJid, DomainPart};
use minidom::Element;
use tempfile::TempDir;
use tower::ServiceExt;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::server::tenancy_bootstrap::{
    load_tenant_manifests_with_digest, ManifestFileError, TenantManifestSpec,
};
use waddle_server::server::tenant_routing::{
    reconcile_tenants_dir_once, resolve_tenant_host, ResolvedTenant, TenantHostResolver,
    TenantRoutingError, TenantsReloadOutcome,
};
use waddle_server::test_support::{
    cors_layer, router, tenant_public_base_url, websocket_state_with_tenants, WebSocketState,
};
use waddle_ws_test_support::WsXmppClient;

const NS_FRAMING: &str = "urn:ietf:params:xml:ns:xmpp-framing";
const NS_SASL: &str = "urn:ietf:params:xml:ns:xmpp-sasl";
const PASSWORD: &str = "correct horse battery staple";

fn tenant_id(raw: &str) -> TenantId {
    TenantId::parse(raw).expect("tenant id")
}

/// The default tenant `waddle.social`, served at `next.apps.waddle.chat`.
fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        tenant_id("waddle.social"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str("waddle.social").expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        vec!["server-owner".to_owned()],
    )
    .expect("default tenant")
}

fn manifest(tenant: &str, hostnames: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant.to_owned(),
        hostnames: hostnames.iter().map(|host| (*host).to_owned()).collect(),
        ..TenantManifestSpec::default()
    }
}

fn served_tenant(resolver: &TenantHostResolver, host: &str) -> Option<String> {
    resolver
        .snapshot()
        .expect("routing table")
        .get_by_host(host)
        .map(|tenant| tenant.tenant_id.as_str().to_owned())
}

fn rejected(resolver: &TenantHostResolver) -> Vec<(String, TenantRoutingError)> {
    let mut rejected: Vec<_> = resolver
        .snapshot()
        .expect("routing table")
        .rejected_tenants()
        .iter()
        .map(|rejected| (rejected.tenant_id.clone(), rejected.error.clone()))
        .collect();
    rejected.sort_by(|a, b| a.0.cmp(&b.0));
    rejected
}

fn write(dir: &std::path::Path, file: &str, contents: &str) {
    std::fs::write(dir.join(file), contents).expect("write manifest");
}

#[test]
fn manifest_fields_parse_in_camel_case_and_unknown_fields_are_ignored() {
    let spec: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": "rawkode.chat",
        "hostnames": ["waddle.rawkode.chat"],
        "corsOrigins": ["https://rawkode.chat"],
        "nativeAuthEnabled": true,
        "registrationEnabled": false,
        "aFieldTheServerDoesNotKnowYet": {"nested": 1}
    }))
    .expect("manifest");
    assert_eq!(spec.native_auth_enabled, Some(true));
    assert_eq!(spec.registration_enabled, Some(false));

    let absent: TenantManifestSpec =
        serde_json::from_value(serde_json::json!({"tenantId": "rawkode.chat"})).expect("manifest");
    assert_eq!(absent.native_auth_enabled, None);
    assert_eq!(absent.registration_enabled, None);
}

#[tokio::test]
async fn a_malformed_manifest_disables_only_its_tenant_at_boot_and_on_reload() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write(
        dir,
        "waddle.social.json",
        r#"{"tenantId":"waddle.social","hostnames":["waddle.social","next.apps.waddle.chat"]}"#,
    );
    write(
        dir,
        "rawkode.chat.json",
        r#"{"tenantId":"rawkode.chat","hostnames":["waddle.rawkode.chat"]}"#,
    );
    write(dir, "example.waddle.social.json", r#"{"tenantId": "#);

    // Boot: the malformed file is reported and the others load.
    let load = load_tenant_manifests_with_digest(dir)
        .await
        .expect("load")
        .expect("directory present");
    assert_eq!(load.manifests.len(), 2);
    let [file] = load.rejected_files.as_slice() else {
        panic!("one rejected file: {:?}", load.rejected_files);
    };
    assert!(file.path.ends_with("example.waddle.social.json"));
    assert!(matches!(file.error, ManifestFileError::Malformed(_)));
    let resolver = TenantHostResolver::multi_tenant(default_tenant(), &load.manifests);
    assert_eq!(
        served_tenant(&resolver, "waddle.rawkode.chat").as_deref(),
        Some("rawkode.chat")
    );
    assert_eq!(
        served_tenant(&resolver, "waddle.social").as_deref(),
        Some("waddle.social")
    );
    assert_eq!(served_tenant(&resolver, "example.waddle.social"), None);

    // Reload: breaking one tenant's manifest disables only that tenant.
    let mut last_digest = Some(load.digest);
    write(
        dir,
        "rawkode.chat.json",
        r#"{"tenantId":"rawkode.chat","hostnames":["waddle.rawkode.chat"],"corsOrigins":["https://rawkode.chat/path"]}"#,
    );
    let outcome = reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
        .await
        .expect("reload");
    assert!(
        matches!(
            outcome,
            TenantsReloadOutcome::Reloaded {
                rejected_count: 2,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(served_tenant(&resolver, "waddle.rawkode.chat"), None);
    assert_eq!(
        served_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
        Some("waddle.social")
    );
    assert!(matches!(
        rejected(&resolver).as_slice(),
        [(tenant, TenantRoutingError::InvalidCorsOrigin { .. })] if tenant == "rawkode.chat"
    ));

    // Fixing both files restores both tenants.
    write(
        dir,
        "rawkode.chat.json",
        r#"{"tenantId":"rawkode.chat","hostnames":["waddle.rawkode.chat"]}"#,
    );
    write(
        dir,
        "example.waddle.social.json",
        r#"{"tenantId":"example.waddle.social"}"#,
    );
    reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
        .await
        .expect("reload");
    assert_eq!(
        served_tenant(&resolver, "waddle.rawkode.chat").as_deref(),
        Some("rawkode.chat")
    );
    assert_eq!(
        served_tenant(&resolver, "example.waddle.social").as_deref(),
        Some("example.waddle.social")
    );
    assert!(rejected(&resolver).is_empty());
}

#[test]
fn a_duplicate_hostname_disables_only_the_conflicting_tenants_at_boot() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("waddle.social", &["waddle.social", "next.apps.waddle.chat"]),
            manifest("a.example", &["shared.example", "a.example"]),
            manifest("b.example", &["shared.example"]),
            manifest("rawkode.chat", &["waddle.rawkode.chat"]),
        ],
    );
    assert_eq!(served_tenant(&resolver, "shared.example"), None);
    assert_eq!(served_tenant(&resolver, "a.example"), None);
    assert_eq!(
        served_tenant(&resolver, "waddle.rawkode.chat").as_deref(),
        Some("rawkode.chat")
    );
    assert_eq!(
        served_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
        Some("waddle.social")
    );
    let rejected = rejected(&resolver);
    assert_eq!(rejected.len(), 2, "{rejected:?}");
    for (tenant, error) in &rejected {
        assert!(
            matches!(error, TenantRoutingError::DuplicateHostname { hostname, .. } if hostname == "shared.example"),
            "{tenant}: {error}"
        );
    }
}

#[test]
fn a_tenant_cannot_claim_a_hostname_another_tenant_owns() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("rawkode.chat", &["waddle.rawkode.chat"]),
            // Another tenant's XMPP domain.
            manifest("squatter.example", &["rawkode.chat"]),
            // The default tenant's own host.
            manifest("usurper.example", &["next.apps.waddle.chat"]),
        ],
    );
    assert_eq!(
        served_tenant(&resolver, "waddle.rawkode.chat").as_deref(),
        Some("rawkode.chat")
    );
    assert_eq!(served_tenant(&resolver, "rawkode.chat"), None);
    assert_eq!(
        served_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
        Some("waddle.social")
    );
    let rejected = rejected(&resolver);
    assert!(
        matches!(
            rejected.as_slice(),
            [
                (squatter, TenantRoutingError::HostnameOfOtherTenant { owner: rawkode, .. }),
                (usurper, TenantRoutingError::HostnameOfOtherTenant { owner: default, .. }),
            ] if squatter == "squatter.example"
                && rawkode.as_str() == "rawkode.chat"
                && usurper == "usurper.example"
                && default.as_str() == "waddle.social"
        ),
        "{rejected:?}"
    );
}

#[test]
fn a_tenant_declared_twice_is_disabled_and_the_others_are_served() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("rawkode.chat", &["waddle.rawkode.chat"]),
            manifest("rawkode.chat", &["other.rawkode.chat"]),
            manifest("example.waddle.social", &[]),
        ],
    );
    assert_eq!(served_tenant(&resolver, "waddle.rawkode.chat"), None);
    assert_eq!(served_tenant(&resolver, "other.rawkode.chat"), None);
    assert_eq!(
        served_tenant(&resolver, "example.waddle.social").as_deref(),
        Some("example.waddle.social")
    );
    assert!(rejected(&resolver)
        .iter()
        .all(|(_, error)| matches!(error, TenantRoutingError::DuplicateTenant { .. })));
}

#[tokio::test]
async fn on_reload_a_newcomer_claiming_a_served_hostname_is_disabled_alone() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write(
        dir,
        "a.example.json",
        r#"{"tenantId":"a.example","hostnames":["shared.example"]}"#,
    );
    let load = load_tenant_manifests_with_digest(dir)
        .await
        .expect("load")
        .expect("directory present");
    let resolver = TenantHostResolver::multi_tenant(default_tenant(), &load.manifests);
    let mut last_digest = Some(load.digest);

    write(
        dir,
        "b.example.json",
        r#"{"tenantId":"b.example","hostnames":["shared.example","b.example"]}"#,
    );
    reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
        .await
        .expect("reload");
    assert_eq!(
        served_tenant(&resolver, "shared.example").as_deref(),
        Some("a.example"),
        "the tenant already serving the host keeps it"
    );
    assert_eq!(served_tenant(&resolver, "b.example"), None);
    assert!(matches!(
        rejected(&resolver).as_slice(),
        [(tenant, TenantRoutingError::HostnameOfOtherTenant { .. })] if tenant == "b.example"
    ));
}

#[tokio::test]
async fn a_tenant_that_cannot_be_provisioned_is_disabled_alone() {
    let resolver = TenantHostResolver::multi_tenant(default_tenant(), &[]);
    let manifests = [
        manifest("rawkode.chat", &["waddle.rawkode.chat"]),
        manifest("broken.example", &[]),
    ];
    let table = resolver
        .build_provisioned_table(&manifests, |tenant, _| async move {
            if tenant.as_str() == "broken.example" {
                Err("store unavailable".to_owned())
            } else {
                Ok(())
            }
        })
        .await;
    assert!(table.get_by_host("waddle.rawkode.chat").is_some());
    assert!(table.get_by_host("broken.example").is_none());
    assert!(table.get_by_host("next.apps.waddle.chat").is_some());
    assert!(matches!(
        table.rejected_tenants(),
        [rejected] if matches!(rejected.error, TenantRoutingError::ProvisioningFailed { .. })
    ));
}

/// A CORS preflight for a `POST` to `host` from `origin`, answered by a
/// router behind the production CORS layer; returns the
/// `Access-Control-Allow-Origin` it grants.
async fn preflight(app: &Router, host: &str, origin: &str) -> Option<HeaderValue> {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/auth/session")
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .cloned()
}

#[tokio::test]
async fn cors_trusts_only_the_request_tenants_origins() {
    let resolver = Arc::new(TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("waddle.social", &["waddle.social", "next.apps.waddle.chat"]),
            TenantManifestSpec {
                cors_origins: vec!["https://rawkode.chat".to_owned()],
                ..manifest("rawkode.chat", &["waddle.rawkode.chat"])
            },
            manifest("example.waddle.social", &[]),
        ],
    ));
    // `WADDLE_CORS_ORIGINS` is set, as the operator sets it; a multi-tenant
    // server ignores it.
    let app = Router::new()
        .route("/api/auth/session", get(|| async { StatusCode::OK }))
        .layer(cors_layer(
            Arc::clone(&resolver),
            Some("https://waddle.chat"),
        ));

    // Tenant A's web origin is allowed on A's host and refused on B's.
    assert_eq!(
        preflight(&app, "waddle.rawkode.chat", "https://rawkode.chat").await,
        Some(HeaderValue::from_static("https://rawkode.chat"))
    );
    for host in ["example.waddle.social", "next.apps.waddle.chat"] {
        assert_eq!(
            preflight(&app, host, "https://rawkode.chat").await,
            None,
            "rawkode.chat's web origin must be refused on {host}"
        );
    }
    // A tenant's own hosts trust each other, never another tenant's.
    assert_eq!(
        preflight(&app, "waddle.social", "https://next.apps.waddle.chat").await,
        Some(HeaderValue::from_static("https://next.apps.waddle.chat"))
    );
    assert_eq!(
        preflight(&app, "waddle.rawkode.chat", "https://example.waddle.social").await,
        None
    );
    // The server-wide list, an unknown origin and an unknown host trust
    // nothing: CORS is never permissive.
    for (host, origin) in [
        ("next.apps.waddle.chat", "https://waddle.chat"),
        ("waddle.rawkode.chat", "https://waddle.chat"),
        ("waddle.rawkode.chat", "https://attacker.example"),
        ("attacker.example", "https://attacker.example"),
        ("waddle.rawkode.chat", "null"),
    ] {
        assert_eq!(
            preflight(&app, host, origin).await,
            None,
            "{origin} must be refused on {host}"
        );
    }

    // Without `WADDLE_CORS_ORIGINS` a multi-tenant server is still strict.
    let unset = Router::new()
        .route("/api/auth/session", get(|| async { StatusCode::OK }))
        .layer(cors_layer(Arc::clone(&resolver), None));
    assert_eq!(
        preflight(&unset, "waddle.rawkode.chat", "https://attacker.example").await,
        None
    );
    assert_eq!(
        preflight(&unset, "waddle.rawkode.chat", "https://rawkode.chat").await,
        Some(HeaderValue::from_static("https://rawkode.chat"))
    );
}

fn tenant(tenant: &str, host: &str, native_auth: Option<bool>) -> TenantManifestSpec {
    TenantManifestSpec {
        native_auth_enabled: native_auth,
        ..manifest(tenant, &[host])
    }
}

#[tokio::test]
async fn generated_links_use_the_tenants_own_base_url() {
    // The fixture's default tenant is `example.com`, at `http://example.com`.
    let state = websocket_state_with_tenants(&[
        tenant("example.com", "example.com", None),
        tenant("rawkode.chat", "waddle.rawkode.chat", None),
    ])
    .await;
    for (domain, expected) in [
        ("rawkode.chat", "https://waddle.rawkode.chat"),
        ("muc.rawkode.chat", "https://waddle.rawkode.chat"),
        ("example.com", "http://example.com"),
        ("muc.example.com", "http://example.com"),
    ] {
        assert_eq!(tenant_public_base_url(&state, domain), expected, "{domain}");
    }
}

struct Server {
    state: Arc<WebSocketState>,
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(manifests: &[TenantManifestSpec]) -> Self {
        let state = websocket_state_with_tenants(manifests).await;
        let resolver = Arc::clone(&state.deps.app_state.tenant_resolver);
        let app = router(Arc::clone(&state)).layer(axum::middleware::from_fn_with_state(
            resolver,
            resolve_tenant_host,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            state,
            url: format!("ws://{address}/ws"),
            task,
        }
    }

    /// The stream features `host` offers before authentication, and the
    /// client still connected to it.
    async fn features(&self, host: &str, domain: &str) -> (WsXmppClient, Element) {
        let mut client = WsXmppClient::connect_with_host(&self.url, host)
            .await
            .expect("connect");
        let open = Element::builder("open", NS_FRAMING)
            .attr(attr!("to"), domain)
            .attr(attr!("version"), "1.0")
            .build();
        client.send(&String::from(&open)).await.expect("open");
        let _open = client.recv().await.expect("open answer");
        let features = client
            .recv()
            .await
            .expect("features")
            .parse::<Element>()
            .expect("features element");
        (client, features)
    }
}

fn offers(features: &Element, mechanism: &str) -> bool {
    features
        .get_child("mechanisms", NS_SASL)
        .is_some_and(|mechanisms| {
            mechanisms
                .children()
                .any(|child| child.name() == "mechanism" && child.text() == mechanism)
        })
}

#[tokio::test]
async fn password_sign_in_is_offered_only_where_the_tenant_turns_it_on() {
    let server = Server::start(&[
        // The default tenant follows the server's setting (on).
        tenant("example.com", "example.com", None),
        // Any other tenant has it off unless its manifest turns it on.
        tenant("rawkode.chat", "waddle.rawkode.chat", None),
        tenant("other.test", "other.test", Some(true)),
    ])
    .await;

    for (host, domain, expected) in [
        ("example.com", "example.com", true),
        ("waddle.rawkode.chat", "rawkode.chat", false),
        ("other.test", "other.test", true),
    ] {
        let (_, features) = server.features(host, domain).await;
        assert_eq!(
            offers(&features, "SCRAM-SHA-256"),
            expected,
            "{host}: {features:?}"
        );
        assert!(offers(&features, "OAUTHBEARER"), "{host}: {features:?}");
    }

    // A password is refused on the tenant without password sign-in, even
    // for an account with one.
    NativeUserStore::new(server.state.deps.app_state.db_pool.global_actor().clone())
        .register(RegisterRequest {
            username: "rawkode".to_owned(),
            domain: "rawkode.chat".to_owned(),
            password: PASSWORD.to_owned(),
            email: None,
        })
        .await
        .expect("register account");
    let (mut client, _) = server.features("waddle.rawkode.chat", "rawkode.chat").await;
    let auth = Element::builder("auth", NS_SASL)
        .attr(attr!("mechanism"), "SCRAM-SHA-256")
        .append("biwsbj1yYXdrb2RlLHI9bm9uY2U=")
        .build();
    client.send(&String::from(&auth)).await.expect("auth");
    let failure = client
        .recv()
        .await
        .expect("answer")
        .parse::<Element>()
        .expect("answer element");
    assert!(failure.is("failure", NS_SASL), "{failure:?}");
    assert!(
        failure.get_child("invalid-mechanism", NS_SASL).is_some(),
        "{failure:?}"
    );
    assert!(
        WsXmppClient::connect_and_auth_with_host(
            &server.url,
            "waddle.rawkode.chat",
            "rawkode.chat",
            "rawkode",
            PASSWORD,
            "web",
        )
        .await
        .is_err(),
        "password sign-in must fail on rawkode.chat"
    );
}

#[test]
fn a_default_tenant_manifest_can_turn_password_sign_in_off() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[TenantManifestSpec {
            native_auth_enabled: Some(false),
            ..manifest("waddle.social", &["waddle.social"])
        }],
    );
    let table = resolver.snapshot().expect("routing table");
    for host in ["waddle.social", "next.apps.waddle.chat"] {
        let tenant = table.get_by_host(host).expect("default tenant host");
        assert!(!tenant.native_auth_enabled, "{host}");
        assert!(!tenant.registration_enabled, "{host}");
        assert!(
            tenant.owners.is_empty(),
            "{host}: owners come only from the manifest"
        );
    }
}
