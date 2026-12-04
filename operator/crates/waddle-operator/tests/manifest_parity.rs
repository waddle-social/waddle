//! Tenant manifests the operator projects must parse and validate under the server's
//! `TenantManifestSpec` rules (`server/crates/waddle-server/src/server/tenancy_bootstrap.rs`,
//! `tenant_routing.rs` and `auth/providers.rs`): one manifest the server rejects makes the
//! server refuse the whole `/etc/waddle/tenants` reload, for every tenant.
//!
//! The fixtures under `tests/fixtures/tenants/` mirror the production `WaddleTenant`s in
//! `infrastructure/waddle.cloud/gitops/waddle-next/`; `tests/fixtures/tenant-manifests/`
//! holds the manifests the operator projects for them, for the server's own tests to load.
//! Set `UPDATE_TENANT_MANIFEST_FIXTURES=1` to rewrite those after an intended change.

use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use waddle_operator::tenant_projection::TenantProjectionSpec;
use waddle_operator_crd::{
    is_canonical_dns_name, is_canonical_localpart, validate_tenant_ingress_against_server,
    validate_tenant_spec, GatewayRefSpec, IngressSpec, WaddleTenant,
};

/// Mirror of the server's `TenantManifestSpec` (unknown top-level fields are ignored).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerManifest {
    tenant_id: String,
    #[serde(default)]
    openfga_store_id: Option<String>,
    #[serde(default)]
    openfga_model_id: Option<String>,
    #[serde(default)]
    owners: Vec<String>,
    #[serde(default)]
    placement_mode: Option<String>,
    #[serde(default)]
    hostnames: Vec<String>,
    #[serde(default)]
    auth_providers: Vec<ServerAuthProvider>,
    #[serde(default)]
    cors_origins: Vec<String>,
    #[serde(default)]
    federation: ServerFederation,
}

/// Mirror of the server's `TenantFederationSpec`, which denies unknown fields.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerFederation {
    #[serde(default)]
    peers: Vec<String>,
    #[serde(default)]
    trusted_homes: Vec<String>,
}

/// Mirror of the server's `TenantAuthProviderSpec`, which denies unknown fields.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerAuthProvider {
    id: String,
    display_name: String,
    kind: ServerAuthProviderKind,
    #[serde(default)]
    dynamic_client_registration: bool,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    require_dpop: bool,
    scopes: Vec<String>,
    issuer: String,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    jwks_uri: Option<String>,
    #[serde(default = "default_subject_claim")]
    subject_claim: String,
    #[serde(default)]
    #[allow(dead_code)]
    username_claim: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    email_claim: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ServerAuthProviderKind {
    Oidc,
    #[serde(alias = "oauth2")]
    OAuth2,
}

fn default_subject_claim() -> String {
    "sub".to_owned()
}

/// The server's `TenantId::parse`.
fn server_tenant_id_ok(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 253
        && !raw.starts_with('.')
        && !raw.ends_with('.')
        && raw.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The server's `trusted_homes_of`: a canonical, fully qualified DNS name (`DomainKind::Dns`:
/// two or more labels, final label not a number) that is none of the tenant's own domains.
fn server_trusted_home_ok(raw: &str, tenant_id: &str) -> bool {
    let last = raw.rsplit('.').next().unwrap_or(raw);
    let ends_in_a_number = (!last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
        || last
            .strip_prefix("0x")
            .or_else(|| last.strip_prefix("0X"))
            .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()));
    is_canonical_dns_name(raw)
        && raw.contains('.')
        && !ends_in_a_number
        && raw != tenant_id
        && raw != format!("muc.{tenant_id}")
        && raw != format!("spaces.{tenant_id}")
}

/// The server's `normalize_manifest_hostname`.
fn server_hostname_ok(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && !trimmed.contains('*')
        && !trimmed.ends_with('.')
        && !trimmed.contains(':')
        && trimmed.parse::<IpAddr>().is_err()
        && trimmed.to_ascii_lowercase() == trimmed
        && is_canonical_dns_name(trimmed)
}

