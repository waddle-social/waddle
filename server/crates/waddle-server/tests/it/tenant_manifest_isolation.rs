//! One tenant's manifest never takes another tenant down: each manifest is
//! read, validated and routed on its own, at boot and on `WADDLE_TENANTS_DIR`
//! reload, and who owns a hostname never depends on file order or restarts.

use std::collections::BTreeMap;
use std::str::FromStr;

use axum::http::{header, HeaderMap};
use jid::{BareJid, DomainPart};
use serde_json::json;
use tempfile::TempDir;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::config::{LineageConfig, StorageConfig};
use waddle_server::server::tenancy_bootstrap::{
    extract_openfga_store_refs, load_tenant_manifest_set, load_tenant_manifests_with_digest,
    TenantManifestSpec,
};
use waddle_server::server::tenant_routing::{
    reconcile_tenants_dir_once, ResolvedTenant, TenantHostResolver, TenantRoutingError,
    TenantStorageProvisioner, TenantsReloadOutcome,
};
use waddle_server::server::tenant_services::TenantServicesFactory;
use waddle_server::server::tenant_storage::TenantStorage;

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

fn manifest(tenant_id: &str, hostnames: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins: vec![format!("admin@{tenant_id}")],
        placement_mode: None,
        hostnames: hostnames.iter().map(|h| (*h).to_owned()).collect(),
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: Default::default(),
        rooms: None,
        ..Default::default()
    }
}

fn host_tenant(resolver: &TenantHostResolver, host: &str) -> Option<String> {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, host.parse().expect("host header"));
    resolver
        .resolve_request(&headers, &"/".parse().expect("uri"))
        .ok()
        .map(|tenant| tenant.tenant_id.to_string())
}

/// Every host of `hosts` mapped to the tenant that serves it.
fn routing(resolver: &TenantHostResolver, hosts: &[&str]) -> BTreeMap<String, Option<String>> {
    hosts
        .iter()
        .map(|host| ((*host).to_owned(), host_tenant(resolver, host)))
        .collect()
}

fn write_manifest(dir: &std::path::Path, file: &str, body: &str) {
    std::fs::write(dir.join(file), body).expect("write manifest");
}

fn permutations(manifests: &[TenantManifestSpec]) -> Vec<Vec<TenantManifestSpec>> {
    fn go(
        rest: &mut Vec<TenantManifestSpec>,
        current: &mut Vec<TenantManifestSpec>,
        out: &mut Vec<Vec<TenantManifestSpec>>,
    ) {
        if rest.is_empty() {
            out.push(current.clone());
            return;
        }
        for i in 0..rest.len() {
            let item = rest.remove(i);
            current.push(item.clone());
            go(rest, current, out);
            current.pop();
            rest.insert(i, item);
        }
    }
    let mut out = Vec::new();
    go(&mut manifests.to_vec(), &mut Vec::new(), &mut out);
    out
}

#[tokio::test]
async fn a_malformed_manifest_file_disables_only_its_own_tenant() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "good.example.json",
        &json!({"tenantId": "good.example", "admins": ["admin@good.example"], "hostnames": ["chat.good.example"]}).to_string(),
    );
    write_manifest(dir, "broken.example.json", "{ this is not json");
    write_manifest(
        dir,
        "bad-id.json",
        &json!({"tenantId": "Not A Tenant!", "hostnames": ["x.example"]}).to_string(),
    );
    write_manifest(
        dir,
        "wrong-shape.json",
        &json!({"hostnames": ["y.example"]}).to_string(),
    );

    let set = load_tenant_manifest_set(dir)
        .await
        .expect("a bad manifest must not fail the load")
        .expect("manifests present");
    let ids: Vec<&str> = set.manifests.iter().map(|m| m.tenant_id.as_str()).collect();
    assert_eq!(ids, vec!["good.example"]);
    let mut hints: Vec<&str> = set
        .rejected_files
        .iter()
        .map(|file| file.tenant_hint.as_str())
        .collect();
    hints.sort_unstable();
    assert_eq!(
        hints,
        vec!["Not A Tenant!", "broken.example", "wrong-shape"]
    );

    // The digest covers the rejected files: fixing one triggers a reload.
    write_manifest(
        dir,
        "broken.example.json",
        &json!({"tenantId": "broken.example", "admins": ["admin@broken.example"]}).to_string(),
    );
    let (fixed_digest, fixed) = load_tenant_manifests_with_digest(dir)
        .await
        .expect("load")
        .expect("manifests present");
    assert_ne!(set.digest, fixed_digest);
    assert!(fixed.iter().any(|m| m.tenant_id == "broken.example"));
}

