//! Tenant manifests the operator projects must parse and validate under the server's
//! `TenantManifestSpec` rules (`server/crates/waddle-server/src/server/tenancy_bootstrap.rs`,
//! `tenant_routing.rs` and `auth/providers.rs`): one manifest the server rejects makes the
//! server refuse the whole `/etc/waddle/tenants` reload, for every tenant.
//!
//! The fixtures under `tests/fixtures/tenants/` mirror the production `WaddleTenant`s in
//! `infrastructure/waddle.cloud/gitops/waddle-next/`; `tests/fixtures/tenant-manifests/`
//! holds the manifests the operator projects for them, for the server's own tests to load.
//! Set `UPDATE_TENANT_MANIFEST_FIXTURES=1` to rewrite those after an intended change.

use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use waddle_operator::bindings::{
    AuthzBinding, OpenFgaBinding, ResolvedRuntimeBindings, StorageBinding,
};
use waddle_operator::external_crds::DiscoveredEsoVersion;
use waddle_operator::resources::build_config_map;
use waddle_operator::tenant_projection::TenantProjectionSpec;
use waddle_operator_crd::{
    is_canonical_dns_name, is_canonical_localpart, validate_tenant_calls_against_server,
    validate_tenant_ingress_against_server, validate_tenant_spec, GatewayRefSpec, IngressSpec,
    ServerCallsSpec, WaddleServer, WaddleTenant,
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
    admins: Vec<String>,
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
    #[serde(default)]
    push: Option<ServerPush>,
    #[serde(default)]
    calls: Option<ServerCalls>,
}

/// Mirror of the server's `TenantCallsSpec`, which denies unknown fields.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerCalls {
    #[serde(default)]
    #[allow(dead_code)]
    enabled: Option<bool>,
    #[serde(default)]
    max_concurrent_rooms: Option<u32>,
    #[serde(default)]
    max_participants_per_room: Option<u32>,
    #[serde(default)]
    token_ttl_seconds: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    recording_enabled: Option<bool>,
    #[serde(default)]
    recording_retention_days: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    captions_enabled: Option<bool>,
    #[serde(default)]
    default_language: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    guests_enabled: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    visitors_enabled: Option<bool>,
    #[serde(default)]
    audit_retention_days: Option<u32>,
    #[serde(default)]
    max_guest_invitation_lifetime_seconds: Option<u32>,
    #[serde(default)]
    max_concurrent_recordings: Option<i64>,
    #[serde(default)]
    max_concurrent_captioned_calls: Option<i64>,
    #[serde(default)]
    sfu: Option<ServerSfu>,
}

