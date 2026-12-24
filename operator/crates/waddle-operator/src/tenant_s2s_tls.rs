//! Per-tenant S2S TLS certificates.
//!
//! A peer server verifies the certificate against the XMPP domain it set out to reach, not
//! against the host an SRV record led it to (RFC 6120 section 13.7.2.1: an SRV answer without
//! DNSSEC is no reference identity). A co-hosted tenant such as `rawkode.chat` therefore needs
//! a certificate that names `rawkode.chat`, `muc.rawkode.chat` and `spaces.rawkode.chat`,
//! although Waddle holds no credentials for that zone.
//!
//! The operator requests one `Certificate` per tenant from the `ClusterIssuer` named by
//! `WaddleServer.spec.s2s.tlsClusterIssuer`. The issuer's DNS-01 solver follows CNAMEs, so the
//! tenant publishes `_acme-challenge.<name>. CNAME <name>.<acmeDelegationDomain>.` for each
//! name and the TXT challenge is written into a zone Waddle controls (ACME DNS-01 delegation,
//! RFC 8555 section 8.4). The tenant's Secret is mounted at
//! `/etc/waddle/s2s-tls/<tenantId>/` and `s2s.toml` credentials name its files.

use std::collections::BTreeSet;

use k8s_openapi::api::core::v1::{ConfigMap, Secret};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::{Api, DynamicObject, ListParams};
use kube::{Client, ResourceExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use waddle_operator_crd::{
    validate_tenant_spec, WaddleServer, WaddleTenant, TENANT_S2S_COMPONENT_PREFIXES,
    TENANT_S2S_TLS_MOUNT_ROOT,
};

use crate::error::OperatorError;
use crate::external_crds::api_resource_certificate;
use crate::leader_election::LeadershipFence;
use crate::resources;
use crate::tenant_ingress::{
    apply_dynamic, delete_dynamic_if_owned, is_certificate_ready, DynamicApplySpec,
    FIELD_MANAGER_TENANT,
};

/// Label on the Certificate that a ClusterIssuer solver selects on (`matchLabels`) to use the
/// CNAME-following DNS-01 solver.
pub const ACME_SOLVER_LABEL: &str = "waddle.social/acme-solver";
/// Value of [`ACME_SOLVER_LABEL`] that selects the delegated DNS-01 solver.
pub const ACME_SOLVER_DELEGATED: &str = "dns01-delegated";
/// Pod template annotation holding the digest of the tenant S2S TLS mounts.
pub const ANNOTATION_TENANT_S2S_TLS_CHECKSUM: &str = "waddle.social/tenant-s2s-tls-checksum";

const VOLUME_NAME_PREFIX: &str = "tenant-s2s-tls-";

/// Name of the S2S `Certificate` and of the Secret it fills (`waddle-tenant-<cr>-s2s-tls`).
#[must_use]
pub fn s2s_certificate_name(cr_name: &str) -> String {
    format!("waddle-tenant-{cr_name}-s2s-tls")
}

/// The domains a tenant's S2S certificate names: `tenantId` and, unless the tenant is identity
/// only (`rooms: []`, no rooms or Spaces and so no `muc.` or `spaces.` component), each S2S
/// component domain. Explicit names only: a wildcard would need the same one delegation but is
/// not accepted as a reference identity by every XMPP server.
#[must_use]
pub fn s2s_dns_names(tenant_id: &str, identity_only: bool) -> Vec<String> {
    let mut names = vec![tenant_id.to_owned()];
    if !identity_only {
        names.extend(
            TENANT_S2S_COMPONENT_PREFIXES
                .iter()
                .map(|prefix| format!("{prefix}.{tenant_id}")),
        );
    }
    names
}

/// Whether the tenant has no rooms or Spaces of its own (`rooms: []`).
fn is_identity_only(wt: &WaddleTenant) -> bool {
    wt.spec.rooms.as_ref().is_some_and(Vec::is_empty)
}

/// The CNAME a tenant publishes so that `name` can be validated through delegation:
/// `_acme-challenge.<name>. CNAME <name>.<delegation_domain>.`
#[must_use]
pub fn acme_delegation_record(name: &str, delegation_domain: &str) -> String {
    format!("_acme-challenge.{name}. CNAME {name}.{delegation_domain}.")
}

/// Whether the server issues S2S certificates for its tenants.
#[must_use]
pub fn server_issues_s2s_tls(ws: &WaddleServer) -> bool {
    ws.spec.s2s.enabled && ws.spec.s2s.tls_cluster_issuer.is_some()
}

/// One tenant's S2S Secret and where it is mounted in the server pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S2sTlsMount {
    /// Canonical tenant id; the Secret appears at `<root>/<tenantId>/`.
    pub tenant_id: String,
    /// Name of the Secret in the server's namespace.
    pub secret_name: String,
}