#[tokio::test]
async fn a_manifest_without_admins_is_rejected_as_malformed() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "no-admins.example.json",
        &json!({"tenantId": "no-admins.example", "hostnames": ["no-admins.example"]}).to_string(),
    );
    write_manifest(
        dir,
        "good.example.json",
        &json!({"tenantId": "good.example", "admins": ["admin@good.example"]}).to_string(),
    );
    let set = load_tenant_manifest_set(dir)
        .await
        .expect("a bad manifest must not fail the load")
        .expect("manifests present");
    let ids: Vec<&str> = set.manifests.iter().map(|m| m.tenant_id.as_str()).collect();
    assert_eq!(ids, vec!["good.example"]);
    let hints: Vec<&str> = set
        .rejected_files
        .iter()
        .map(|file| file.tenant_hint.as_str())
        .collect();
    assert_eq!(hints, vec!["no-admins.example"]);
}

#[test]
fn a_manifest_whose_admins_are_not_canonical_account_jids_is_left_out() {
    for bad in [
        "admin",
        "Admin@bad.example",
        "admin@bad.example/phone",
        "admin@bad.example.",
        "admin@muc.bad.example",
        "admin@spaces.bad.example",
    ] {
        let mut broken = manifest("bad.example", &["bad.example"]);
        broken.admins = vec![bad.to_owned()];
        let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
            default_tenant(),
            &[manifest("good.example", &["good.example"]), broken],
        );
        let rejected_ids: Vec<&str> = rejected.iter().map(|r| r.tenant_id.as_str()).collect();
        assert_eq!(rejected_ids, vec!["bad.example"], "{bad:?} must be refused");
        assert!(
            matches!(rejected[0].error, TenantRoutingError::InvalidAdmins { .. }),
            "{bad:?}: {}",
            rejected[0].error
        );
        assert_eq!(
            host_tenant(&resolver, "good.example").as_deref(),
            Some("good.example")
        );
    }

    // An account of another domain is accepted as read: whether its home is
    // a tenant this server hosts is decided when the admin is asked about.
    let mut cohosted = manifest("cohosted.example", &["cohosted.example"]);
    cohosted.admins = vec!["admin@good.example".to_owned()];
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[manifest("good.example", &["good.example"]), cohosted],
    );
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(
        host_tenant(&resolver, "cohosted.example").as_deref(),
        Some("cohosted.example")
    );

    let mut twice = manifest("twice.example", &["twice.example"]);
    twice.admins = vec!["a@twice.example".to_owned(), "a@twice.example".to_owned()];
    let (_, rejected) = TenantHostResolver::multi_tenant_isolated(default_tenant(), &[twice]);
    assert!(matches!(
        rejected[0].error,
        TenantRoutingError::InvalidAdmins { .. }
    ));
}

#[test]
fn an_invalid_manifest_is_left_out_without_failing_the_others() {
    let mut bad_cors = manifest("bad-cors.example", &["bad-cors.example"]);
    bad_cors.cors_origins = vec!["https://evil.example/path".to_owned()];
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            manifest("good.example", &["chat.good.example"]),
            bad_cors,
            manifest("bad host.example", &["bad host.example"]),
        ],
    );

    let rejected_ids: Vec<&str> = rejected.iter().map(|r| r.tenant_id.as_str()).collect();
    assert_eq!(rejected_ids, vec!["bad-cors.example", "bad host.example"]);
    assert_eq!(
        host_tenant(&resolver, "chat.good.example").as_deref(),
        Some("good.example")
    );
    assert_eq!(host_tenant(&resolver, "bad-cors.example"), None);
    // The default tenant is unaffected.
    assert_eq!(
        host_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
        Some("waddle.social")
    );
}