/// The server's `LanguageTag::parse`.
fn server_language_tag_ok(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    let primary = subtags.next().unwrap_or_default();
    tag.len() <= 35
        && (2..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && subtags
            .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Mirror of the server's `TenantSfuSpec`, which denies unknown fields.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct ServerSfu {
    ws_url: String,
    api_key: String,
    api_secret_file: String,
    #[serde(default)]
    webhook_secret_file: Option<String>,
    #[serde(default)]
    webhook_api_key: Option<String>,
    turn_host: String,
    #[serde(default)]
    turn_tls_port: Option<u16>,
    #[serde(default)]
    turn_udp_port: Option<u16>,
    turn_shared_secret_file: String,
    #[serde(default)]
    token_ttl_seconds: Option<u32>,
    #[serde(default)]
    turn_ttl_seconds: Option<u32>,
}

/// The server's `secret_file` name rule: a plain file name.
fn server_secret_name_ok(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Mirror of the server's `TenantPushSpec` (`tenancy_bootstrap.rs`).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerPush {
    #[serde(default)]
    apns: Option<ServerApns>,
    #[serde(default)]
    fcm: Option<ServerFcm>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerApns {
    #[serde(default)]
    key_file: String,
    #[serde(default)]
    team_id: String,
    #[serde(default)]
    key_id: String,
    #[serde(default)]
    bundle_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerFcm {
    #[serde(default)]
    service_account_file: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    app_id: String,
}

/// The server's `resolve_tenant_secret_path` lexical rule: absolute, no `..` (`std::path` drops interior `.`).
fn server_secret_path_ok(raw: &str) -> bool {
    let path = Path::new(raw);
    path.is_absolute()
        && !path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}

/// The server's `ApnsTeamId` / `ApnsKeyId`: exactly ten ASCII alphanumerics.
fn server_apple_id_ok(raw: &str) -> bool {
    raw.len() == 10 && raw.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The server's `ApnsTopic`.
fn server_apns_topic_ok(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 255
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// The server's `FcmProjectId`.
fn server_fcm_project_ok(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 100
        && raw.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b':')
        })
}

/// The server's `FcmAppId`.
fn server_fcm_app_ok(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 255
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
}

/// Mirror of the server's `TenantFederationSpec`, which denies unknown fields.
/// The server still tolerates a removed `peers` key; the operator must not emit it,
/// so the mirror does not.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ServerFederation {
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
    // `TenantAdmins::parse`: at least one admin, each an exact canonical bare
    // JID that is not at a service domain of the tenant (`muc.`, `spaces.`),
    // each listed once. A JID at another domain is read as an unresolved
    // administrator until the server finds its home tenant active.
    if manifest.admins.is_empty() {
        errors.push("no admins".to_owned());
    }
    let mut seen_admins = std::collections::BTreeSet::new();
    for admin in &manifest.admins {
        let account = admin.split_once('@').is_some_and(|(local, domain)| {
            !admin.contains('/')
                && is_canonical_localpart(local)
                && domain != format!("muc.{}", manifest.tenant_id)
                && domain != format!("spaces.{}", manifest.tenant_id)
        });
        if !account || !seen_admins.insert(admin.as_str()) {
            errors.push(format!("admin {admin}"));
        }
    }
    for home in &manifest.federation.trusted_homes {
        if !server_trusted_home_ok(home, &manifest.tenant_id) {
            errors.push(format!("federation trusted home {home}"));
        }
    }
    // `tenant_providers`: an invalid push value leaves a platform without delivery.
    if let Some(apns) = manifest.push.as_ref().and_then(|push| push.apns.as_ref()) {
        if !server_secret_path_ok(&apns.key_file)
            || !server_apple_id_ok(&apns.team_id)
            || !server_apple_id_ok(&apns.key_id)
            || !server_apns_topic_ok(&apns.bundle_id)
        {
            errors.push("push apns".to_owned());
        }
    }
    if let Some(fcm) = manifest.push.as_ref().and_then(|push| push.fcm.as_ref()) {
        if !server_secret_path_ok(&fcm.service_account_file)
            || !server_fcm_project_ok(&fcm.project_id)
            || !server_fcm_app_ok(&fcm.app_id)
        {
            errors.push("push fcm".to_owned());
        }
    }
    // `calls_policy_from_spec` and `dedicated_sfu_config`: an invalid value turns off the
    // tenant's calls, and an invalid `sfu` disables the tenant.
    if let Some(calls) = &manifest.calls {
        if calls.max_concurrent_rooms == Some(0) {
            errors.push("calls.maxConcurrentRooms".to_owned());
        }
        if calls.max_participants_per_room.is_some_and(|n| n < 2) {
            errors.push("calls.maxParticipantsPerRoom".to_owned());
        }
        if calls
            .token_ttl_seconds
            .is_some_and(|s| !(30..=3600).contains(&s))
        {
            errors.push("calls.tokenTtlSeconds".to_owned());
        }
        // `DeploymentCallSettings::resolve`, the rules no deployment changes: a value out
        // of range turns off the tenant's calls.
        if calls.recording_retention_days == Some(0) {
            errors.push("calls.recordingRetentionDays".to_owned());
        }
        if calls.audit_retention_days == Some(0) {
            errors.push("calls.auditRetentionDays".to_owned());
        }
        if calls
            .max_guest_invitation_lifetime_seconds
            .is_some_and(|s| s < 60)
        {
            errors.push("calls.maxGuestInvitationLifetimeSeconds".to_owned());
        }
        if calls
            .default_language
            .as_deref()
            .is_some_and(|tag| !server_language_tag_ok(tag))
        {
            errors.push("calls.defaultLanguage".to_owned());
        }
        for (field, limit) in [
            ("maxConcurrentRecordings", calls.max_concurrent_recordings),
            (
                "maxConcurrentCaptionedCalls",
                calls.max_concurrent_captioned_calls,
            ),
        ] {
            if limit.is_some_and(|limit| u32::try_from(limit).is_err()) {
                errors.push(format!("calls.{field}"));
            }
        }
        if let Some(sfu) = &calls.sfu {
            let url_ok = url::Url::parse(&sfu.ws_url)
                .is_ok_and(|u| u.scheme() == "wss" && u.host_str().is_some());
            if !url_ok {
                errors.push("calls.sfu.wsUrl".to_owned());
            }
            if sfu.api_key.trim().is_empty() {
                errors.push("calls.sfu.apiKey".to_owned());
            }
            if sfu
                .webhook_api_key
                .as_deref()
                .is_some_and(|key| key.trim().is_empty())
            {
                errors.push("calls.sfu.webhookApiKey".to_owned());
            }
            if sfu.turn_host.trim().is_empty() {
                errors.push("calls.sfu.turnHost".to_owned());
            }
            if sfu
                .token_ttl_seconds
                .is_some_and(|s| !(30..=3600).contains(&s))
            {
                errors.push("calls.sfu.tokenTtlSeconds".to_owned());
            }
            if sfu
                .turn_ttl_seconds
                .is_some_and(|s| !(1..=86400).contains(&s))
            {
                errors.push("calls.sfu.turnTtlSeconds".to_owned());
            }
            let names = [
                Some(sfu.api_secret_file.as_str()),
                sfu.webhook_secret_file.as_deref(),
                Some(sfu.turn_shared_secret_file.as_str()),
            ];
            if names
                .into_iter()
                .flatten()
                .any(|n| !server_secret_name_ok(n))
            {
                errors.push("calls.sfu secret file".to_owned());
            }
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
        let mut live: WaddleTenant = serde_yaml_ng::from_str(
            &std::fs::read_to_string(gitops.join(&name)).expect("gitops tenant"),
        )
        .expect("gitops tenant parses");
        // A manifest that still carries the removed `federation.peers` parses as an
        // empty `federation` block, which means the same as none.
        live.spec.federation = live.spec.federation.filter(|f| *f != Default::default());
        assert_eq!(
            live.spec, fixture.spec,
            "{} differs from the production tenant; copy it over",
            path
        );
    }
}

fn set_push(wt: &mut WaddleTenant, push: serde_json::Value) {
    wt.spec.push = Some(serde_json::from_value(push).expect("push spec"));
}

fn valid_push() -> serde_json::Value {
    serde_json::json!({
        "apns": {
            "keyFile": "/var/run/tenant-secrets/rawkode.chat/apns.p8",
            "teamId": "TEAMA00000",
            "keyId": "KEYA000000",
            "bundleId": "chat.rawkode.app"
        },
        "fcm": {
            "serviceAccountFile": "/var/run/tenant-secrets/rawkode.chat/fcm.json",
            "projectId": "rawkode-chat",
            "appId": "chat.rawkode.app.android"
        }
    })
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
fn push_credentials_are_projected_into_a_manifest_the_server_accepts() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    set_push(&mut wt, valid_push());
    wt.validate_cel().expect("CEL accepts the push block");
    validate_tenant_spec(&wt.spec).expect("operator validation accepts the push block");
    let manifest = projected_manifest(&wt);
    let errors = server_manifest_errors(&manifest);
    assert!(errors.is_empty(), "server would reject: {errors:?}");
    let value: serde_json::Value = serde_json::from_str(&manifest).expect("manifest json");
    assert_eq!(
        value["push"],
        valid_push(),
        "the manifest must carry push: {manifest}"
    );
}

#[test]
fn push_values_the_server_refuses_fail_cel_and_operator_validation() {
    let (_, base) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    let edits: [(&str, &str, &str, serde_json::Value); 9] = [
        ("relative key file", "apns", "keyFile", "apns.p8".into()),
        (
            "dot-dot key file",
            "apns",
            "keyFile",
            "/secrets/../x/apns.p8".into(),
        ),
        ("short team id", "apns", "teamId", "TEAM".into()),
        ("punctuated key id", "apns", "keyId", "KEY-000000".into()),
        ("bundle id with a slash", "apns", "bundleId", "a/b".into()),
        (
            "relative service account",
            "fcm",
            "serviceAccountFile",
            "fcm.json".into(),
        ),
        ("uppercase project id", "fcm", "projectId", "Rawkode".into()),
        (
            "app id with a hyphen",
            "fcm",
            "appId",
            "chat-rawkode".into(),
        ),
        ("empty project id", "fcm", "projectId", "".into()),
    ];
    for (name, platform, field, bad) in edits {
        let mut push = valid_push();
        push[platform][field] = bad;
        let mut wt = base.clone();
        set_push(&mut wt, push);
        let manifest = projected_manifest_unresolved(&wt);
        assert!(
            !server_manifest_errors(&manifest).is_empty(),
            "{name}: the server mirror must reject it"
        );
        assert!(
            validate_tenant_spec(&wt.spec).is_err(),
            "{name}: the operator must reject what the server rejects"
        );
        assert!(
            wt.validate_cel().is_err(),
            "{name}: the CRD's CEL rules must reject what the server rejects"
        );
    }
}

fn valid_calls() -> serde_json::Value {
    serde_json::json!({
        "enabled": true,
        "maxConcurrentRooms": 10,
        "maxParticipantsPerRoom": 25,
        "tokenTtlSeconds": 300,
        "recordingEnabled": false,
        "recordingRetentionDays": 30,
        "captionsEnabled": true,
        "defaultLanguage": "nb-NO",
        "guestsEnabled": false,
        "visitorsEnabled": true,
        "auditRetentionDays": 730,
        "maxGuestInvitationLifetimeSeconds": 86400,
        "maxConcurrentRecordings": 0,
        "maxConcurrentCaptionedCalls": 3,
        "sfu": {
            "wsUrl": "wss://livekit.rawkode.chat",
            "apiKey": "APIa1b2c3",
            "apiSecretFile": "livekit-api-secret",
            "webhookApiKey": "hook-tenant-a",
            "webhookSecretFile": "livekit-webhook-secret",
            "turnHost": "turn.rawkode.chat",
            "turnTlsPort": 443,
            "turnUdpPort": 3478,
            "turnSharedSecretFile": "livekit-turn-secret",
            "tokenTtlSeconds": 180,
            "turnTtlSeconds": 7200
        }
    })
}

fn set_calls(wt: &mut WaddleTenant, calls: serde_json::Value) {
    wt.spec.calls = Some(serde_json::from_value(calls).expect("calls spec"));
}

/// Mirror the deployment-dependent checks in `DeploymentCallSettings::resolve`,
/// given an environment that passed `DeploymentCallSettings::from_vars`.
fn server_call_bounds_accept(manifest: &ServerManifest, env: &BTreeMap<&str, &str>) -> bool {
    let number = |name| {
        env.get(name)
            .map(|value| value.parse::<u32>().expect("valid env"))
    };
    let maximum_recording = number("WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS");
    let minimum_audit = number("WADDLE_AUDIT_RETENTION_MIN_DAYS").unwrap_or(30);
    let maximum_invitation =
        number("WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS").unwrap_or(604800);
    manifest.calls.as_ref().is_none_or(|calls| {
        calls
            .recording_retention_days
            .is_none_or(|days| maximum_recording.is_none_or(|maximum| days <= maximum))
            && calls
                .audit_retention_days
                .is_none_or(|days| days >= minimum_audit)
            && calls
                .max_guest_invitation_lifetime_seconds
                .is_none_or(|seconds| seconds <= maximum_invitation)
    })
}

#[test]
fn tenant_calls_bounds_match_the_server_environment() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    let server_calls = ServerCallsSpec {
        max_recording_retention_days: Some(100),
        min_audit_retention_days: Some(60),
        max_guest_invitation_lifetime_seconds: Some(3600),
    };
    let env = BTreeMap::from([
        ("WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS", "100"),
        ("WADDLE_AUDIT_RETENTION_MIN_DAYS", "60"),
        ("WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS", "3600"),
    ]);
    for (field, value, accepted) in [
        ("recordingRetentionDays", 100, true),
        ("recordingRetentionDays", 101, false),
        ("auditRetentionDays", 60, true),
        ("auditRetentionDays", 59, false),
        ("maxGuestInvitationLifetimeSeconds", 3600, true),
        ("maxGuestInvitationLifetimeSeconds", 3601, false),
    ] {
        set_calls(&mut wt, serde_json::json!({ (field): value }));
        validate_tenant_spec(&wt.spec).expect("fixed ranges accept the calls block");
        let raw = projected_manifest(&wt);
        assert!(server_manifest_errors(&raw).is_empty(), "{field}");
        let manifest = serde_json::from_str(&raw).expect("server manifest parses");
        assert_eq!(
            server_call_bounds_accept(&manifest, &env),
            accepted,
            "{field}"
        );
        assert_eq!(
            validate_tenant_calls_against_server(&wt.spec, &server_calls).is_ok(),
            accepted,
            "{field}"
        );
    }
}

#[test]
fn calls_are_projected_into_a_manifest_the_server_accepts() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    set_calls(&mut wt, valid_calls());
    wt.validate_cel().expect("CEL accepts the calls block");
    validate_tenant_spec(&wt.spec).expect("operator validation accepts the calls block");
    let manifest = projected_manifest(&wt);
    let errors = server_manifest_errors(&manifest);
    assert!(errors.is_empty(), "server would reject: {errors:?}");
    let value: serde_json::Value = serde_json::from_str(&manifest).expect("manifest json");
    assert_eq!(
        value["calls"],
        valid_calls(),
        "the manifest must carry calls: {manifest}"
    );
}

