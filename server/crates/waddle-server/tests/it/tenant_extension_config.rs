//! A tenant's plugin instance is configured from its own manifest only:
//! `extensions.modules.<plugin>` carries its `config`, its
//! `configSecretFiles` and the secrets of its provider webhooks. Two tenants
//! running the same plugin never see each other's values, and a webhook
//! signed with one tenant's secret is never accepted for the other.
#![cfg(feature = "test-support")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use jid::DomainPart;
use serde_json::json;
use sha2::Sha256;
use tower::ServiceExt;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::host_tools::DenyingExtensionHostTools;
use waddle_extensions::runtime::DenyingExtensionInferenceHost;
use waddle_extensions::{
    ExtensionCapability, ExtensionConfig, ExtensionLoader, ExtensionModuleConfig, PluginId,
};
use waddle_server::server::tenancy_bootstrap::{
    TenantExtensionModuleSpec, TenantExtensionsPolicySpec, TenantManifestSpec,
    TenantProviderWebhookSpec,
};
use waddle_server::server::tenant_extensions::{
    effective_policy, resolve_tenant_secret_path, tenant_module_configs, ExtensionCommandInstaller,
    TenantExtensionRuntime, TenantExtensions, TenantExtensionsInput, TenantSecretFileError,
};
use waddle_server::test_support::{
    provider_webhook_router, websocket_state_with_tenants_and_extensions,
};
use waddle_xmpp::telemetry::attributes::TenantExtensionsFault;

const A: &str = "a.test";
const B: &str = "b.test";
const C: &str = "c.test";
const FIXTURE: &str = "message-hook-fixture";
const SECRET_A: &str = "tenant-a-webhook-secret";
const SECRET_B: &str = "tenant-b-webhook-secret";

struct NoCommands;

#[async_trait::async_trait]
impl ExtensionCommandInstaller for NoCommands {
    async fn install(&self, _runtime: &TenantExtensionRuntime) {}
}

fn tenant_id(id: &str) -> TenantId {
    TenantId::parse(id).expect("tenant id")
}

fn plugin() -> PluginId {
    PluginId::try_new(FIXTURE).expect("plugin id")
}

/// The secrets root: `<root>/<tenant>/{api-key,webhook}` for each tenant,
/// and a deployment-level file no tenant directory holds.
struct Secrets {
    root: tempfile::TempDir,
}

impl Secrets {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("secrets root");
        for (tenant, secret) in [(A, SECRET_A), (B, SECRET_B)] {
            let dir = root.path().join(tenant);
            std::fs::create_dir_all(&dir).expect("tenant secrets dir");
            std::fs::write(dir.join("api-key"), format!("api-key-of-{tenant}\n")).expect("api key");
            std::fs::write(dir.join("webhook"), format!("{secret}\n")).expect("webhook secret");
        }
        std::fs::create_dir_all(root.path().join(C)).expect("tenant C dir");
        std::fs::create_dir_all(root.path().join("deployment")).expect("deployment dir");
        std::fs::write(
            root.path().join("deployment/catalog-token"),
            "catalog-token\n",
        )
        .expect("catalog token");
        Self { root }
    }

    fn path(&self, tenant: &str, file: &str) -> String {
        self.root
            .path()
            .join(tenant)
            .join(file)
            .to_string_lossy()
            .into_owned()
    }

    fn root(&self) -> PathBuf {
        self.root.path().to_path_buf()
    }
}

fn module_spec(tenant: &str, secrets: &Secrets) -> TenantExtensionModuleSpec {
    TenantExtensionModuleSpec {
        config: json!({ "endpoint": format!("https://{tenant}.example/api") }),
        config_secret_files: BTreeMap::from([(
            "api_key".to_owned(),
            secrets.path(tenant, "api-key"),
        )]),
        provider_room_grants: vec![format!("general@muc.{tenant}")],
        provider_webhooks: BTreeMap::from([(
            "acme".to_owned(),
            TenantProviderWebhookSpec {
                secret_file: secrets.path(tenant, "webhook"),
                event_header: None,
                delivery_header: None,
                signature_header: None,
                signature_prefix: None,
            },
        )]),
    }
}