#[test]
fn a_tenant_declared_twice_is_left_out_whichever_manifest_comes_first() {
    let manifests = [
        manifest("acme.example", &["a.acme.example"]),
        manifest("acme.example", &["b.acme.example"]),
        manifest("other.example", &["other.example"]),
    ];
    for order in permutations(&manifests) {
        let (resolver, rejected) =
            TenantHostResolver::multi_tenant_isolated(default_tenant(), &order);
        assert_eq!(rejected.len(), 2);
        assert!(rejected
            .iter()
            .all(|r| matches!(r.error, TenantRoutingError::DuplicateTenant { .. })));
        assert_eq!(host_tenant(&resolver, "a.acme.example"), None);
        assert_eq!(host_tenant(&resolver, "b.acme.example"), None);
        assert_eq!(
            host_tenant(&resolver, "other.example").as_deref(),
            Some("other.example")
        );
    }
}

#[test]
fn a_tenant_cannot_squat_another_tenants_hostname() {
    // A tenant keeps its own id's host and the default tenant keeps its own
    // hosts, whichever order the manifests are read in.
    let manifests = [
        manifest("victim.example", &[]),
        manifest("squatter.example", &["victim.example"]),
        manifest("hijacker.example", &["next.apps.waddle.chat"]),
        manifest("xmpp.example", &["waddle.social"]),
    ];
    for order in permutations(&manifests) {
        let (resolver, rejected) =
            TenantHostResolver::multi_tenant_isolated(default_tenant(), &order);

        let mut rejected_ids: Vec<&str> = rejected.iter().map(|r| r.tenant_id.as_str()).collect();
        rejected_ids.sort_unstable();
        assert_eq!(
            rejected_ids,
            vec!["hijacker.example", "squatter.example", "xmpp.example"]
        );
        assert!(rejected
            .iter()
            .all(|r| matches!(r.error, TenantRoutingError::HostnameOfOtherTenant { .. })));
        assert_eq!(
            host_tenant(&resolver, "victim.example").as_deref(),
            Some("victim.example")
        );
        assert_eq!(
            host_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
            Some("waddle.social")
        );
    }
}

#[test]
fn a_hostname_claimed_by_two_tenants_goes_to_neither_in_any_order() {
    let manifests = [
        manifest("aaa.example", &["aaa.example", "shared.example"]),
        manifest("zulu.example", &["zulu.example", "shared.example"]),
        manifest("only-shared.example", &["shared.example"]),
    ];
    let mut seen = Vec::new();
    for order in permutations(&manifests) {
        let (resolver, rejected) =
            TenantHostResolver::multi_tenant_isolated(default_tenant(), &order);
        seen.push(routing(
            &resolver,
            &[
                "aaa.example",
                "zulu.example",
                "shared.example",
                "only-shared.example",
            ],
        ));
        // The tenants keep their own hosts; the contested one is nobody's;
        // a tenant left with no hostname is disabled.
        assert_eq!(host_tenant(&resolver, "shared.example"), None);
        let disabled: Vec<&str> = rejected
            .iter()
            .filter(|r| r.disabled)
            .map(|r| r.tenant_id.as_str())
            .collect();
        assert_eq!(disabled, vec!["only-shared.example"]);
        assert_eq!(rejected.len(), 3, "one rejection per lost hostname");
        assert!(rejected
            .iter()
            .all(|r| matches!(r.error, TenantRoutingError::DuplicateHostname { .. })));
    }
    assert!(
        seen.windows(2).all(|pair| pair[0] == pair[1]),
        "the same manifests route the same way in every order (a restart reads them in file order)"
    );
    assert_eq!(seen[0]["aaa.example"].as_deref(), Some("aaa.example"));
    assert_eq!(seen[0]["zulu.example"].as_deref(), Some("zulu.example"));
}