/// The server's `parse_trusted_origin`.
fn server_origin_ok(raw: &str) -> bool {
    url::Url::parse(raw.trim()).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && (url.path().is_empty() || url.path() == "/")
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// The server's `AuthProviderConfig::validate` for a manifest (public, PKCE) provider.
fn server_provider_errors(p: &ServerAuthProvider) -> Vec<&'static str> {
    let blank = |v: &str| v.trim().is_empty();
    let missing = |v: &Option<String>| v.as_deref().unwrap_or_default().trim().is_empty();
    let mut errors = Vec::new();
    if blank(&p.id) {
        errors.push("id");
    }
    if blank(&p.display_name) {
        errors.push("display_name");
    }
    if !p.dynamic_client_registration && blank(&p.client_id) {
        errors.push("client_id");
    }
    if p.scopes.is_empty() {
        errors.push("scopes");
    }
    if blank(&p.subject_claim) {
        errors.push("subject_claim");
    }
    if blank(&p.issuer) {
        errors.push("issuer");
    }
    match p.kind {
        ServerAuthProviderKind::Oidc => {
            if !p.scopes.iter().any(|s| s == "openid") {
                errors.push("openid scope");
            }
        }
        ServerAuthProviderKind::OAuth2 => {
            if missing(&p.authorization_endpoint)
                || missing(&p.token_endpoint)
                || missing(&p.userinfo_endpoint)
            {
                errors.push("oauth2 endpoints");
            }
        }
    }
    errors
}

/// Every reason the server would refuse `raw` as a tenant manifest.
fn server_manifest_errors(raw: &str) -> Vec<String> {
    let manifest: ServerManifest = match serde_json::from_str(raw) {
        Ok(manifest) => manifest,
        Err(err) => return vec![format!("parse: {err}")],
    };
    let mut errors = Vec::new();
    if !server_tenant_id_ok(&manifest.tenant_id) {
        errors.push(format!("tenantId {}", manifest.tenant_id));
    }
    for host in &manifest.hostnames {
        if !server_hostname_ok(host) {
            errors.push(format!("hostname {host}"));
        }
    }
    for origin in &manifest.cors_origins {
        if !server_origin_ok(origin) {
            errors.push(format!("cors origin {origin}"));
        }
    }
    for owner in &manifest.owners {
        if !is_canonical_localpart(owner) {
            errors.push(format!("owner {owner}"));
        }
    }
    // `federation_peers_of`: each peer a canonical tenant id other than the tenant's own.
    for peer in &manifest.federation.peers {
        if !server_tenant_id_ok(peer) || peer == &manifest.tenant_id {
            errors.push(format!("federation peer {peer}"));
        }
    }
    for home in &manifest.federation.trusted_homes {
        if !server_trusted_home_ok(home, &manifest.tenant_id) {
            errors.push(format!("federation trusted home {home}"));
        }
    }
    let mut ids = HashSet::new();
    for provider in &manifest.auth_providers {
        for err in server_provider_errors(provider) {
            errors.push(format!("provider {}: {err}", provider.id));
        }
        if !ids.insert(provider.id.as_str()) {
            errors.push(format!("duplicate provider {}", provider.id));
        }
    }
    let _ = (
        &manifest.openfga_store_id,
        &manifest.openfga_model_id,
        &manifest.placement_mode,
    );
    errors
}