/// The settings of a tenant whose plugin instance really starts: the fixture
/// component reads its configuration as a number, so it takes no secret
/// files; its webhook secret is the tenant's own.
fn runtime_spec(tenant: &str, secrets: &Secrets) -> TenantExtensionModuleSpec {
    TenantExtensionModuleSpec {
        config: json!(0),
        config_secret_files: BTreeMap::new(),
        ..module_spec(tenant, secrets)
    }
}

fn manifest(tenant: &str, module: Option<TenantExtensionModuleSpec>) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant.to_owned(),
        hostnames: vec![tenant.to_owned()],
        extensions: Some(TenantExtensionsPolicySpec {
            enabled_plugins: vec![FIXTURE.to_owned()],
            modules: module
                .into_iter()
                .map(|module| (FIXTURE.to_owned(), module))
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn input(tenant: &str, manifest: TenantManifestSpec) -> TenantExtensionsInput {
    TenantExtensionsInput {
        tenant_id: tenant_id(tenant),
        account_domain: tenant.parse::<DomainPart>().expect("account domain"),
        muc_domain: format!("muc.{tenant}").parse().expect("MUC domain"),
        extensions_service: format!("extensions.{tenant}").parse().expect("extensions"),
        manifest: Some(manifest),
        deployment_default: false,
    }
}

/// A catalog whose module carries configuration and a secret file of its
/// own, which no tenant with a manifest may receive.
fn catalog(cache: &tempfile::TempDir, secrets: &Secrets) -> ExtensionConfig {
    ExtensionConfig {
        enabled: true,
        cache_dir: cache.path().display().to_string(),
        modules: vec![ExtensionModuleConfig {
            room_observation: None,
            runtime_limits: Default::default(),
            name: FIXTURE.into(),
            namespace: "urn:test:message-hook".into(),
            registry: Default::default(),
            digest: None,
            tag: None,
            config: json!({ "catalog_marker": "catalog-config" }),
            capability_grants: vec![ExtensionCapability::MessageEnrich],
            allowed_http_origins: vec![],
            provider_room_grants: vec!["general@muc.waddle.social".into()],
            config_secret_files: BTreeMap::from([(
                "catalog_token".to_owned(),
                secrets.path("deployment", "catalog-token"),
            )]),
            local_path: Some(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../waddle-extensions/tests/it/fixtures/message_hook.wat")
                    .to_string_lossy()
                    .into_owned(),
            ),
        }],
    }
}

fn registry(cache: &tempfile::TempDir, secrets: &Secrets, with_dir: bool) -> TenantExtensions {
    TenantExtensions::new(
        Arc::new(ExtensionLoader::try_new().expect("loader")),
        catalog(cache, secrets),
        b"server-session-key-of-thirty-two!",
        Arc::new(DenyingExtensionHostTools),
        Arc::new(DenyingExtensionInferenceHost),
        Arc::new(NoCommands),
    )
    .with_tenant_secrets_dir(with_dir.then(|| secrets.root()))
}

// --- Module configuration --------------------------------------------------

/// The module configurations of `tenant` out of the test catalog.
fn configs(
    cache: &tempfile::TempDir,
    secrets: &Secrets,
    tenant: &str,
    spec: TenantManifestSpec,
    with_dir: bool,
) -> anyhow::Result<Vec<ExtensionModuleConfig>> {
    let catalog = catalog(cache, secrets);
    let input = input(tenant, spec);
    let policy = effective_policy(&BTreeSet::from([plugin()]), &input).expect("policy");
    let dir = secrets.root();
    tenant_module_configs(&catalog, &input, &policy, with_dir.then_some(dir.as_path()))
}

#[test]
fn each_tenants_plugin_instance_gets_only_its_own_config() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let a = configs(
        &cache,
        &secrets,
        A,
        manifest(A, Some(module_spec(A, &secrets))),
        true,
    )
    .expect("A's modules");
    let b = configs(
        &cache,
        &secrets,
        B,
        manifest(B, Some(module_spec(B, &secrets))),
        true,
    )
    .expect("B's modules");
    let (a_module, b_module) = (&a[0], &b[0]);
    assert_eq!(
        a_module.config,
        json!({ "endpoint": "https://a.test.example/api" })
    );
    assert_eq!(
        b_module.config,
        json!({ "endpoint": "https://b.test.example/api" })
    );

    // Each instance reads its own tenant's secret file; the catalog's file
    // reaches neither.
    assert_eq!(
        a_module.config_secret_files.keys().collect::<Vec<_>>(),
        ["api_key"]
    );
    assert_eq!(
        b_module.config_secret_files.keys().collect::<Vec<_>>(),
        ["api_key"]
    );
    let a_rendered = serde_json::to_string(a_module).expect("A");
    let b_rendered = serde_json::to_string(b_module).expect("B");
    assert!(a_rendered.contains("/a.test/api-key"), "{a_rendered}");
    assert!(b_rendered.contains("/b.test/api-key"), "{b_rendered}");
    for rendered in [&a_rendered, &b_rendered] {
        assert!(!rendered.contains("catalog-config"), "{rendered}");
        assert!(!rendered.contains("catalog-token"), "{rendered}");
        assert!(!rendered.contains("catalog_token"), "{rendered}");
    }
    assert!(!a_rendered.contains("b.test"), "{a_rendered}");
    assert!(!b_rendered.contains("a.test"), "{b_rendered}");
}

#[test]
fn each_tenants_room_grants_are_its_own_and_never_the_catalogs() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let grants = |tenant: &str| {
        let modules = configs(
            &cache,
            &secrets,
            tenant,
            manifest(tenant, Some(module_spec(tenant, &secrets))),
            true,
        )
        .expect("modules");
        modules[0].provider_room_grants.clone()
    };
    assert_eq!(grants(A), ["general@muc.a.test"]);
    assert_eq!(grants(B), ["general@muc.b.test"]);
    // A tenant that names no grants gets none, not the catalog's.
    let c = configs(&cache, &secrets, C, manifest(C, None), true).expect("C's modules");
    assert!(c[0].provider_room_grants.is_empty());
}