#[test]
fn a_serving_tenant_cannot_add_another_serving_tenants_hostname() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("m.example", &["m.example"]),
            manifest("v.example", &["v.example", "shared.v.example"]),
        ],
    )
    .expect("resolver");
    assert_eq!(
        host_tenant(&resolver, "shared.v.example").as_deref(),
        Some("v.example")
    );

    // M now also claims V's hosts, one of them V's own id.
    let reloaded = [
        manifest("m.example", &["m.example", "v.example", "shared.v.example"]),
        manifest("v.example", &["v.example", "shared.v.example"]),
    ];
    for order in permutations(&reloaded) {
        let (table, rejected) = resolver.build_table_isolated(&order);
        // V's id host stays V's; the host both claim is nobody's.
        assert_eq!(
            table.get_by_host("v.example").map(|t| t.tenant_id.as_str()),
            Some("v.example")
        );
        assert!(table.get_by_host("shared.v.example").is_none());
        assert_eq!(
            table.get_by_host("m.example").map(|t| t.tenant_id.as_str()),
            Some("m.example")
        );
        assert!(rejected.iter().all(|r| !r.disabled));
    }
}

#[test]
fn the_default_tenants_own_manifest_wins_its_hosts_and_a_rejected_one_is_reported() {
    let mut default_manifest = manifest("waddle.social", &["next.apps.waddle.chat"]);
    default_manifest.admins = vec!["admin@waddle.social".to_owned()];
    let manifests = [
        manifest("hijacker.example", &["next.apps.waddle.chat"]),
        default_manifest.clone(),
    ];
    for order in permutations(&manifests) {
        let (resolver, rejected) =
            TenantHostResolver::multi_tenant_isolated(default_tenant(), &order);
        assert!(resolver.default_tenant_rejection(&rejected).is_none());
        assert_eq!(
            host_tenant(&resolver, "next.apps.waddle.chat").as_deref(),
            Some("waddle.social")
        );
        // The default tenant's own manifest is the one that routes the host.
        assert_eq!(
            resolver
                .snapshot()
                .expect("snapshot")
                .accepted_manifests()
                .iter()
                .map(|m| m.tenant_id.as_str())
                .collect::<Vec<_>>(),
            vec!["waddle.social"]
        );
    }

    let mut broken = default_manifest;
    broken.cors_origins = vec!["https://evil.example/path".to_owned()];
    let (resolver, rejected) =
        TenantHostResolver::multi_tenant_isolated(default_tenant(), &[broken]);
    assert!(resolver.default_tenant_rejection(&rejected).is_some());

    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            manifest("waddle.social", &["waddle.social"]),
            manifest("waddle.social", &[]),
        ],
    );
    assert!(
        resolver.default_tenant_rejection(&rejected).is_some(),
        "a default tenant declared twice is rejected"
    );
}

#[tokio::test]
async fn a_malformed_default_tenant_file_is_reported_as_the_default_tenants() {
    let temp = TempDir::new().expect("tempdir");
    write_manifest(temp.path(), "waddle.social.json", "{ not json");
    let set = load_tenant_manifest_set(temp.path())
        .await
        .expect("load")
        .expect("present");
    let (resolver, _) = TenantHostResolver::multi_tenant_isolated(default_tenant(), &set.manifests);
    assert!(resolver
        .default_tenant_file_rejection(&set.rejected_files)
        .is_some());
}

#[test]
fn only_accepted_manifests_contribute_openfga_store_refs() {
    let with_store = |tenant_id: &str, hosts: &[&str], store: &str| {
        let mut spec = manifest(tenant_id, hosts);
        spec.openfga_store_id = Some(store.to_owned());
        spec.openfga_model_id = Some("model".to_owned());
        spec
    };
    let mut bad_cors = with_store("bad-cors.example", &["bad-cors.example"], "store-bad");
    bad_cors.cors_origins = vec!["https://evil.example/path".to_owned()];
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            with_store("good.example", &["good.example"], "store-good"),
            bad_cors,
            // Repoints the default tenant's store, but squats its host.
            with_store(
                "squatter.example",
                &["next.apps.waddle.chat"],
                "store-squat",
            ),
            // The same tenant declared twice, each with its own store.
            with_store("dup.example", &["a.dup.example"], "store-dup-1"),
            with_store("dup.example", &["b.dup.example"], "store-dup-2"),
            // A manifest for the default tenant id that is itself invalid.
            {
                let mut spec = with_store("waddle.social", &["waddle.social"], "store-default");
                spec.cors_origins = vec!["nope".to_owned()];
                spec
            },
        ],
    );
    assert!(resolver.default_tenant_rejection(&rejected).is_some());

    let refs =
        extract_openfga_store_refs(&resolver.snapshot().expect("snapshot").accepted_manifests())
            .expect("refs");
    let registered: Vec<(&str, &str)> = refs
        .iter()
        .map(|r| (r.tenant_id.as_str(), r.store_id.as_str()))
        .collect();
    assert_eq!(registered, vec![("good.example", "store-good")]);
}

