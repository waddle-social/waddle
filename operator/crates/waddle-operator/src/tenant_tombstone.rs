//! Tombstones for deleted tenants and the purge requests they carry to the server.
//!
//! Deleting a `WaddleTenant` that held a tenant records a tombstone in the
//! namespace's `waddle-tenant-tombstones` ConfigMap, keyed by `tenantId`. The
//! ConfigMap has no owner, so tombstones outlive the tenant and its server.
//! While a tombstone exists, a new `WaddleTenant` with the same `tenantId` is
//! not admitted: it would otherwise silently adopt the old tenant's OpenFGA
//! store and server data. Setting `waddle.social/adopt-retained-data: "true"`
//! on the new `WaddleTenant` adopts data a `Retain` tombstone kept; after
//! `Purge`, `waddle.social/confirm-purged: "<deleted tenant UID>"` confirms
//! the server purged it. Either clears the tombstone.
//!
//! A `Purge` tombstone also projects a purge request into the server's
//! `<server>-tenants` ConfigMap under the key `<tenantId>.purge` (see
//! [`TenantPurgeRequest`] for the contract).

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{Api, ObjectMeta, PostParams};
use kube::Client;
use serde::{Deserialize, Serialize};
use waddle_operator_crd::TenantDeletionPolicy;

use crate::error::OperatorError;
use crate::leader_election::LeadershipFence;
use crate::resources;

/// Namespace-scoped ConfigMap holding tenant tombstones keyed by `tenantId`.
pub const TOMBSTONES_CONFIG_MAP: &str = "waddle-tenant-tombstones";
/// Annotation on a new `WaddleTenant` that adopts the data a `Retain` tombstone kept.
pub const ADOPT_RETAINED_DATA_ANNOTATION: &str = "waddle.social/adopt-retained-data";
/// Annotation on a new `WaddleTenant` confirming that the server purged the data of a
/// `Purge` tombstone. Its value must be the deleted tenant's UID, so a pre-staged or
/// copied annotation cannot confirm a purge nobody checked.
pub const CONFIRM_PURGED_ANNOTATION: &str = "waddle.social/confirm-purged";
/// `apiVersion` of the purge request document.
pub const PURGE_REQUEST_API_VERSION: &str = "waddle.social/tenant-purge/v1";
/// Key suffix of a purge request in `<server>-tenants` (`<tenantId>.purge`). The server
/// loads only `*.json` keys as tenant manifests, so a purge request never parses as one.
pub const PURGE_REQUEST_KEY_SUFFIX: &str = ".purge";
/// Server-side data a purge request asks the server to delete.
pub const PURGE_SCOPES: &[&str] = &["database", "uploads", "broker"];

const MAX_WRITE_ATTEMPTS: usize = 5;

/// Record of a deleted tenant whose `tenantId` may not be reused silently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantTombstone {
    /// Deleted tenant's `tenantId`.
    pub tenant_id: String,
    /// `WaddleServer` that hosted it.
    pub server_name: String,
    /// Deleted `WaddleTenant` name.
    pub tenant_name: String,
    /// Deleted `WaddleTenant` UID.
    pub tenant_uid: String,
    /// Deletion policy applied.
    pub deletion_policy: TenantDeletionPolicy,
    /// RFC 3339 deletion time.
    pub deleted_at: String,
    /// OpenFGA store the tenant held (retained for adoption under `Retain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_store_id: Option<String>,
    /// Whether the operator deleted the OpenFGA store (`Purge`).
    #[serde(default)]
    pub openfga_store_deleted: bool,
}