#[test]
fn the_default_tenant_without_a_manifest_keeps_the_catalogs_grants() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let mut default = input(A, manifest(A, None));
    default.manifest = None;
    default.deployment_default = true;
    let policy = effective_policy(&BTreeSet::from([plugin()]), &default).expect("policy");
    let modules = tenant_module_configs(&catalog(&cache, &secrets), &default, &policy, None)
        .expect("modules");
    assert_eq!(
        modules[0].provider_room_grants,
        ["general@muc.waddle.social"]
    );
}

#[test]
fn a_grant_naming_another_tenants_muc_domain_is_rejected() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    for room in [
        "general@muc.a.test",
        "general@muc.waddle.social",
        "muc.b.test",
        "not a jid",
    ] {
        let mut spec = module_spec(B, &secrets);
        spec.provider_room_grants.push(room.to_owned());
        let error = configs(&cache, &secrets, B, manifest(B, Some(spec)), true).expect_err(room);
        assert!(error.to_string().contains("providerRoomGrants"), "{error}");
    }
}

#[test]
fn a_tenant_without_module_settings_inherits_no_catalog_or_peer_config() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let c = configs(&cache, &secrets, C, manifest(C, None), true).expect("C's modules");
    assert!(c[0].config.is_null(), "{:?}", c[0].config);
    assert!(c[0].config_secret_files.is_empty());
}

#[test]
fn settings_of_a_plugin_the_tenant_does_not_run_are_never_applied() {
    let secrets = Secrets::new();
    let mut spec = manifest(A, Some(module_spec(A, &secrets)));
    spec.extensions
        .as_mut()
        .expect("extensions")
        .enabled_plugins
        .clear();
    let policy = effective_policy(&BTreeSet::from([plugin()]), &input(A, spec)).expect("policy");
    assert!(policy.plugins().is_empty());
}