#[test]
fn dedicated_sfu_lifetime_bounds_and_omission_match_the_server() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    for (token, turn) in [(30, 1), (3600, 86400)] {
        let mut calls = valid_calls();
        calls["sfu"]["tokenTtlSeconds"] = token.into();
        calls["sfu"]["turnTtlSeconds"] = turn.into();
        set_calls(&mut wt, calls.clone());
        validate_tenant_spec(&wt.spec).expect("operator accepts boundary values");
        wt.validate_cel().expect("CEL accepts boundary values");
        let manifest = projected_manifest(&wt);
        assert!(server_manifest_errors(&manifest).is_empty());
        let projected: serde_json::Value = serde_json::from_str(&manifest).expect("manifest json");
        assert_eq!(projected["calls"], calls);
    }

    let mut calls = valid_calls();
    let sfu = calls["sfu"].as_object_mut().expect("sfu object");
    sfu.remove("tokenTtlSeconds");
    sfu.remove("turnTtlSeconds");
    set_calls(&mut wt, calls.clone());
    validate_tenant_spec(&wt.spec).expect("operator accepts omitted lifetimes");
    wt.validate_cel().expect("CEL accepts omitted lifetimes");
    let manifest = projected_manifest(&wt);
    assert!(server_manifest_errors(&manifest).is_empty());
    let projected: serde_json::Value = serde_json::from_str(&manifest).expect("manifest json");
    assert_eq!(projected["calls"], calls);
}