#[test]
fn ownership_does_not_depend_on_what_is_serving_now() {
    // After a restart nothing is serving; the outcome is the same as on a
    // reload with the tenants already serving.
    let manifests = [
        manifest("m.example", &["m.example", "shared.example"]),
        manifest("v.example", &["v.example", "shared.example"]),
    ];
    let (cold, _) = TenantHostResolver::multi_tenant_isolated(default_tenant(), &manifests);
    let warm = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[manifest("v.example", &["v.example", "shared.example"])],
    )
    .expect("resolver");
    let (warm_table, _) = warm.build_table_isolated(&manifests);
    let hosts = ["m.example", "v.example", "shared.example"];
    let cold_routing = routing(&cold, &hosts);
    let warm_routing: BTreeMap<String, Option<String>> = hosts
        .iter()
        .map(|h| {
            (
                (*h).to_owned(),
                warm_table.get_by_host(h).map(|t| t.tenant_id.to_string()),
            )
        })
        .collect();
    assert_eq!(cold_routing, warm_routing);
}

/// Provisions each tenant's database through the production
/// `TenantServicesFactory` (`<data_dir>/<tenant>.db`); eviction releases
/// nothing and never purges a file.
struct FactoryProvisioner {
    factory: TenantServicesFactory,
}

#[async_trait::async_trait]
impl TenantStorageProvisioner for FactoryProvisioner {
    async fn ensure_tenant(&self, tenant: &ResolvedTenant) -> anyhow::Result<()> {
        self.factory.open(&tenant.tenant_id).await?;
        Ok(())
    }

    async fn evict_tenant(&self, _tenant_id: &TenantId) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A tenant whose store cannot be created: its database path is a directory.
fn poison_store(turso_dir: &std::path::Path, tenant: &str) {
    let path = turso_dir.join(format!("{tenant}.db"));
    if path.is_dir() {
        std::fs::remove_dir_all(&path).expect("clear store");
    } else if path.exists() {
        std::fs::remove_file(&path).expect("clear store");
    }
    std::fs::create_dir_all(path).expect("poison store");
}

#[tokio::test]
async fn boot_opens_only_accepted_tenants_and_a_failing_one_disables_only_itself() {
    let temp = TempDir::new().expect("tempdir");
    let turso_dir = temp.path().join("turso");
    std::fs::create_dir_all(&turso_dir).expect("turso dir");
    poison_store(&turso_dir, "poisoned.example");

    let manifests = [
        manifest("good.example", &["good.example"]),
        manifest("poisoned.example", &["poisoned.example"]),
        manifest("squatter.example", &["good.example"]),
    ];
    // Routing is validated first: the squatter is never provisioned.
    let (accepting, _) = TenantHostResolver::multi_tenant_isolated(default_tenant(), &manifests);
    let accepted = accepting.snapshot().expect("snapshot").accepted_manifests();
    let accepted_ids: Vec<&str> = accepted.iter().map(|m| m.tenant_id.as_str()).collect();
    assert_eq!(accepted_ids, vec!["good.example", "poisoned.example"]);

    let lineage = LineageConfig::from_vars([
        (
            "WADDLE_DEPLOYMENT_UUID",
            "9b2f4f6e-6a3c-4c5e-9d0a-2f6c1d7e8a90",
        ),
        ("WADDLE_DB_LINEAGE_ACTION", "enroll"),
    ])
    .expect("lineage config");
    let storage = TenantStorage::open(
        &StorageConfig {
            data_dir: turso_dir.clone(),
        },
        &TenantId::parse("waddle.social").expect("default"),
        &lineage,
    )
    .await
    .expect("the default tenant opens");
    let opened = storage
        .open_tenants(
            accepted
                .iter()
                .map(|m| TenantId::parse(&m.tenant_id).expect("tenant id")),
        )
        .await;
    let opened_ids: Vec<&str> = opened.iter().map(|(id, _, _)| id.as_str()).collect();
    assert_eq!(
        opened_ids,
        vec!["good.example"],
        "one failing tenant must not fail the boot, and disables only itself"
    );
    assert!(turso_dir.join("good.example.db").exists());
    assert!(
        !turso_dir.join("squatter.example.db").exists(),
        "a rejected manifest gets no store"
    );
}

#[tokio::test]
async fn reload_keeps_a_serving_tenant_on_its_previous_state_when_provisioning_fails() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path().join("tenants");
    let turso_dir = temp.path().join("turso");
    std::fs::create_dir_all(&dir).expect("tenants dir");
    std::fs::create_dir_all(&turso_dir).expect("turso dir");