/// Purge request the operator writes into `<server>-tenants` as `<tenantId>.purge` after
/// a `Purge` deletion.
///
/// Contract for the server (implemented separately):
/// - Act on a request only while the same ConfigMap snapshot has no `<tenantId>.json`
///   manifest; a manifest means the `tenantId` was re-admitted and its data is live.
/// - Delete the tenant's server-side data named by `scopes` (`database`: the Turso tenant
///   database; `uploads`: stored uploads; `broker`: broker credentials and ledger rows),
///   idempotently, at most once per `tenantUid`.
/// - The operator removes the request when an operator confirms the purge by reusing the
///   `tenantId` with `waddle.social/confirm-purged: "<tenantUid>"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantPurgeRequest {
    /// Always [`PURGE_REQUEST_API_VERSION`].
    pub api_version: String,
    /// Tenant whose data to purge.
    pub tenant_id: String,
    /// UID of the deleted `WaddleTenant` (one purge per incarnation).
    pub tenant_uid: String,
    /// RFC 3339 time of the deletion that requested the purge.
    pub requested_at: String,
    /// Server-side data to delete.
    pub scopes: Vec<String>,
    /// Whether the operator already deleted the tenant's OpenFGA store.
    pub openfga_store_deleted: bool,
}

impl TenantPurgeRequest {
    /// The purge request a `Purge` tombstone projects.
    #[must_use]
    pub fn from_tombstone(tombstone: &TenantTombstone) -> Self {
        Self {
            api_version: PURGE_REQUEST_API_VERSION.to_owned(),
            tenant_id: tombstone.tenant_id.clone(),
            tenant_uid: tombstone.tenant_uid.clone(),
            requested_at: tombstone.deleted_at.clone(),
            scopes: PURGE_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            openfga_store_deleted: tombstone.openfga_store_deleted,
        }
    }
}

/// Loads every tombstone in `ns`. Entries that do not parse are skipped with a warning.
///
/// # Errors
/// Returns [`OperatorError::Kube`] when the ConfigMap cannot be read.
pub async fn load_tombstones(
    client: &Client,
    ns: &str,
) -> Result<BTreeMap<String, TenantTombstone>, OperatorError> {
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    let cm = api
        .get_opt(TOMBSTONES_CONFIG_MAP)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get tenant tombstones ConfigMap",
            source,
        })?;
    Ok(parse_tombstones(
        cm.and_then(|cm| cm.data).unwrap_or_default(),
    ))
}

fn parse_tombstones(data: BTreeMap<String, String>) -> BTreeMap<String, TenantTombstone> {
    data.into_iter()
        .filter_map(
            |(key, raw)| match serde_json::from_str::<TenantTombstone>(&raw) {
                Ok(tombstone) => Some((key, tombstone)),
                Err(err) => {
                    tracing::warn!(tenant_id = %key, error = %err, "ignoring unreadable tenant tombstone");
                    None
                }
            },
        )
        .collect()
}

/// Records (or replaces) the tombstone for `tombstone.tenant_id`.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or Kubernetes API failures.
pub async fn record_tombstone(
    client: &Client,
    ns: &str,
    tombstone: &TenantTombstone,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let value = serde_json::to_string(tombstone)
        .map_err(|err| OperatorError::Serialization(err.to_string()))?;
    update_tombstones(client, ns, leadership, |data| {
        if data.get(&tombstone.tenant_id) == Some(&value) {
            return false;
        }
        data.insert(tombstone.tenant_id.clone(), value.clone());
        true
    })
    .await
}

/// Removes the tombstone for `tenant_id`, if any.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or Kubernetes API failures.
pub async fn remove_tombstone(
    client: &Client,
    ns: &str,
    tenant_id: &str,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    update_tombstones(client, ns, leadership, |data| {
        data.remove(tenant_id).is_some()
    })
    .await
}