#[test]
fn an_invalid_module_key_disables_that_tenants_extensions() {
    let secrets = Secrets::new();
    let mut spec = manifest(A, Some(module_spec(A, &secrets)));
    spec.extensions
        .as_mut()
        .expect("extensions")
        .modules
        .insert(
            "Not A Plugin!".to_owned(),
            TenantExtensionModuleSpec::default(),
        );
    assert_eq!(
        effective_policy(&BTreeSet::from([plugin()]), &input(A, spec)).err(),
        Some(TenantExtensionsFault::InvalidPluginEntry)
    );
}

#[tokio::test]
async fn a_changed_module_setting_rebuilds_only_that_tenants_runtime() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let extensions = registry(&cache, &secrets, true);
    let a = input(A, manifest(A, Some(runtime_spec(A, &secrets))));
    let b = input(B, manifest(B, Some(runtime_spec(B, &secrets))));
    let (_, errors) = extensions.reconcile(&[a.clone(), b]).await;
    assert!(errors.is_empty(), "{errors:?}");
    let a_before = extensions.runtime(&tenant_id(A)).expect("A");
    let b_before = extensions.runtime(&tenant_id(B)).expect("B");

    // B rotates its webhook secret file.
    std::fs::write(secrets.root().join(B).join("webhook-next"), "rotated\n").expect("rotate");
    let mut rotated = runtime_spec(B, &secrets);
    rotated
        .provider_webhooks
        .get_mut("acme")
        .expect("acme")
        .secret_file = secrets.path(B, "webhook-next");
    let b = input(B, manifest(B, Some(rotated)));
    let (_, errors) = extensions.reconcile(&[a, b]).await;
    assert!(errors.is_empty(), "{errors:?}");
    let a_after = extensions.runtime(&tenant_id(A)).expect("A");
    let b_after = extensions.runtime(&tenant_id(B)).expect("B");
    assert!(Arc::ptr_eq(&a_before, &a_after), "A is untouched");
    assert!(!Arc::ptr_eq(&b_before, &b_after), "B is rebuilt");
    assert!(b_before.live().is_cancelled());
}

// --- Secret files ----------------------------------------------------------

#[test]
fn a_secret_file_must_lie_under_the_tenants_own_directory() {
    let secrets = Secrets::new();
    let root = secrets.root();
    let b = tenant_id(B);
    let own = secrets.path(B, "api-key");
    assert!(resolve_tenant_secret_path(Some(&root), &b, &own).is_ok());
    assert_eq!(
        resolve_tenant_secret_path(Some(&root), &b, &secrets.path(A, "api-key")),
        Err(TenantSecretFileError::OutsideTenantDirectory(
            secrets.path(A, "api-key")
        ))
    );
    assert_eq!(
        resolve_tenant_secret_path(
            Some(&root),
            &b,
            &secrets.path("deployment", "catalog-token")
        ),
        Err(TenantSecretFileError::OutsideTenantDirectory(
            secrets.path("deployment", "catalog-token")
        ))
    );
    let traversal = format!("{}/{B}/../{A}/api-key", root.display());
    assert_eq!(
        resolve_tenant_secret_path(Some(&root), &b, &traversal),
        Err(TenantSecretFileError::NotAbsolute(traversal))
    );
    assert!(matches!(
        resolve_tenant_secret_path(Some(&root), &b, "relative/api-key"),
        Err(TenantSecretFileError::NotAbsolute(_))
    ));
    assert_eq!(
        resolve_tenant_secret_path(None, &b, &own),
        Err(TenantSecretFileError::NoSecretsDir)
    );
}

#[cfg(unix)]
#[test]
fn a_link_in_the_tenants_directory_cannot_reach_another_tenants_secret() {
    let secrets = Secrets::new();
    let root = secrets.root();
    let link = root.join(B).join("stolen");
    std::os::unix::fs::symlink(root.join(A).join("api-key"), &link).expect("symlink");
    let link = link.to_string_lossy().into_owned();
    assert_eq!(
        resolve_tenant_secret_path(Some(&root), &tenant_id(B), &link),
        Err(TenantSecretFileError::OutsideTenantDirectory(link))
    );
}