    write_manifest(
        &dir,
        "serving.example.json",
        &json!({"tenantId": "serving.example", "admins": ["admin@serving.example"], "hostnames": ["old.serving.example"]}).to_string(),
    );
    let set = load_tenant_manifest_set(&dir)
        .await
        .expect("load")
        .expect("present");
    let registry = FactoryProvisioner {
        factory: TenantServicesFactory::new(&turso_dir),
    };
    let resolver =
        TenantHostResolver::multi_tenant(default_tenant(), &set.manifests).expect("resolver");
    registry
        .ensure_tenant(
            &resolver
                .active_tenant(&TenantId::parse("serving.example").expect("tid"))
                .expect("the serving tenant is routed"),
        )
        .await
        .expect("provision the serving tenant");
    let mut last_digest = Some(set.digest);

    // The serving tenant's manifest changes, and a brand-new tenant and a
    // contested pair arrive; the serving tenant's store now fails.
    registry
        .evict_tenant(&TenantId::parse("serving.example").expect("tid"))
        .await
        .expect("evict");
    poison_store(&turso_dir, "serving.example");
    poison_store(&turso_dir, "new-bad.example");
    write_manifest(
        &dir,
        "serving.example.json",
        &json!({"tenantId": "serving.example", "admins": ["admin@serving.example"], "hostnames": ["new.serving.example"]}).to_string(),
    );
    write_manifest(
        &dir,
        "new-bad.example.json",
        &json!({"tenantId": "new-bad.example", "admins": ["admin@new-bad.example"], "hostnames": ["new-bad.example"]}).to_string(),
    );
    write_manifest(
        &dir,
        "new-good.example.json",
        &json!({"tenantId": "new-good.example", "admins": ["admin@new-good.example"], "hostnames": ["new-good.example"]}).to_string(),
    );
    let outcome =
        reconcile_tenants_dir_once(&dir, &mut last_digest, &resolver, Some(&registry), None)
            .await
            .expect("provisioning failures must not fail the reload");
    assert!(matches!(outcome, TenantsReloadOutcome::Reloaded { .. }));

    assert_eq!(
        host_tenant(&resolver, "new-good.example").as_deref(),
        Some("new-good.example"),
        "a tenant that provisions is applied"
    );
    assert_eq!(
        host_tenant(&resolver, "new-bad.example"),
        None,
        "a new tenant that cannot provision stays out"
    );
    assert_eq!(
        host_tenant(&resolver, "old.serving.example").as_deref(),
        Some("serving.example"),
        "an already-serving tenant keeps its previous manifest"
    );
    assert_eq!(host_tenant(&resolver, "new.serving.example"), None);

    // The failure is transient: not recorded as applied, retried after a
    // backoff, and until then the pass does nothing.
    assert!(resolver.reload_retry_pending());
    let backoff =
        reconcile_tenants_dir_once(&dir, &mut last_digest, &resolver, Some(&registry), None)
            .await
            .expect("backoff pass");
    assert_eq!(backoff, TenantsReloadOutcome::Unchanged);

    // The store heals; the retry then applies the new manifest.
    std::fs::remove_dir_all(turso_dir.join("serving.example.db")).expect("heal");
    std::fs::remove_dir_all(turso_dir.join("new-bad.example.db")).expect("heal");
    resolver.expire_reload_backoff();
    let retried =
        reconcile_tenants_dir_once(&dir, &mut last_digest, &resolver, Some(&registry), None)
            .await
            .expect("retry");
    assert!(matches!(retried, TenantsReloadOutcome::Reloaded { .. }));
    assert!(!resolver.reload_retry_pending());
    assert_eq!(
        host_tenant(&resolver, "new.serving.example").as_deref(),
        Some("serving.example")
    );
    assert_eq!(
        host_tenant(&resolver, "new-bad.example").as_deref(),
        Some("new-bad.example")
    );
}