#[test]
fn calls_values_the_server_refuses_fail_cel_and_operator_validation() {
    let (_, base) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    let edits: [(&str, Option<&str>, &str, serde_json::Value); 23] = [
        (
            "no recording days",
            None,
            "recordingRetentionDays",
            0.into(),
        ),
        ("no audit days", None, "auditRetentionDays", 0.into()),
        (
            "short invitation lifetime",
            None,
            "maxGuestInvitationLifetimeSeconds",
            59.into(),
        ),
        (
            "language in words",
            None,
            "defaultLanguage",
            "english, please".into(),
        ),
        ("empty language", None, "defaultLanguage", "".into()),
        ("one-letter language", None, "defaultLanguage", "e".into()),
        (
            "language with an empty subtag",
            None,
            "defaultLanguage",
            "en-".into(),
        ),
        ("zero rooms", None, "maxConcurrentRooms", 0.into()),
        ("one participant", None, "maxParticipantsPerRoom", 1.into()),
        ("short token ttl", None, "tokenTtlSeconds", 29.into()),
        ("long token ttl", None, "tokenTtlSeconds", 3601.into()),
        (
            "short SFU token ttl",
            Some("sfu"),
            "tokenTtlSeconds",
            29.into(),
        ),
        (
            "long SFU token ttl",
            Some("sfu"),
            "tokenTtlSeconds",
            3601.into(),
        ),
        ("zero SFU TURN ttl", Some("sfu"), "turnTtlSeconds", 0.into()),
        (
            "long SFU TURN ttl",
            Some("sfu"),
            "turnTtlSeconds",
            86401.into(),
        ),
        (
            "ws url",
            Some("sfu"),
            "wsUrl",
            "ws://livekit.example".into(),
        ),
        ("blank api key", Some("sfu"), "apiKey", "  ".into()),
        (
            "blank webhook key",
            Some("sfu"),
            "webhookApiKey",
            "  ".into(),
        ),
        ("blank turn host", Some("sfu"), "turnHost", "".into()),
        (
            "api secret path",
            Some("sfu"),
            "apiSecretFile",
            "/etc/secret".into(),
        ),
        (
            "webhook secret dot-dot",
            Some("sfu"),
            "webhookSecretFile",
            "..".into(),
        ),
        (
            "turn secret in a subdirectory",
            Some("sfu"),
            "turnSharedSecretFile",
            "a/b".into(),
        ),
        ("empty api secret", Some("sfu"), "apiSecretFile", "".into()),
    ];
    for (name, parent, field, bad) in edits {
        let mut calls = valid_calls();
        match parent {
            Some(parent) => calls[parent][field] = bad,
            None => calls[field] = bad,
        }
        let mut wt = base.clone();
        set_calls(&mut wt, calls);
        let manifest = projected_manifest_unresolved(&wt);
        assert!(
            !server_manifest_errors(&manifest).is_empty(),
            "{name}: the server mirror must reject it"
        );
        assert!(
            validate_tenant_spec(&wt.spec).is_err(),
            "{name}: the operator must reject what the server rejects"
        );
        assert!(
            wt.validate_cel().is_err(),
            "{name}: the CRD's CEL rules must reject what the server rejects"
        );
    }
}