impl S2sTlsMount {
    /// Pod volume name: `tenant-s2s-tls-` plus 10 hex digits of the tenant id's SHA-256.
    #[must_use]
    pub fn volume_name(&self) -> String {
        let digest = hex::encode(Sha256::digest(self.tenant_id.as_bytes()));
        format!("{VOLUME_NAME_PREFIX}{}", &digest[..10])
    }

    /// Directory in the container: `/etc/waddle/s2s-tls/<tenantId>`.
    #[must_use]
    pub fn mount_path(&self) -> String {
        format!("{TENANT_S2S_TLS_MOUNT_ROOT}/{}", self.tenant_id)
    }
}

/// SHA-256 hex of the `tenantId=secretName` pairs; `None` without mounts.
#[must_use]
pub fn checksum_of(mounts: &[S2sTlsMount]) -> Option<String> {
    if mounts.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    for mount in mounts {
        hasher.update(mount.tenant_id.as_bytes());
        hasher.update(b"=");
        hasher.update(mount.secret_name.as_bytes());
        hasher.update(b"\n");
    }
    Some(hex::encode(hasher.finalize()))
}

/// Plans the S2S TLS mounts of `ws` among `tenants`, ordered by tenant id.
///
/// Empty unless the server issues S2S certificates. Tenants of other servers, terminating
/// tenants and tenants with an invalid spec are left out; of two tenants with one `tenantId`
/// the older (then the one with the lower name) keeps it.
#[must_use]
pub fn plan_s2s_tls_mounts(tenants: &[WaddleTenant], ws: &WaddleServer) -> Vec<S2sTlsMount> {
    if !server_issues_s2s_tls(ws) {
        return Vec::new();
    }
    let server_name = ws.name_any();
    let mut candidates: Vec<&WaddleTenant> = tenants
        .iter()
        .filter(|wt| wt.spec.server_ref.name == server_name)
        .filter(|wt| wt.metadata.deletion_timestamp.is_none())
        .collect();
    candidates.sort_by_key(|wt| {
        (
            wt.metadata.creation_timestamp.is_none(),
            wt.metadata.creation_timestamp.as_ref().map(|t| t.0),
            wt.name_any(),
        )
    });
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut mounts = Vec::new();
    for wt in candidates {
        if validate_tenant_spec(&wt.spec).is_err() || !seen.insert(wt.spec.tenant_id.as_str()) {
            continue;
        }
        mounts.push(S2sTlsMount {
            tenant_id: wt.spec.tenant_id.clone(),
            secret_name: s2s_certificate_name(&wt.name_any()),
        });
    }
    mounts.sort_by(|a, b| a.tenant_id.cmp(&b.tenant_id));
    mounts
}