/// Applies `mutate` to the tombstone ConfigMap data with optimistic concurrency, retrying
/// on write conflicts. `mutate` returns whether it changed anything.
async fn update_tombstones(
    client: &Client,
    ns: &str,
    leadership: &LeadershipFence,
    mut mutate: impl FnMut(&mut BTreeMap<String, String>) -> bool,
) -> Result<(), OperatorError> {
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    for _ in 0..MAX_WRITE_ATTEMPTS {
        let existing =
            api.get_opt(TOMBSTONES_CONFIG_MAP)
                .await
                .map_err(|source| OperatorError::Kube {
                    context: "get tenant tombstones ConfigMap",
                    source,
                })?;
        let result = match existing {
            Some(mut cm) => {
                let data = cm.data.get_or_insert_with(BTreeMap::new);
                if !mutate(data) {
                    return Ok(());
                }
                leadership.ensure_valid()?;
                api.replace(TOMBSTONES_CONFIG_MAP, &PostParams::default(), &cm)
                    .await
                    .map(|_| ())
            }
            None => {
                let mut data = BTreeMap::new();
                if !mutate(&mut data) {
                    return Ok(());
                }
                let mut labels = BTreeMap::new();
                labels.insert(
                    resources::MANAGED_BY_LABEL.to_owned(),
                    resources::MANAGED_BY_VALUE.to_owned(),
                );
                labels.insert(
                    "app.kubernetes.io/component".to_owned(),
                    "tenant-tombstones".to_owned(),
                );
                let cm = ConfigMap {
                    metadata: ObjectMeta {
                        name: Some(TOMBSTONES_CONFIG_MAP.to_owned()),
                        labels: Some(labels),
                        ..ObjectMeta::default()
                    },
                    data: Some(data),
                    ..ConfigMap::default()
                };
                leadership.ensure_valid()?;
                api.create(&PostParams::default(), &cm).await.map(|_| ())
            }
        };
        match result {
            Ok(()) => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 409 => {}
            // A namespace being deleted takes its tenants' data with it; nothing can be
            // recorded there and nothing could be adopted later.
            Err(kube::Error::Api(status))
                if crate::tenant_projection::is_namespace_terminating(&status) =>
            {
                tracing::warn!(
                    namespace = ns,
                    "namespace is terminating; tombstone not recorded"
                );
                return Ok(());
            }
            Err(source) => {
                return Err(OperatorError::Kube {
                    context: "write tenant tombstones ConfigMap",
                    source,
                });
            }
        }
    }
    Err(OperatorError::InvalidClusterState(format!(
        "tenant tombstones ConfigMap kept changing during {MAX_WRITE_ATTEMPTS} write attempts"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_requests_name_the_incarnation_and_scopes() {
        let tombstone = TenantTombstone {
            tenant_id: "example.waddle.social".to_owned(),
            server_name: "waddle".to_owned(),
            tenant_name: "example-waddle-social".to_owned(),
            tenant_uid: "uid-1".to_owned(),
            deletion_policy: TenantDeletionPolicy::Purge,
            deleted_at: "2026-11-28T10:00:00Z".to_owned(),
            openfga_store_id: Some("01STORE".to_owned()),
            openfga_store_deleted: true,
        };
        let request = serde_json::to_value(TenantPurgeRequest::from_tombstone(&tombstone))
            .expect("serialize");
        assert_eq!(
            request,
            serde_json::json!({
                "apiVersion": "waddle.social/tenant-purge/v1",
                "tenantId": "example.waddle.social",
                "tenantUid": "uid-1",
                "requestedAt": "2026-11-28T10:00:00Z",
                "scopes": ["database", "uploads", "broker"],
                "openfgaStoreDeleted": true
            })
        );
    }

    #[test]
    fn unreadable_tombstones_are_skipped() {
        let mut data = BTreeMap::new();
        data.insert("bad.example".to_owned(), "not json".to_owned());
        data.insert(
            "good.example".to_owned(),
            r#"{"tenantId":"good.example","serverName":"waddle","tenantName":"good","tenantUid":"u","deletionPolicy":"Retain","deletedAt":"2026-11-28T10:00:00Z"}"#.to_owned(),
        );
        let parsed = parse_tombstones(data);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed["good.example"].deletion_policy,
            TenantDeletionPolicy::Retain
        );
    }
}