fn production_server_ingress() -> IngressSpec {
    IngressSpec {
        enabled: true,
        gateway_ref: Some(GatewayRefSpec {
            name: "waddle-gateway".to_owned(),
            namespace: "default".to_owned(),
        }),
        managed_base_domain: Some("waddle.social".to_owned()),
        managed_wildcard_https_section: Some("https-waddle-tenants".to_owned()),
        managed_wildcard_http_section: Some("http-waddle-tenants".to_owned()),
        byo_http_section: Some("http-byo-tenants".to_owned()),
        target_ips: vec!["51.159.109.202".to_owned()],
        tls_cluster_issuer: Some("letsencrypt-production".to_owned()),
        ..IngressSpec::default()
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn load_tenant_fixtures() -> Vec<(String, WaddleTenant)> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(fixtures_dir().join("tenants"))
        .expect("tenant fixtures directory")
        .map(|entry| entry.expect("fixture entry").path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("yaml"))
        .collect();
    entries.sort();
    entries
        .into_iter()
        .map(|path| {
            let raw = std::fs::read_to_string(&path).expect("read fixture");
            let wt: WaddleTenant =
                serde_yaml_ng::from_str(&raw).expect("fixture is a WaddleTenant");
            (path.display().to_string(), wt)
        })
        .collect()
}

fn projected_manifest(wt: &WaddleTenant) -> String {
    let resolved = validate_tenant_ingress_against_server(&wt.spec, &production_server_ingress())
        .expect("fixture ingress resolves against the production server");
    let projection = TenantProjectionSpec::for_tenant(
        wt,
        Some("01FIXTURESTORE".to_owned()),
        Some("01FIXTUREMODEL".to_owned()),
        resolved.hostnames,
    );
    let mut json = serde_json::to_string_pretty(&projection).expect("serialize projection");
    json.push('\n');
    json
}

#[test]
fn production_tenants_pass_admission_and_project_manifests_the_server_accepts() {
    let fixtures = load_tenant_fixtures();
    assert_eq!(fixtures.len(), 3, "one fixture per production tenant");
    assert!(
        fixtures
            .iter()
            .filter(|(_, wt)| wt
                .spec
                .federation
                .as_ref()
                .is_some_and(|f| !f.peers.is_empty()))
            .count()
            >= 2,
        "the fixtures cover co-hosted federation peers"
    );
    let update = std::env::var_os("UPDATE_TENANT_MANIFEST_FIXTURES").is_some();
    for (path, wt) in fixtures {
        wt.validate_cel()
            .unwrap_or_else(|err| panic!("{path} fails CRD CEL validation: {err:?}"));
        validate_tenant_spec(&wt.spec)
            .unwrap_or_else(|report| panic!("{path} fails validation: {}", report.summary()));

        let manifest = projected_manifest(&wt);
        let errors = server_manifest_errors(&manifest);
        assert!(errors.is_empty(), "{path}: server would reject: {errors:?}");

        let golden = fixtures_dir()
            .join("tenant-manifests")
            .join(format!("{}.json", wt.spec.tenant_id));
        if update {
            std::fs::create_dir_all(golden.parent().expect("parent")).expect("mkdir");
            std::fs::write(&golden, &manifest).expect("write golden manifest");
        } else {
            let expected = std::fs::read_to_string(&golden)
                .unwrap_or_else(|err| panic!("{}: {err}", golden.display()));
            assert_eq!(manifest, expected, "{} drifted", golden.display());
        }
    }
}

#[test]
fn production_gitops_tenants_match_the_fixtures() {
    let gitops = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../infrastructure/waddle.cloud/gitops/waddle-next");
    if !gitops.is_dir() {
        // Hermetic builds stage only the operator sources.
        return;
    }
    for (path, fixture) in load_tenant_fixtures() {
        let name = Path::new(&path)
            .file_name()
            .expect("fixture file name")
            .to_owned();
        let live: WaddleTenant = serde_yaml_ng::from_str(
            &std::fs::read_to_string(gitops.join(&name)).expect("gitops tenant"),
        )
        .expect("gitops tenant parses");
        assert_eq!(
            live.spec, fixture.spec,
            "{} differs from the production tenant; copy it over",
            path
        );
    }
}

fn set_trusted_homes(wt: &mut WaddleTenant, homes: &[&str]) {
    let federation = wt.spec.federation.get_or_insert_with(Default::default);
    federation.trusted_homes = homes.iter().map(|home| (*home).to_owned()).collect();
}

#[test]
fn trusted_homes_are_projected_into_a_manifest_the_server_accepts() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    set_trusted_homes(&mut wt, &["home.example", "xn--bcher-kva.example"]);
    wt.validate_cel().expect("CEL accepts the trusted homes");
    validate_tenant_spec(&wt.spec).expect("operator validation accepts the trusted homes");
    let manifest = projected_manifest(&wt);
    let errors = server_manifest_errors(&manifest);
    assert!(errors.is_empty(), "server would reject: {errors:?}");
    let value: serde_json::Value = serde_json::from_str(&manifest).expect("manifest json");
    assert_eq!(
        value["federation"]["trustedHomes"],
        serde_json::json!(["home.example", "xn--bcher-kva.example"]),
        "the manifest must carry federation.trustedHomes: {manifest}"
    );
}