/// Lists the tenants of `ns` and plans the S2S TLS mounts of `ws`.
///
/// # Errors
/// Returns [`OperatorError::Kube`] when the tenants cannot be listed.
pub async fn load_s2s_tls_mounts(
    client: &Client,
    ns: &str,
    ws: &WaddleServer,
) -> Result<Vec<S2sTlsMount>, OperatorError> {
    if !server_issues_s2s_tls(ws) {
        return Ok(Vec::new());
    }
    let tenants = Api::<WaddleTenant>::namespaced(client.clone(), ns)
        .list(&ListParams::default())
        .await
        .map_err(|source| OperatorError::Kube {
            context: "list WaddleTenants for S2S TLS mounts",
            source,
        })?
        .items;
    Ok(plan_s2s_tls_mounts(&tenants, ws))
}

/// Pod annotation carrying the checksum of the `s2s.toml` ConfigMap.
pub const ANNOTATION_S2S_CONFIG_CHECKSUM: &str = "waddle.social/s2s-config-checksum";

/// SHA-256 hex of a ConfigMap's keys and values (text and binary), in key order.
#[must_use]
pub fn config_map_checksum(cm: &ConfigMap) -> String {
    let mut hasher = Sha256::new();
    for (key, value) in cm.data.iter().flatten() {
        hasher.update(b"d:");
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    }
    for (key, value) in cm.binary_data.iter().flatten() {
        hasher.update(b"b:");
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(&value.0);
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Checksum of the ConfigMap named by `spec.s2s.configMapName`, so a change to `s2s.toml`
/// rolls the pods (the server reads the file once at startup). `None` when S2S is off, no
/// ConfigMap is named, or it does not exist yet.
///
/// # Errors
/// Returns [`OperatorError::Kube`] when the ConfigMap cannot be read.
pub async fn load_s2s_config_checksum(
    client: &Client,
    ns: &str,
    ws: &WaddleServer,
) -> Result<Option<String>, OperatorError> {
    if !ws.spec.s2s.enabled {
        return Ok(None);
    }
    let Some(name) = ws.spec.s2s.config_map_name.as_deref() else {
        return Ok(None);
    };
    let cm = Api::<ConfigMap>::namespaced(client.clone(), ns)
        .get_opt(name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "read the S2S config ConfigMap",
            source,
        })?;
    Ok(cm.as_ref().map(config_map_checksum))
}

/// Builds the `cert-manager.io/v1` `Certificate` of one tenant's S2S domains.
#[must_use]
pub fn build_s2s_certificate_manifest(
    cert_name: &str,
    namespace: &str,
    cluster_issuer: &str,
    tenant_id: &str,
    identity_only: bool,
    server_name: &str,
    owner: &OwnerReference,
) -> Value {
    json!({
        "apiVersion": "cert-manager.io/v1",
        "kind": "Certificate",
        "metadata": {
            "name": cert_name,
            "namespace": namespace,
            "labels": {
                resources::MANAGED_BY_LABEL: resources::MANAGED_BY_VALUE,
                "app.kubernetes.io/component": "tenant-s2s-tls",
                resources::SERVER_LABEL: server_name,
                resources::TENANT_LABEL: tenant_id,
                ACME_SOLVER_LABEL: ACME_SOLVER_DELEGATED,
            },
            "ownerReferences": [owner],
        },
        "spec": {
            "secretName": cert_name,
            "issuerRef": {
                "name": cluster_issuer,
                "kind": "ClusterIssuer",
                "group": "cert-manager.io",
            },
            "dnsNames": s2s_dns_names(tenant_id, identity_only),
            "privateKey": {
                "algorithm": "ECDSA",
                "size": 384,
                "rotationPolicy": "Always",
            },
            "usages": ["digital signature", "key encipherment", "server auth", "client auth"],
        },
    })
}

/// State of a tenant's S2S certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S2sCertificateOutcome {
    /// The server issues no S2S certificates; the tenant has no condition for it.
    NotApplicable,
    /// Issued, and its Secret holds `tls.crt` and `tls.key`.
    Ready {
        /// Names the certificate covers.
        dns_names: Vec<String>,
    },
    /// Requested but not issued yet.
    Pending {
        /// What the tenant has to publish and what cert-manager reports.
        message: String,
    },
}