#[test]
fn a_tenant_naming_another_tenants_config_secret_file_gets_no_modules() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let mut theft = module_spec(B, &secrets);
    theft
        .config_secret_files
        .insert("api_key".to_owned(), secrets.path(A, "api-key"));
    let error = configs(&cache, &secrets, B, manifest(B, Some(theft)), true)
        .expect_err("B may not name A's file");
    assert!(error.to_string().contains("outside this tenant"), "{error}");
}

#[tokio::test]
async fn a_tenant_naming_another_tenants_webhook_secret_gets_no_runtime() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let extensions = registry(&cache, &secrets, true);
    let mut theft = runtime_spec(C, &secrets);
    theft
        .provider_webhooks
        .get_mut("acme")
        .expect("acme")
        .secret_file = secrets.path(A, "webhook");
    let (_, errors) = extensions
        .reconcile(&[
            input(A, manifest(A, Some(runtime_spec(A, &secrets)))),
            input(C, manifest(C, Some(theft))),
        ])
        .await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].tenant_id, tenant_id(C));
    assert!(
        extensions.runtime(&tenant_id(A)).is_some(),
        "A is unaffected"
    );
    assert!(extensions.runtime(&tenant_id(C)).is_none());
}

#[test]
fn without_a_tenant_secrets_directory_no_manifest_names_a_secret_file() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let error = configs(
        &cache,
        &secrets,
        A,
        manifest(A, Some(module_spec(A, &secrets))),
        false,
    )
    .expect_err("no secrets directory");
    assert!(
        error.to_string().contains("WADDLE_TENANT_SECRETS_DIR"),
        "{error}"
    );
    assert!(configs(&cache, &secrets, C, manifest(C, None), false).is_ok());
}

// --- Provider webhooks -----------------------------------------------------

fn signed(secret: &str) -> (String, Vec<u8>) {
    let body = br#"{"action":"completed"}"#.to_vec();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac");
    mac.update(&body);
    let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    (signature, body)
}

async fn deliver(router: &axum::Router, host: &str, secret: &str, delivery: &str) -> StatusCode {
    let (signature, body) = signed(secret);
    let request = Request::post(format!("/webhooks/providers/acme/{FIXTURE}"))
        .header("host", host)
        .header("x-provider-signature-256", signature)
        .header("x-provider-event", "push")
        .header("x-provider-delivery", delivery)
        .body(Body::from(body))
        .expect("request");
    router
        .clone()
        .oneshot(request)
        .await
        .expect("webhook response")
        .status()
}

#[tokio::test]
async fn a_webhook_signed_with_one_tenants_secret_is_never_accepted_for_another() {
    let cache = tempfile::tempdir().expect("cache");
    let secrets = Secrets::new();
    let extensions = Arc::new(registry(&cache, &secrets, true));
    let manifests = [
        manifest(A, Some(runtime_spec(A, &secrets))),
        manifest(B, Some(runtime_spec(B, &secrets))),
        manifest(
            C,
            Some(TenantExtensionModuleSpec {
                config: json!(0),
                ..Default::default()
            }),
        ),
    ];
    let (_, errors) = extensions
        .reconcile(
            &manifests
                .iter()
                .map(|spec| input(&spec.tenant_id, spec.clone()))
                .collect::<Vec<_>>(),
        )
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let state = websocket_state_with_tenants_and_extensions(&manifests, extensions).await;
    let router = provider_webhook_router(state);

    // Each tenant accepts its own secret...
    assert_eq!(
        deliver(&router, A, SECRET_A, "a-own").await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        deliver(&router, B, SECRET_B, "b-own").await,
        StatusCode::ACCEPTED
    );
    // ...and only its own: the same plugin, provider and body, signed with
    // the other tenant's secret, is rejected.
    assert_eq!(
        deliver(&router, A, SECRET_B, "a-with-b").await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        deliver(&router, B, SECRET_A, "b-with-a").await,
        StatusCode::UNAUTHORIZED
    );
    // A tenant whose manifest configures no webhook accepts none, whatever
    // secret signs it.
    assert_eq!(
        deliver(&router, C, SECRET_A, "c-with-a").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        deliver(&router, C, SECRET_B, "c-with-b").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