fn projected_manifest_unresolved(wt: &WaddleTenant) -> String {
    serde_json::to_string(&TenantProjectionSpec::for_tenant(
        wt,
        None,
        None,
        wt.spec.effective_hostnames(),
    ))
    .expect("serialize")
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
        ("admin that is not a canonical localpart", |wt| {
            wt.spec.admins = vec!["Rawkode@rawkode.chat".to_owned()];
        }),
        ("admin at the tenant's muc service domain", |wt| {
            wt.spec.admins = vec!["rawkode@muc.rawkode.chat".to_owned()];
        }),
        ("admin at the tenant's spaces service domain", |wt| {
            wt.spec.admins = vec!["rawkode@spaces.rawkode.chat".to_owned()];
        }),
        ("admin with a resource", |wt| {
            wt.spec.admins = vec!["rawkode@rawkode.chat/phone".to_owned()];
        }),
        ("duplicate admin", |wt| {
            wt.spec.admins = vec![
                "rawkode@rawkode.chat".to_owned(),
                "rawkode@rawkode.chat".to_owned(),
            ];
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

/// Mirror of the server's `ExtensionConfig` (`waddle-extensions/src/config`), which reads
/// `WADDLE_EXTENSIONS_JSON`. Unknown fields are denied here so a renamed or misspelled key
/// the server would silently ignore fails the test instead.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerExtensionConfig {
    enabled: bool,
    #[serde(rename = "cacheDir")]
    cache_dir: String,
    modules: Vec<ServerExtensionModule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerExtensionModule {
    name: String,
    registry: String,
    digest: String,
    namespace: String,
    config: serde_json::Value,
    #[serde(rename = "capabilityGrants")]
    capability_grants: Vec<ServerCapability>,
    #[serde(rename = "allowedHttpOrigins")]
    allowed_http_origins: Vec<String>,
    #[serde(rename = "providerRoomGrants")]
    provider_room_grants: Vec<String>,
    #[serde(rename = "roomObservation", default)]
    room_observation: Option<ServerRoomObservation>,
    #[serde(rename = "runtimeLimits", default)]
    runtime_limits: Option<ServerRuntimeLimits>,
}

/// The server's `ExtensionCapability` wire tokens.
#[derive(Debug, Deserialize)]
enum ServerCapability {
    #[serde(rename = "room.result.publish")]
    RoomResultPublish,
    #[serde(rename = "message.enrich")]
    MessageEnrich,
    #[serde(rename = "message.observe")]
    MessageObserve,
    #[serde(rename = "host.channels.read")]
    HostChannelsRead,
    #[serde(rename = "host.spaces.read")]
    HostSpacesRead,
    #[serde(rename = "host.members.read")]
    HostMembersRead,
    #[serde(rename = "host.presence.read")]
    HostPresenceRead,
    #[serde(rename = "host.mam.read")]
    HostMamRead,
    #[serde(rename = "host.roster.read")]
    HostRosterRead,
    #[serde(rename = "host.message.send")]
    HostMessageSend,
    #[serde(rename = "outbound.http.request")]
    OutboundHttpRequest,
    #[serde(rename = "commands")]
    Commands,
    #[serde(rename = "launch")]
    Launch,
    #[serde(rename = "pubsub.publish")]
    PubSubPublish,
    #[serde(rename = "artifact.reference")]
    ArtifactReference,
    #[serde(rename = "ui.declarative")]
    UiDeclarative,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerRoomObservation {
    generation: u64,
    scope: ServerObservationScope,
    #[serde(default)]
    max_concurrent: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", content = "rooms", rename_all = "kebab-case")]
enum ServerObservationScope {
    Rooms(Vec<String>),
    AllHostedRooms,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerRuntimeLimits {
    #[serde(default)]
    invocation_timeout_ms: Option<u32>,
    #[serde(default)]
    wasm_fuel: Option<u64>,
    #[serde(default)]
    memory_bytes: Option<u64>,
    #[serde(default)]
    http_timeout_ms: Option<u32>,
    #[serde(default)]
    http_max_request_bytes: Option<u32>,
    #[serde(default)]
    http_max_response_bytes: Option<u32>,
    #[serde(default)]
    http_max_requests: Option<u32>,
}

/// The production extension set (`server/deployment.cue` `#PublishedExtensionModules`) as a
/// `WaddleServer` extensions block must render a catalog the server's loader accepts.
#[test]
fn extension_catalog_parses_under_the_server_config_shape() {
    let digest = |c: char| format!("sha256:{}", c.to_string().repeat(64));
    let ws: WaddleServer = serde_json::from_value(serde_json::json!({
        "apiVersion": "waddle.social/v1alpha1",
        "kind": "WaddleServer",
        "metadata": { "name": "waddle", "namespace": "waddle-next", "uid": "u-1" },
        "spec": {
            "baseUrl": "https://next.apps.waddle.chat",
            "xmpp": { "domain": "waddle.social" },
            "storage": { "backend": "Turso", "turso": { "dataDir": "/var/lib/waddle/tenants" } },
            "authz": { "backend": "OpenFga", "openfga": {
                "serviceName": "openfga", "port": 8080, "scheme": "http",
                "authSecretRef": { "name": "openfga-auth", "key": "api-token" }
            } },
            "secrets": { "mode": "ExternalSecrets", "externalSecrets": {
                "externalSecretName": "waddle-runtime-secrets"
            } },
            "extensions": { "modules": [
                {
                    "name": "ai-chatbot",
                    "registry": "ghcr.io/waddle-social/waddle/extensions/ai-chatbot",
                    "digest": digest('a'),
                    "namespace": "urn:waddle:ai-chatbot:1",
                    "config": { "provider": "openrouter", "deployment": "default", "model": "openrouter/free" },
                    "capabilityGrants": [
                        "message.enrich", "host.mam.read", "host.members.read",
                        "host.channels.read", "host.spaces.read", "host.message.send", "commands"
                    ]
                },
                {
                    "name": "github",
                    "registry": "ghcr.io/waddle-social/waddle/extensions/github",
                    "digest": digest('b'),
                    "namespace": "urn:waddle:web-integration:1",
                    "config": { "admins": ["rawkode@waddle.social"] },
                    "providerRoomGrants": ["github-actions@muc.waddle.social"],
                    "capabilityGrants": ["message.enrich", "host.message.send", "commands", "pubsub.publish"]
                },
                {
                    "name": "jev-judgments",
                    "registry": "ghcr.io/waddle-social/waddle/extensions/jev-judgments",
                    "digest": digest('c'),
                    "namespace": "urn:waddle:safety-scores:1",
                    "config": { "provider": "openrouter", "model": "typesafe/jev-1.13", "credential_name": "default" },
                    "capabilityGrants": ["message.observe", "room.result.publish"],
                    "roomObservation": {
                        "generation": 3,
                        "scope": { "kind": "rooms", "rooms": [] },
                        "maxConcurrent": 8
                    },
                    "runtimeLimits": {
                        "invocationTimeoutMs": 10000,
                        "httpTimeoutMs": 4000,
                        "httpMaxResponseBytes": 65536,
                        "httpMaxRequests": 1
                    }
                }
            ] }
        }
    }))
    .expect("server parses");
    let _validated = waddle_operator_crd::validate_spec(&ws.spec).expect("spec validates");
    ws.validate_cel().expect("CEL validates");

    let bindings = ResolvedRuntimeBindings {
        storage: StorageBinding::Turso {
            data_dir: "/var/lib/waddle/tenants".to_owned(),
        },
        authz: AuthzBinding::OpenFga(OpenFgaBinding {
            endpoint: "http://openfga:8080".to_owned(),
            consistency: "higher_consistency".to_owned(),
            auth_secret_ref: None,
        }),
        runtime_secret_name: "waddle-runtime-secrets".to_owned(),
        extra_secret_refs: Vec::new(),
        clustering_keypool_secret_name: None,
        deployment_uuid: None,
        lineage_action: None,
        secrets_checksum: None,
        session_key_fingerprint: None,
        occupant_id_fingerprint: None,
        eso_api_version: Some(DiscoveredEsoVersion::V1),
        tenant_secret_mounts: Vec::new(),
        s2s_tls_mounts: Vec::new(),
        s2s_config_checksum: None,
    };
    let cm = build_config_map(&ws, &bindings).expect("configmap");
    let raw = cm
        .data
        .as_ref()
        .and_then(|data| data.get("WADDLE_EXTENSIONS_JSON"))
        .expect("WADDLE_EXTENSIONS_JSON rendered");
    let config: ServerExtensionConfig =
        serde_json::from_str(raw).unwrap_or_else(|err| panic!("server rejects {raw}: {err}"));

    assert!(config.enabled);
    assert_eq!(config.cache_dir, "/var/lib/waddle/extensions");
    assert_eq!(config.modules.len(), 3);
    for module in &config.modules {
        assert!(!module.name.is_empty() && !module.registry.is_empty());
        assert!(module
            .registry
            .rsplit('/')
            .next()
            .is_some_and(|s| !s.contains(':')));
        assert!(
            module.digest.starts_with("sha256:") && module.namespace.starts_with("urn:waddle:")
        );
        assert!(module.config.is_object());
        assert!(module.allowed_http_origins.is_empty());
    }
    assert_eq!(config.modules[0].capability_grants.len(), 7);
    assert_eq!(
        config.modules[1].provider_room_grants,
        ["github-actions@muc.waddle.social"]
    );
    let jev = &config.modules[2];
    let observation = jev.room_observation.as_ref().expect("observation");
    assert_eq!(
        (observation.generation, observation.max_concurrent),
        (3, Some(8))
    );
    assert!(matches!(&observation.scope, ServerObservationScope::Rooms(rooms) if rooms.is_empty()));
    let limits = jev.runtime_limits.as_ref().expect("limits");
    assert_eq!(
        (
            limits.invocation_timeout_ms,
            limits.http_timeout_ms,
            limits.http_max_response_bytes,
            limits.http_max_requests
        ),
        (Some(10_000), Some(4_000), Some(65_536), Some(1))
    );
    assert!(
        limits.wasm_fuel.is_none()
            && limits.memory_bytes.is_none()
            && limits.http_max_request_bytes.is_none()
    );
}

#[test]
fn a_calls_limit_below_zero_is_refused_by_the_operator_and_the_server() {
    for field in ["maxConcurrentRecordings", "maxConcurrentCaptionedCalls"] {
        let mut calls = valid_calls();
        calls[field] = (-1).into();
        assert!(
            serde_json::from_value::<waddle_operator_crd::TenantCallsSpec>(calls.clone()).is_err(),
            "{field}: the operator must not read it"
        );
        let manifest =
            serde_json::json!({"tenantId": "t.example", "admins": ["a@t.example"], "calls": calls})
                .to_string();
        assert_eq!(
            server_manifest_errors(&manifest),
            [format!("calls.{field}")],
            "{field}: the server turns the tenant's calls off"
        );
    }
}

#[test]
fn a_zero_turn_port_is_refused_by_the_operator_even_though_the_server_accepts_it() {
    let (_, mut wt) = load_tenant_fixtures()
        .into_iter()
        .find(|(_, wt)| wt.spec.tenant_id == "rawkode.chat")
        .expect("rawkode.chat fixture");
    for field in ["turnTlsPort", "turnUdpPort"] {
        let mut calls = valid_calls();
        calls["sfu"][field] = 0.into();
        set_calls(&mut wt, calls);
        assert!(validate_tenant_spec(&wt.spec).is_err(), "{field}");
        assert!(wt.validate_cel().is_err(), "{field}");
    }
}