/// The delegation records and cert-manager's own message, for a certificate that is not ready.
#[must_use]
pub fn pending_message(
    cert_name: &str,
    dns_names: &[String],
    delegation_domain: Option<&str>,
    issuer_message: Option<&str>,
) -> String {
    let mut message = format!(
        "Certificate {cert_name} for {} is not issued yet",
        dns_names.join(", ")
    );
    if let Some(issuer_message) = issuer_message.filter(|m| !m.is_empty()) {
        message.push_str(&format!(" (cert-manager: {issuer_message})"));
    }
    if let Some(domain) = delegation_domain {
        message.push_str("; the tenant must publish ");
        let records: Vec<String> = dns_names
            .iter()
            .map(|name| acme_delegation_record(name, domain))
            .collect();
        message.push_str(&records.join(" ; "));
    }
    message
}

fn certificate_ready_message(cert: &DynamicObject) -> Option<String> {
    cert.data
        .get("status")
        .and_then(|s| s.get("conditions"))
        .and_then(Value::as_array)?
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some("Ready"))
        .and_then(|c| c.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn s2s_secret_populated(
    client: &Client,
    ns: &str,
    secret_name: &str,
) -> Result<bool, OperatorError> {
    let secret = Api::<Secret>::namespaced(client.clone(), ns)
        .get_opt(secret_name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get tenant S2S TLS Secret",
            source,
        })?;
    Ok(secret.and_then(|s| s.data).is_some_and(|data| {
        ["tls.crt", "tls.key"]
            .iter()
            .all(|key| data.get(*key).is_some_and(|v| !v.0.is_empty()))
    }))
}