#[tokio::test]
async fn reload_keeps_the_previous_table_when_the_default_tenants_manifest_is_unusable() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "waddle.social.json",
        &json!({"tenantId": "waddle.social", "admins": ["admin@waddle.social"], "hostnames": ["next.apps.waddle.chat"]}).to_string(),
    );
    write_manifest(
        dir,
        "one.example.json",
        &json!({"tenantId": "one.example", "admins": ["admin@one.example"], "hostnames": ["one.example"]}).to_string(),
    );
    let set = load_tenant_manifest_set(dir)
        .await
        .expect("load")
        .expect("present");
    let resolver =
        TenantHostResolver::multi_tenant(default_tenant(), &set.manifests).expect("resolver");
    let mut last_digest = Some(set.digest);

    write_manifest(dir, "waddle.social.json", "{ broken");
    write_manifest(
        dir,
        "two.example.json",
        &json!({"tenantId": "two.example", "admins": ["admin@two.example"], "hostnames": ["two.example"]}).to_string(),
    );
    let result = reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None).await;
    assert!(
        result.is_err(),
        "an unusable default manifest must not be published"
    );
    assert_eq!(
        host_tenant(&resolver, "two.example"),
        None,
        "the previous table is retained"
    );
    assert_eq!(
        host_tenant(&resolver, "one.example").as_deref(),
        Some("one.example")
    );

    // A manifest for the default tenant id that fails validation is the same.
    write_manifest(
        dir,
        "waddle.social.json",
        &json!({"tenantId": "waddle.social", "admins": ["admin@waddle.social"], "corsOrigins": ["https://evil.example/path"]})
            .to_string(),
    );
    resolver.expire_reload_backoff();
    assert!(
        reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
            .await
            .is_err()
    );

    // Fixed, it applies.
    write_manifest(
        dir,
        "waddle.social.json",
        &json!({"tenantId": "waddle.social", "admins": ["admin@waddle.social"], "hostnames": ["next.apps.waddle.chat"]}).to_string(),
    );
    resolver.expire_reload_backoff();
    let outcome = reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
        .await
        .expect("fixed");
    assert!(matches!(outcome, TenantsReloadOutcome::Reloaded { .. }));
    assert_eq!(
        host_tenant(&resolver, "two.example").as_deref(),
        Some("two.example")
    );
}

#[tokio::test]
async fn reload_applies_every_good_manifest_despite_a_bad_one() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "one.example.json",
        &json!({"tenantId": "one.example", "admins": ["admin@one.example"], "hostnames": ["one.example"]}).to_string(),
    );
    let (digest, manifests) = load_tenant_manifests_with_digest(dir)
        .await
        .expect("load")
        .expect("manifests present");
    let resolver =
        TenantHostResolver::multi_tenant(default_tenant(), &manifests).expect("resolver");
    let mut last_digest = Some(digest);

    write_manifest(dir, "broken.json", "not json");
    write_manifest(
        dir,
        "squatter.example.json",
        &json!({"tenantId": "squatter.example", "admins": ["admin@squatter.example"], "hostnames": ["one.example"]}).to_string(),
    );
    write_manifest(
        dir,
        "two.example.json",
        &json!({"tenantId": "two.example", "admins": ["admin@two.example"], "hostnames": ["two.example"]}).to_string(),
    );
    let outcome = reconcile_tenants_dir_once(dir, &mut last_digest, &resolver, None, None)
        .await
        .expect("bad manifests must not fail the reload");
    assert!(matches!(outcome, TenantsReloadOutcome::Reloaded { .. }));

    assert_eq!(
        host_tenant(&resolver, "two.example").as_deref(),
        Some("two.example"),
        "a new good tenant is applied"
    );
    assert_eq!(
        host_tenant(&resolver, "one.example").as_deref(),
        Some("one.example"),
        "the tenant whose id it is keeps the host"
    );
    assert_eq!(host_tenant(&resolver, "squatter.example"), None);
}

