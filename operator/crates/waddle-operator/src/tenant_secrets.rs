//! Per-tenant secret directories: which `WaddleTenant` Secrets the `WaddleServer` pod mounts.
//!
//! Tenants are separate CRs but the server is one pod, so the operator aggregates every live
//! tenant's `spec.secretRef` into one plan. Each Secret is mounted, read-only, at
//! `<WADDLE_TENANT_SECRETS_DIR>/<tenantId>/` (one Secret volume per tenant, no subpaths, so
//! kubelet refreshes the projected files in place). The plan holds Secret names only; values are
//! never read here.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, ListParams};
use kube::{Client, ResourceExt};
use sha2::{Digest, Sha256};
use waddle_operator_crd::{validate_tenant_spec, WaddleTenant, TENANT_SECRETS_MOUNT_ROOT};

use crate::error::OperatorError;

/// Prefix of the per-tenant Secret volume names.
const VOLUME_NAME_PREFIX: &str = "tenant-secret-";
/// Pod template annotation holding the digest of the tenant Secret mounts.
pub const ANNOTATION_TENANT_SECRETS_CHECKSUM: &str = "waddle.social/tenant-secrets-checksum";

/// One tenant's Secret and where it is mounted in the server pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantSecretMount {
    /// Canonical tenant id; the Secret appears at `<root>/<tenantId>/`.
    pub tenant_id: String,
    /// Name of the Secret in the server's namespace.
    pub secret_name: String,
}

impl TenantSecretMount {
    /// Pod volume name: `tenant-secret-` plus 10 hex digits of the tenant id's SHA-256.
    ///
    /// The tenant id is a DNS name of up to 253 bytes, too long and too dotted for a volume
    /// name, and the digest keeps the name stable when other tenants come and go.
    #[must_use]
    pub fn volume_name(&self) -> String {
        let digest = hex::encode(Sha256::digest(self.tenant_id.as_bytes()));
        format!("{VOLUME_NAME_PREFIX}{}", &digest[..10])
    }

    /// Directory in the container: `/etc/waddle/tenant-secrets/<tenantId>`.
    #[must_use]
    pub fn mount_path(&self) -> String {
        format!("{TENANT_SECRETS_MOUNT_ROOT}/{}", self.tenant_id)
    }
}

/// Why a tenant's `secretRef` is not mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretMountRefusal {
    /// The tenant's spec is invalid, so it is not served and nothing of it is mounted.
    InvalidSpec,
    /// Another, older `WaddleTenant` of the server holds this `tenantId`.
    DuplicateTenantId,
    /// Another tenant already mounts this Secret: one Secret never backs two tenants'
    /// directories, so a tenant cannot read another's credentials.
    SecretAlreadyUsed {
        /// Tenant that keeps the Secret.
        holder: String,
    },
}

/// The mounts of one server and the `secretRef`s left out of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantSecretPlan {
    /// Mounts ordered by `tenantId`, so the pod template is stable.
    pub mounts: Vec<TenantSecretMount>,
    /// Refused tenants by `WaddleTenant` name.
    pub refused: BTreeMap<String, SecretMountRefusal>,
}

impl TenantSecretPlan {
    /// The mount planned for the tenant `tenant_id`, if any.
    #[must_use]
    pub fn mount_for(&self, tenant_id: &str) -> Option<&TenantSecretMount> {
        self.mounts.iter().find(|m| m.tenant_id == tenant_id)
    }

    /// SHA-256 hex of the `tenantId=secretName` pairs; `None` without mounts. It is a pod
    /// template annotation, so the set of tenants and Secrets is visible on the pod.
    #[must_use]
    pub fn checksum(&self) -> Option<String> {
        Self::checksum_of(&self.mounts)
    }