/// Applies the tenant's S2S `Certificate` and reports whether it is issued. When the server
/// no longer issues S2S certificates, deletes one this tenant owns.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or unexpected Kubernetes API failures.
pub async fn reconcile_tenant_s2s_certificate(
    client: &Client,
    ns: &str,
    ws: &WaddleServer,
    wt: &WaddleTenant,
    leadership: &LeadershipFence,
) -> Result<S2sCertificateOutcome, OperatorError> {
    let cr_name = wt.name_any();
    let cert_name = s2s_certificate_name(&cr_name);
    let Some(issuer) = ws
        .spec
        .s2s
        .tls_cluster_issuer
        .as_deref()
        .filter(|_| ws.spec.s2s.enabled)
    else {
        delete_dynamic_if_owned(
            client,
            ns,
            &api_resource_certificate(),
            &cert_name,
            wt.metadata.uid.as_deref(),
            leadership,
            "delete stale tenant S2S Certificate",
        )
        .await?;
        return Ok(S2sCertificateOutcome::NotApplicable);
    };

    let owner = resources::tenant_owner_reference(wt)?;
    let manifest = build_s2s_certificate_manifest(
        &cert_name,
        ns,
        issuer,
        &wt.spec.tenant_id,
        is_identity_only(wt),
        &ws.name_any(),
        &owner,
    );
    apply_dynamic(
        client,
        leadership,
        DynamicApplySpec {
            namespace: ns,
            api_resource: &api_resource_certificate(),
            name: &cert_name,
            manifest: &manifest,
            field_manager: FIELD_MANAGER_TENANT,
            context: "apply tenant S2S Certificate",
        },
    )
    .await?;

    let dns_names = s2s_dns_names(&wt.spec.tenant_id, is_identity_only(wt));
    let cert =
        Api::<DynamicObject>::namespaced_with(client.clone(), ns, &api_resource_certificate())
            .get_opt(&cert_name)
            .await
            .map_err(|source| OperatorError::Kube {
                context: "get tenant S2S Certificate status",
                source,
            })?;
    let ready = cert.as_ref().is_some_and(is_certificate_ready)
        && s2s_secret_populated(client, ns, &cert_name).await?;
    if ready {
        return Ok(S2sCertificateOutcome::Ready { dns_names });
    }
    let issuer_message = cert.as_ref().and_then(certificate_ready_message);
    Ok(S2sCertificateOutcome::Pending {
        message: pending_message(
            &cert_name,
            &dns_names,
            ws.spec.s2s.acme_delegation_domain.as_deref(),
            issuer_message.as_deref(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    fn server(extra: serde_json::Value) -> WaddleServer {
        let mut s2s = serde_json::json!({ "enabled": true });
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                s2s[k] = v.clone();
            }
        }
        serde_json::from_value(serde_json::json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleServer",
            "metadata": { "name": "waddle", "namespace": "waddle-next" },
            "spec": {
                "baseUrl": "https://xmpp.waddle.social",
                "xmpp": { "domain": "waddle.social" },
                "storage": { "backend": "Turso", "turso": { "dataDir": "/var/lib/waddle/tenants" } },
                "authz": { "backend": "OpenFga", "openfga": { "serviceName": "openfga" } },
                "secrets": { "mode": "ExternalSecrets", "externalSecrets": { "externalSecretName": "waddle-runtime-secrets" } },
                "s2s": s2s
            }
        }))
        .expect("server")
    }

    fn issuing_server() -> WaddleServer {
        server(serde_json::json!({
            "tlsClusterIssuer": "letsencrypt-production",
            "acmeDelegationDomain": "acme.waddle.social",
        }))
    }

    fn tenant(name: &str, tenant_id: &str, age_secs: i64) -> WaddleTenant {
        let spec = serde_json::json!({
            "serverRef": {"name": "waddle"},
            "tenantId": tenant_id,
            "admins": [format!("owner@{tenant_id}")],
        });
        let mut wt = WaddleTenant::new(name, serde_json::from_value(spec).expect("spec"));
        wt.metadata.creation_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_700_000_000 + age_secs).expect("time"),
        ));
        wt
    }

    fn owner() -> OwnerReference {
        OwnerReference {
            api_version: "waddle.social/v1alpha1".to_owned(),
            kind: "WaddleTenant".to_owned(),
            name: "rawkode-chat".to_owned(),
            uid: "uid-1".to_owned(),
            controller: Some(true),
            block_owner_deletion: Some(true),
        }
    }

    #[test]
    fn config_checksum_tracks_content() {
        let with = |value: &str| ConfigMap {
            data: Some([("s2s.toml".to_owned(), value.to_owned())].into()),
            ..ConfigMap::default()
        };
        let first = config_map_checksum(&with("a"));
        assert_eq!(first, config_map_checksum(&with("a")));
        assert_ne!(first, config_map_checksum(&with("b")));
    }

    #[test]
    fn names_are_the_tenant_domain_and_its_s2s_components_without_wildcards() {
        assert_eq!(
            s2s_dns_names("rawkode.chat", false),
            ["rawkode.chat", "muc.rawkode.chat", "spaces.rawkode.chat"]
        );
    }

    #[test]
    fn identity_only_tenants_name_only_their_own_domain() {
        assert_eq!(s2s_dns_names("rawkode.academy", true), ["rawkode.academy"]);
        let mut wt = tenant("rawkode-academy", "rawkode.academy", 0);
        assert!(!is_identity_only(&wt));
        wt.spec.rooms = Some(vec![]);
        assert!(is_identity_only(&wt));
    }

    #[test]
    fn delegation_record_points_each_name_into_the_delegation_zone() {
        assert_eq!(
            acme_delegation_record("muc.rawkode.chat", "acme.waddle.social"),
            "_acme-challenge.muc.rawkode.chat. CNAME muc.rawkode.chat.acme.waddle.social."
        );
    }

    #[test]
    fn manifest_selects_the_delegated_solver_and_names_no_wildcard() {
        let manifest = build_s2s_certificate_manifest(
            "waddle-tenant-rawkode-chat-s2s-tls",
            "waddle-next",
            "letsencrypt-production",
            "rawkode.chat",
            false,
            "waddle",
            &owner(),
        );
        assert_eq!(
            manifest["metadata"]["labels"][ACME_SOLVER_LABEL],
            ACME_SOLVER_DELEGATED
        );
        assert_eq!(
            manifest["spec"]["secretName"],
            "waddle-tenant-rawkode-chat-s2s-tls"
        );
        assert_eq!(
            manifest["spec"]["issuerRef"]["name"],
            "letsencrypt-production"
        );
        let names = manifest["spec"]["dnsNames"].as_array().expect("dnsNames");
        assert_eq!(names.len(), 3);
        assert!(names
            .iter()
            .all(|n| !n.as_str().expect("name").contains('*')));
        assert_eq!(manifest["spec"]["privateKey"]["algorithm"], "ECDSA");
        assert_eq!(manifest["spec"]["privateKey"]["size"], 384);
        assert_eq!(manifest["spec"]["privateKey"]["rotationPolicy"], "Always");
    }

    #[test]
    fn pending_message_lists_every_record_the_tenant_publishes() {
        let message = pending_message(
            "c",
            &s2s_dns_names("rawkode.chat", false),
            Some("acme.waddle.social"),
            Some("Issuing certificate as Secret does not exist"),
        );
        assert!(message
            .contains("_acme-challenge.rawkode.chat. CNAME rawkode.chat.acme.waddle.social."));
        assert!(message.contains(
            "_acme-challenge.spaces.rawkode.chat. CNAME spaces.rawkode.chat.acme.waddle.social."
        ));
        assert!(message.contains("cert-manager: Issuing certificate"));
        assert!(
            !pending_message("c", &s2s_dns_names("a.example", false), None, None).contains("CNAME")
        );
    }

    #[test]
    fn mounts_exist_only_when_the_server_issues_certificates() {
        let tenants = [tenant("a", "a.example", 0)];
        assert!(plan_s2s_tls_mounts(&tenants, &server(serde_json::json!({}))).is_empty());
        let mut off = issuing_server();
        off.spec.s2s.enabled = false;
        assert!(plan_s2s_tls_mounts(&tenants, &off).is_empty());
        let mounts = plan_s2s_tls_mounts(&tenants, &issuing_server());
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].secret_name, "waddle-tenant-a-s2s-tls");
        assert_eq!(mounts[0].mount_path(), "/etc/waddle/s2s-tls/a.example");
        assert!(mounts[0].volume_name().len() <= 63);
    }

    #[test]
    fn mount_plan_is_ordered_independent_and_arbitrates_duplicate_tenant_ids() {
        let a = tenant("a", "a.example", 0);
        let b = tenant("b", "b.example", 5);
        let dup = tenant("c", "a.example", 10);
        let ws = issuing_server();
        let plan = plan_s2s_tls_mounts(&[dup.clone(), b.clone(), a.clone()], &ws);
        assert_eq!(plan, plan_s2s_tls_mounts(&[a, dup, b], &ws));
        let ids: Vec<&str> = plan.iter().map(|m| m.tenant_id.as_str()).collect();
        assert_eq!(ids, ["a.example", "b.example"]);
        assert_eq!(plan[0].secret_name, "waddle-tenant-a-s2s-tls");
    }

    #[test]
    fn other_servers_and_terminating_tenants_are_not_mounted() {
        let mut other = tenant("o", "o.example", 0);
        other.spec.server_ref.name = "other".to_owned();
        let mut dying = tenant("d", "d.example", 0);
        dying.metadata.deletion_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_800_000_000).expect("time"),
        ));
        assert!(plan_s2s_tls_mounts(&[other, dying], &issuing_server()).is_empty());
    }

    #[test]
    fn checksum_tracks_the_mount_set() {
        let ws = issuing_server();
        let one = plan_s2s_tls_mounts(&[tenant("a", "a.example", 0)], &ws);
        let two = plan_s2s_tls_mounts(
            &[tenant("a", "a.example", 0), tenant("b", "b.example", 1)],
            &ws,
        );
        assert_eq!(checksum_of(&[]), None);
        assert_ne!(checksum_of(&one), checksum_of(&two));
    }
}