/// Insert a durable SM session in the owned state, as a connection of some
/// process holds it.
async fn insert_owned_session(services: &waddle_server::server::tenant_services::TenantServices) {
    let conn = services.db.global().guard().await.expect("guard");
    conn.execute(
        "INSERT INTO sm_durable_sessions (session_id, resume_token_sha256, full_jid, state, \
         generation, binding, bare_jid, auth_context_id, auth_context_version, \
         principal_auth_epoch, inbound_handled, outbound_acked, outbound_exposure_ceiling, \
         outbound_appended, outbound_unacked_bytes, max_resume_secs, enable_operation, \
         last_operation, updated_at_ms) VALUES ('owned-session', 'token', \
         'alice@foreign.example/phone', 1, 1, 'binding', 'alice@foreign.example', 'context', \
         1, 1, 0, 0, 0, 0, 0, 300, 'enable', 'enable', 0)",
        (),
    )
    .await
    .expect("insert owned session");
}

async fn owned_session_state(
    services: &waddle_server::server::tenant_services::TenantServices,
) -> i64 {
    let conn = services.db.global().guard().await.expect("guard");
    let mut rows = conn
        .query(
            "SELECT state FROM sm_durable_sessions WHERE session_id = 'owned-session'",
            (),
        )
        .await
        .expect("query");
    let row = rows.next().await.expect("next").expect("session row");
    row.get::<i64>(0).expect("state")
}

fn lineage_of(deployment_uuid: &str, enroll: bool) -> LineageConfig {
    let mut vars = vec![("WADDLE_DEPLOYMENT_UUID", deployment_uuid)];
    if enroll {
        vars.push(("WADDLE_DB_LINEAGE_ACTION", "enroll"));
    }
    LineageConfig::from_vars(vars).expect("lineage config")
}

/// A tenant database whose lineage describes another deployment (a
/// mis-pointed data directory) is refused before anything in it changes: the
/// sessions its own deployment's connections own stay owned. One that
/// verifies has the sessions a previous process left owned detached.
#[tokio::test]
async fn a_tenant_database_failing_lineage_keeps_its_owned_sessions() {
    const OTHER: &str = "1c7a0f9e-2b4d-4e6f-8a1b-3c5d7e9f0a2b";
    const THIS: &str = "9b2f4f6e-6a3c-4c5e-9d0a-2f6c1d7e8a90";
    let temp = TempDir::new().expect("tempdir");
    let turso_dir = temp.path().join("turso");
    std::fs::create_dir_all(&turso_dir).expect("turso dir");
    let storage_config = StorageConfig {
        data_dir: turso_dir.clone(),
    };
    let foreign = TenantId::parse("foreign.example").expect("tenant id");

    // The other deployment enrolls foreign.example's database, and one of
    // its connections owns a session there.
    TenantStorage::open(&storage_config, &foreign, &lineage_of(OTHER, true))
        .await
        .expect("the other deployment opens its tenant");
    let services = TenantServicesFactory::new(&turso_dir)
        .open(&foreign)
        .await
        .expect("open");
    insert_owned_session(&services).await;
    drop(services);

    // This deployment, pointed at the same directory, refuses the tenant.
    let storage = TenantStorage::open(
        &storage_config,
        &TenantId::parse("waddle.social").expect("default"),
        &lineage_of(THIS, false),
    )
    .await
    .expect("the default tenant opens");
    let opened = storage.open_tenants([foreign.clone()]).await;
    assert!(opened.is_empty(), "the foreign lineage disables the tenant");
    let services = TenantServicesFactory::new(&turso_dir)
        .open(&foreign)
        .await
        .expect("reopen");
    assert_eq!(
        owned_session_state(&services).await,
        1,
        "a refused database's owned sessions are left untouched"
    );
    drop(services);

    // Its own deployment's next process takes the sessions over.
    let storage = TenantStorage::open(
        &storage_config,
        &TenantId::parse("own-default.example").expect("default"),
        &lineage_of(OTHER, false),
    )
    .await
    .expect("the other deployment's default tenant opens");
    let opened = storage.open_tenants([foreign]).await;
    assert_eq!(opened.len(), 1, "the tenant verifies under its own lineage");
    assert_eq!(
        owned_session_state(&opened[0].1).await,
        2,
        "a verified database's previous owners are detached"
    );
}