#[test]
fn values_the_server_rejects_never_pass_operator_validation() {
    let (_, base) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");

    type Mutation = fn(&mut WaddleTenant);
    let cases: Vec<(&str, Mutation)> = vec![
        ("empty subject claim", |wt| {
            if let Some(auth) = wt.spec.auth.as_mut() {
                auth.providers[0].subject_claim = Some(String::new());
            }
        }),
        ("blank subject claim", |wt| {
            if let Some(auth) = wt.spec.auth.as_mut() {
                auth.providers[0].subject_claim = Some("  ".to_owned());
            }
        }),
        ("oidc without openid", |wt| {
            if let Some(auth) = wt.spec.auth.as_mut() {
                auth.providers[0].scopes = vec!["profile".to_owned()];
            }
        }),
        ("static client without client id", |wt| {
            if let Some(auth) = wt.spec.auth.as_mut() {
                auth.providers[0].client_id.clear();
            }
        }),
        ("cors origin with a path", |wt| {
            wt.spec.cors_origins = vec!["https://rawkode.chat/app".to_owned()];
        }),
        ("hostname with a hyphen pair the IDNA rules refuse", |wt| {
            if let Some(ingress) = wt.spec.ingress.as_mut() {
                ingress.hostnames = vec!["ab--cd.rawkode.chat".to_owned()];
            }
        }),
        ("owner that is not a canonical localpart", |wt| {
            wt.spec.owners = vec!["Rawkode".to_owned()];
        }),
        ("federation peer naming the tenant itself", |wt| {
            if let Some(federation) = wt.spec.federation.as_mut() {
                federation.peers = vec!["rawkode.chat".to_owned()];
            }
        }),
        ("trusted home naming the tenant itself", |wt| {
            set_trusted_homes(wt, &["rawkode.chat"]);
        }),
        ("trusted home naming the tenant's muc service", |wt| {
            set_trusted_homes(wt, &["muc.rawkode.chat"]);
        }),
        ("trusted home that is a single label", |wt| {
            set_trusted_homes(wt, &["localhost"]);
        }),
        ("trusted home that is an IPv4 address", |wt| {
            set_trusted_homes(wt, &["127.0.0.1"]);
        }),
        ("trusted home that ends in a number", |wt| {
            set_trusted_homes(wt, &["example.0x7f000001"]);
        }),
        ("trusted home not in canonical form", |wt| {
            set_trusted_homes(wt, &["Home.Example"]);
        }),
        ("federation peer not in canonical form", |wt| {
            if let Some(federation) = wt.spec.federation.as_mut() {
                federation.peers = vec!["Waddle.Social".to_owned()];
            }
        }),
    ];
    for (name, mutate) in cases {
        let mut wt = base.clone();
        mutate(&mut wt);
        let resolved =
            validate_tenant_ingress_against_server(&wt.spec, &production_server_ingress())
                .map(|r| r.hostnames)
                .unwrap_or_else(|_| wt.spec.effective_hostnames());
        let manifest =
            serde_json::to_string(&TenantProjectionSpec::for_tenant(&wt, None, None, resolved))
                .expect("serialize");
        assert!(
            !server_manifest_errors(&manifest).is_empty(),
            "{name}: the server mirror must reject it"
        );
        assert!(
            validate_tenant_spec(&wt.spec).is_err(),
            "{name}: the operator must reject what the server rejects"
        );
    }
}
