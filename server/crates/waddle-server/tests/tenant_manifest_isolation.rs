//! One tenant's manifest never takes another tenant down: each manifest is
//! read, validated and routed on its own, at boot and on `WADDLE_TENANTS_DIR`
//! reload.

use std::str::FromStr;

use axum::http::{header, HeaderMap};
use jid::{BareJid, DomainPart};
use serde_json::json;
use tempfile::TempDir;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenancy_bootstrap::{
    load_tenant_manifests_with_digest, TenantManifestSpec,
};
use waddle_server::server::tenant_routing::{
    reconcile_tenants_dir_once, ResolvedTenant, TenantHostResolver, TenantRoutingError,
    TenantsReloadOutcome,
};

fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse("waddle.social").expect("tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str("waddle.social").expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        Vec::new(),
    )
    .expect("default tenant")
}

fn manifest(tenant_id: &str, hostnames: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        owners: Vec::new(),
        placement_mode: None,
        hostnames: hostnames.iter().map(|h| (*h).to_owned()).collect(),
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        federation: Default::default(),
        rooms: None,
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

fn write_manifest(dir: &std::path::Path, file: &str, body: &str) {
    std::fs::write(dir.join(file), body).expect("write manifest");
}

#[tokio::test]
async fn a_malformed_manifest_file_disables_only_its_own_tenant() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "good.example.json",
        &json!({"tenantId": "good.example", "hostnames": ["chat.good.example"]}).to_string(),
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

    let (digest, manifests) = load_tenant_manifests_with_digest(dir)
        .await
        .expect("a bad manifest must not fail the load")
        .expect("manifests present");
    let ids: Vec<&str> = manifests.iter().map(|m| m.tenant_id.as_str()).collect();
    assert_eq!(ids, vec!["good.example"]);

    // The digest covers the rejected files: fixing one triggers a reload.
    write_manifest(
        dir,
        "broken.example.json",
        &json!({"tenantId": "broken.example"}).to_string(),
    );
    let (fixed_digest, fixed) = load_tenant_manifests_with_digest(dir)
        .await
        .expect("load")
        .expect("manifests present");
    assert_ne!(digest, fixed_digest);
    assert!(fixed.iter().any(|m| m.tenant_id == "broken.example"));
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
fn a_tenant_declared_twice_keeps_its_first_manifest_only() {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            manifest("acme.example", &["a.acme.example"]),
            manifest("acme.example", &["b.acme.example"]),
        ],
    );
    assert!(matches!(
        rejected.as_slice(),
        [r] if matches!(r.error, TenantRoutingError::DuplicateTenant { .. })
    ));
    assert_eq!(
        host_tenant(&resolver, "a.acme.example").as_deref(),
        Some("acme.example")
    );
    assert_eq!(host_tenant(&resolver, "b.acme.example"), None);
}

#[test]
fn a_tenant_cannot_squat_another_tenants_hostname() {
    // Whichever order the manifests are read in, a tenant keeps its own id's
    // host and the default tenant keeps its own host.
    for order in [[0usize, 1, 2], [2, 1, 0]] {
        let manifests = [
            manifest("victim.example", &[]),
            manifest("squatter.example", &["victim.example"]),
            manifest("hijacker.example", &["next.apps.waddle.chat"]),
        ];
        let ordered: Vec<TenantManifestSpec> =
            order.iter().map(|i| manifests[*i].clone()).collect();
        let (resolver, rejected) =
            TenantHostResolver::multi_tenant_isolated(default_tenant(), &ordered);

        let mut rejected_ids: Vec<&str> = rejected.iter().map(|r| r.tenant_id.as_str()).collect();
        rejected_ids.sort_unstable();
        assert_eq!(rejected_ids, vec!["hijacker.example", "squatter.example"]);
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
fn a_new_manifest_cannot_take_a_hostname_from_a_serving_tenant() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[manifest("zulu.example", &["shared.example"])],
    )
    .expect("resolver");

    // `aaa.example` sorts before `zulu.example`, yet the tenant that already
    // serves the host keeps it.
    let (table, rejected) = resolver.build_table_isolated(&[
        manifest("aaa.example", &["shared.example"]),
        manifest("zulu.example", &["shared.example"]),
    ]);
    assert!(matches!(
        rejected.as_slice(),
        [r] if r.tenant_id == "aaa.example"
            && matches!(r.error, TenantRoutingError::DuplicateHostname { .. })
    ));
    assert_eq!(
        table
            .get_by_host("shared.example")
            .expect("host")
            .tenant_id
            .as_str(),
        "zulu.example"
    );
}

#[tokio::test]
async fn reload_applies_every_good_manifest_despite_a_bad_one() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write_manifest(
        dir,
        "one.example.json",
        &json!({"tenantId": "one.example", "hostnames": ["one.example"]}).to_string(),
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
        &json!({"tenantId": "squatter.example", "hostnames": ["one.example"]}).to_string(),
    );
    write_manifest(
        dir,
        "two.example.json",
        &json!({"tenantId": "two.example", "hostnames": ["two.example"]}).to_string(),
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
        "the serving tenant keeps its host"
    );
    assert_eq!(host_tenant(&resolver, "squatter.example"), None);
}