    /// [`Self::checksum`] of an already planned list of mounts.
    #[must_use]
    pub fn checksum_of(mounts: &[TenantSecretMount]) -> Option<String> {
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
}

/// Plans the Secret mounts for the tenants of `server_name` among `tenants`.
///
/// Tenants of other servers, terminating tenants and tenants without a `secretRef` are
/// ignored. Of two tenants with one `tenantId`, or one Secret, the older (then the one with
/// the lower name) keeps it, the same arbitration the tenant claims use.
#[must_use]
pub fn plan_tenant_secret_mounts(tenants: &[WaddleTenant], server_name: &str) -> TenantSecretPlan {
    let mut candidates: Vec<&WaddleTenant> = tenants
        .iter()
        .filter(|wt| wt.spec.server_ref.name == server_name)
        .filter(|wt| wt.metadata.deletion_timestamp.is_none())
        .filter(|wt| wt.spec.secret_ref.is_some())
        .collect();
    candidates.sort_by_key(|wt| {
        (
            wt.metadata.creation_timestamp.is_none(),
            wt.metadata.creation_timestamp.as_ref().map(|t| t.0),
            wt.name_any(),
        )
    });

    let mut plan = TenantSecretPlan::default();
    let mut tenant_ids: BTreeSet<&str> = BTreeSet::new();
    let mut secret_holders: BTreeMap<&str, &str> = BTreeMap::new();
    for wt in candidates {
        let Some(secret_ref) = &wt.spec.secret_ref else {
            continue;
        };
        let tenant_id = wt.spec.tenant_id.as_str();
        if validate_tenant_spec(&wt.spec).is_err() {
            plan.refused
                .insert(wt.name_any(), SecretMountRefusal::InvalidSpec);
            continue;
        }
        if !tenant_ids.insert(tenant_id) {
            plan.refused
                .insert(wt.name_any(), SecretMountRefusal::DuplicateTenantId);
            continue;
        }
        if let Some(holder) = secret_holders.get(secret_ref.name.as_str()) {
            plan.refused.insert(
                wt.name_any(),
                SecretMountRefusal::SecretAlreadyUsed {
                    holder: (*holder).to_owned(),
                },
            );
            continue;
        }
        secret_holders.insert(secret_ref.name.as_str(), tenant_id);
        plan.mounts.push(TenantSecretMount {
            tenant_id: tenant_id.to_owned(),
            secret_name: secret_ref.name.clone(),
        });
    }
    plan.mounts.sort_by(|a, b| a.tenant_id.cmp(&b.tenant_id));
    plan
}

/// Lists the `WaddleTenant`s of `ns` and plans the mounts of `server_name`.
///
/// # Errors
/// Returns [`OperatorError::Kube`] when the tenants cannot be listed.
pub async fn load_tenant_secret_plan(
    client: &Client,
    ns: &str,
    server_name: &str,
) -> Result<TenantSecretPlan, OperatorError> {
    let tenants = Api::<WaddleTenant>::namespaced(client.clone(), ns)
        .list(&ListParams::default())
        .await
        .map_err(|source| OperatorError::Kube {
            context: "list WaddleTenants for secret mounts",
            source,
        })?
        .items;
    Ok(plan_tenant_secret_mounts(&tenants, server_name))
}

/// Names of the keys `secret` holds (never their values).
#[must_use]
pub fn secret_key_names(secret: &Secret) -> BTreeSet<String> {
    secret
        .data
        .iter()
        .flat_map(BTreeMap::keys)
        .chain(secret.string_data.iter().flat_map(BTreeMap::keys))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    fn tenant(name: &str, tenant_id: &str, secret: Option<&str>, age_secs: i64) -> WaddleTenant {
        let mut spec = serde_json::json!({
            "serverRef": {"name": "waddle"},
            "tenantId": tenant_id,
            "admins": [format!("owner@{tenant_id}")],
        });
        if let Some(secret) = secret {
            spec["secretRef"] = serde_json::json!({"name": secret});
        }
        let mut wt = WaddleTenant::new(name, serde_json::from_value(spec).expect("spec"));
        wt.metadata.creation_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_700_000_000 + age_secs).expect("time"),
        ));
        wt
    }

    #[test]
    fn no_secret_ref_means_no_mount() {
        let plan = plan_tenant_secret_mounts(&[tenant("a", "a.example", None, 0)], "waddle");
        assert!(plan.mounts.is_empty());
        assert!(plan.refused.is_empty());
        assert_eq!(plan.checksum(), None);
    }

    #[test]
    fn two_tenants_get_distinct_volumes_in_tenant_id_order() {
        let plan = plan_tenant_secret_mounts(
            &[
                tenant("zeta", "z.example", Some("z-secrets"), 0),
                tenant("alpha", "a.example", Some("a-secrets"), 10),
            ],
            "waddle",
        );
        let ids: Vec<&str> = plan.mounts.iter().map(|m| m.tenant_id.as_str()).collect();
        assert_eq!(ids, ["a.example", "z.example"]);
        assert_ne!(plan.mounts[0].volume_name(), plan.mounts[1].volume_name());
        assert_eq!(
            plan.mounts[0].mount_path(),
            "/etc/waddle/tenant-secrets/a.example"
        );
        assert!(plan.mounts[0].volume_name().len() <= 63);
        assert!(plan.checksum().is_some());
    }

    #[test]
    fn plan_is_independent_of_input_order() {
        let a = tenant("a", "a.example", Some("a-secrets"), 0);
        let b = tenant("b", "b.example", Some("b-secrets"), 5);
        assert_eq!(
            plan_tenant_secret_mounts(&[a.clone(), b.clone()], "waddle"),
            plan_tenant_secret_mounts(&[b, a], "waddle")
        );
    }

    #[test]
    fn other_servers_and_terminating_tenants_are_ignored() {
        let mut other = tenant("o", "o.example", Some("o-secrets"), 0);
        other.spec.server_ref.name = "other".to_owned();
        let mut dying = tenant("d", "d.example", Some("d-secrets"), 0);
        dying.metadata.deletion_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_800_000_000).expect("time"),
        ));
        assert!(plan_tenant_secret_mounts(&[other, dying], "waddle")
            .mounts
            .is_empty());
    }

    #[test]
    fn one_secret_never_backs_two_tenants() {
        let plan = plan_tenant_secret_mounts(
            &[
                tenant("old", "a.example", Some("shared"), 0),
                tenant("new", "b.example", Some("shared"), 10),
            ],
            "waddle",
        );
        assert_eq!(plan.mounts.len(), 1);
        assert_eq!(plan.mounts[0].tenant_id, "a.example");
        assert_eq!(
            plan.refused.get("new"),
            Some(&SecretMountRefusal::SecretAlreadyUsed {
                holder: "a.example".to_owned()
            })
        );
    }

    #[test]
    fn duplicate_tenant_ids_and_invalid_names_are_refused() {
        let plan = plan_tenant_secret_mounts(
            &[
                tenant("old", "a.example", Some("one"), 0),
                tenant("new", "a.example", Some("two"), 10),
                tenant("bad", "b.example", Some("Not_Valid"), 20),
            ],
            "waddle",
        );
        assert_eq!(plan.mounts.len(), 1);
        assert_eq!(
            plan.refused.get("new"),
            Some(&SecretMountRefusal::DuplicateTenantId)
        );
        assert_eq!(
            plan.refused.get("bad"),
            Some(&SecretMountRefusal::InvalidSpec)
        );
    }

    #[test]
    fn checksum_tracks_the_set_of_mounts() {
        let one =
            plan_tenant_secret_mounts(&[tenant("a", "a.example", Some("a-secrets"), 0)], "waddle");
        let renamed = plan_tenant_secret_mounts(
            &[tenant("a", "a.example", Some("a-secrets-v2"), 0)],
            "waddle",
        );
        assert_ne!(one.checksum(), renamed.checksum());
    }

    #[test]
    fn secret_key_names_lists_keys_only() {
        let secret: Secret = serde_json::from_value(serde_json::json!({
            "data": {"apns.p8": "c2VjcmV0"},
            "stringData": {"fcm.json": "x"}
        }))
        .expect("secret");
        assert_eq!(
            secret_key_names(&secret),
            BTreeSet::from(["apns.p8".to_owned(), "fcm.json".to_owned()])
        );
    }
}
