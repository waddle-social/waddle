//! Tenant manifest projection: per-tenant ConfigMaps, claim arbitration between the
//! tenants of one server, and the `<server>-tenants` ConfigMap the server mounts.
//!
//! Each admitted `WaddleTenant` owns a `waddle-tenant-<cr-name>` ConfigMap holding its
//! manifest. `<server>-tenants` is rebuilt from those ConfigMaps on every change: it
//! holds exactly the manifests of live tenants of that server (plus purge requests for
//! purged tenants), so a key without a live owner never survives a reconcile.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::Preconditions;
use kube::api::{Api, DeleteParams, ListParams, ObjectMeta, Patch, PatchParams, PostParams};
use kube::{Client, ResourceExt};
use serde::{Deserialize, Serialize};
use waddle_operator_crd::{
    tenant_claims, validate_tenant_calls_against_server, validate_tenant_spec, ServerCallsSpec,
    TenantAuthProvider, TenantCallsSpec, TenantDeletionPolicy, TenantExtensionsSpec,
    TenantFederationSpec, TenantPlacementMode, TenantPushSpec, TenantQuotasSpec, TenantRoomSpec,
    WaddleServer, WaddleTenant, TENANT_COMPONENT_PREFIXES,
};

use crate::error::OperatorError;
use crate::leader_election::LeadershipFence;
use crate::resources;
use crate::tenant_tombstone::{TenantPurgeRequest, TenantTombstone, PURGE_REQUEST_KEY_SUFFIX};

const FIELD_MANAGER_TENANT: &str = "waddle-operator-tenant";
/// `app.kubernetes.io/component` value of per-tenant projection ConfigMaps.
pub const PROJECTION_COMPONENT: &str = "tenant";
const COMPONENT_LABEL: &str = "app.kubernetes.io/component";
const MAX_WRITE_ATTEMPTS: usize = 5;
const MAX_LABEL_VALUE_LEN: usize = 63;

/// JSON document written into `waddle-tenant-<cr-name>` and `<server>-tenants` ConfigMaps.
///
/// The server parses it as `TenantManifestSpec`; fields it does not know are ignored,
/// except inside `authProviders`, which it parses strictly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantProjectionSpec {
    /// Canonical tenant DNS domain.
    pub tenant_id: String,
    /// Hosting `WaddleServer` name.
    pub server_name: String,
    /// Tenant placement mode.
    pub placement_mode: TenantPlacementMode,
    /// Tenant administrators: canonical bare JIDs at the tenant's own domain.
    pub admins: Vec<String>,
    /// Provisioned OpenFGA store ID (when OpenFGA backend is active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_store_id: Option<String>,
    /// Provisioned immutable OpenFGA authorization model ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_model_id: Option<String>,
    /// Tenant sign-in providers (omitted when none: sign-in is disabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_providers: Vec<TenantAuthProvider>,
    /// Extra browser origins trusted for this tenant (CORS and sign-in return).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cors_origins: Vec<String>,
    /// Web app origin whose `/api/giphy` proxy serves this tenant's GIF search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gif_proxy_origin: Option<String>,
    /// Name the tenant's server goes by in its disco#info identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Federation settings. Trusted homes name remote domains; they are not claims,
    /// so listing one never conflicts with a tenant's claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federation: Option<TenantFederationSpec>,
    /// Rooms the tenant defines; the server seeds them and keeps them immutable
    /// (omitted: the server's built-in rooms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<TenantRoomSpec>>,
    /// Optional tenant quotas (connections, rooms, storage and inference spend), enforced by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quotas: Option<TenantQuotasSpec>,
    /// The tenant's own APNs and FCM credentials (file references, never secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<TenantPushSpec>,
    /// The tenant's calls policy and dedicated SFU (secret file names, never secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<TenantCallsSpec>,
    /// Optional tenant extension policy (not enforced by the server yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<TenantExtensionsSpec>,
    /// Authoritative hostnames routed to this tenant (omitted when empty; defaults to `[tenantId]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostnames: Vec<String>,
}

impl TenantProjectionSpec {
    /// The manifest of `wt` served at `hostnames` with the given OpenFGA store and model.
    #[must_use]
    pub fn for_tenant(
        wt: &WaddleTenant,
        openfga_store_id: Option<String>,
        openfga_model_id: Option<String>,
        hostnames: Vec<String>,
    ) -> Self {
        Self {
            tenant_id: wt.spec.tenant_id.clone(),
            server_name: wt.spec.server_ref.name.clone(),
            placement_mode: wt.spec.placement_mode,
            admins: wt.spec.admins.clone(),
            openfga_store_id,
            openfga_model_id,
            auth_providers: wt
                .spec
                .auth
                .as_ref()
                .map(|auth| auth.providers.clone())
                .unwrap_or_default(),
            cors_origins: wt.spec.cors_origins.clone(),
            gif_proxy_origin: wt.spec.gif_proxy_origin.clone(),
            display_name: wt.spec.display_name.clone(),
            federation: wt.spec.federation.clone(),
            rooms: wt.spec.rooms.clone(),
            quotas: wt.spec.quotas.clone(),
            push: wt.spec.push.clone(),
            calls: wt.spec.calls.clone(),
            extensions: wt.spec.extensions.clone(),
            hostnames,
        }
    }

    /// Every name this projection claims on its server: `tenantId`, its component
    /// domains and its hostnames (`[tenantId]` when none are listed).
    #[must_use]
    pub fn claims(&self) -> BTreeSet<String> {
        let mut claims: BTreeSet<String> = if self.hostnames.is_empty() {
            BTreeSet::from([self.tenant_id.clone()])
        } else {
            self.hostnames.iter().cloned().collect()
        };
        claims.insert(self.tenant_id.clone());
        for prefix in TENANT_COMPONENT_PREFIXES {
            claims.insert(format!("{prefix}.{}", self.tenant_id));
        }
        claims
    }
}

/// Key of a tenant manifest in projection ConfigMaps (`<tenantId>.json`).
#[must_use]
pub fn manifest_key(tenant_id: &str) -> String {
    format!("{tenant_id}.json")
}

/// The live `WaddleTenant`s of one server and the projections they own.
#[derive(Debug, Clone, Default)]
pub struct ServerTenantSnapshot {
    /// `WaddleTenant`s referencing the server, including terminating ones.
    pub tenants: Vec<WaddleTenant>,
    /// Projection ConfigMaps labelled for the server.
    pub projections: Vec<ConfigMap>,
    /// `WaddleTenant`s of other servers in the namespace. Their `tenantId` is reserved
    /// too: servers in one namespace may share an OpenFGA instance, where the store
    /// `waddle-tenant-<tenantId>` would be shared.
    pub other_servers: Vec<WaddleTenant>,
    /// Current `<server>-tenants` data: what the server serves right now.
    pub served: BTreeMap<String, String>,
}

impl ServerTenantSnapshot {
    /// Lists the server's `WaddleTenant`s and projection ConfigMaps in `ns`.
    ///
    /// # Errors
    /// Returns [`OperatorError::Kube`] on list failures.
    pub async fn load(client: &Client, ns: &str, server_name: &str) -> Result<Self, OperatorError> {
        let (tenants, other_servers) = Api::<WaddleTenant>::namespaced(client.clone(), ns)
            .list(&ListParams::default())
            .await
            .map_err(|source| OperatorError::Kube {
                context: "list WaddleTenants of server",
                source,
            })?
            .items
            .into_iter()
            .partition(|wt| wt.spec.server_ref.name == server_name);
        let selector = format!(
            "{COMPONENT_LABEL}={PROJECTION_COMPONENT},{}={server_name}",
            resources::SERVER_LABEL
        );
        let projections = Api::<ConfigMap>::namespaced(client.clone(), ns)
            .list(&ListParams::default().labels(&selector))
            .await
            .map_err(|source| OperatorError::Kube {
                context: "list tenant projection ConfigMaps of server",
                source,
            })?
            .items;
        let served = Api::<ConfigMap>::namespaced(client.clone(), ns)
            .get_opt(&resources::tenants_config_map_name_for_server(server_name))
            .await
            .map_err(|source| OperatorError::Kube {
                context: "get server aggregated tenants ConfigMap",
                source,
            })?
            .and_then(|cm| cm.data)
            .unwrap_or_default();
        Ok(Self {
            tenants,
            projections,
            other_servers,
            served,
        })
    }

    /// The projection `wt` currently publishes (its own ConfigMap, owned by its UID).
    ///
    /// While the tenant has no projection ConfigMap at all (this operator version has not
    /// reconciled it yet, or the ConfigMap was deleted out of band), the manifest the
    /// server currently serves for its `tenantId` stands in for it, unless another tenant
    /// owns a projection with that key. A projection ConfigMap without the manifest key
    /// is an explicit withdrawal ([`withdraw_projection_config_map`]).
    #[must_use]
    pub fn projection_of(&self, wt: &WaddleTenant) -> Option<TenantProjectionSpec> {
        self.manifest_of(wt)
            .and_then(|raw| serde_json::from_str(&raw).ok())
    }

    /// The raw manifest `wt` currently publishes (see [`Self::projection_of`]).
    fn manifest_of(&self, wt: &WaddleTenant) -> Option<String> {
        let uid = wt.metadata.uid.as_deref()?;
        let key = manifest_key(&wt.spec.tenant_id);
        if let Some(own) = self.projections.iter().find(|cm| owned_by(cm, uid)) {
            return own.data.as_ref()?.get(&key).cloned();
        }
        let claimed_elsewhere = self
            .projections
            .iter()
            .any(|cm| !owned_by(cm, uid) && cm.data.as_ref().is_some_and(|d| d.contains_key(&key)));
        if claimed_elsewhere {
            return None;
        }
        self.served.get(&key).cloned()
    }
}

fn owned_by(cm: &ConfigMap, uid: &str) -> bool {
    cm.owner_references().iter().any(|o| o.uid == uid)
}

fn is_live(wt: &WaddleTenant) -> bool {
    wt.metadata.deletion_timestamp.is_none()
}

/// Orders tenants by age: the older `WaddleTenant` (earlier `creationTimestamp`, then
/// lower name) wins a contested claim that neither or both currently hold.
fn is_older(a: &WaddleTenant, b: &WaddleTenant) -> bool {
    let key = |wt: &WaddleTenant| {
        (
            wt.metadata.creation_timestamp.is_none(),
            wt.metadata.creation_timestamp.as_ref().map(|t| t.0),
            wt.metadata.name.clone().unwrap_or_default(),
        )
    };
    key(a) < key(b)
}

/// A name another tenant of the same server holds or has priority on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimConflict {
    /// The contested name.
    pub claim: String,
    /// Name of the `WaddleTenant` that keeps it.
    pub holder: String,
    /// Whether `claim` is one of the tenant's hostnames rather than its `tenantId` or a
    /// component domain derived from it.
    pub is_hostname: bool,
    /// Whether the tenant's own projection publishes `claim` too. Only then must its
    /// projection be withdrawn; otherwise it keeps serving its last admitted projection
    /// and only the new claim is refused.
    pub held_by_me: bool,
}

/// Decides whether `me` may claim all of its names on its server.
///
/// A name is contested when another tenant of the server publishes it (in its
/// projection) or wants it (in a valid spec). The tenant whose projection already holds
/// the name keeps it, so adding or editing a tenant can never take a name from a serving
/// tenant. When neither or both hold it, the older tenant keeps it. A terminating tenant
/// keeps its names until its deletion (and the tombstone it leaves) completes, so a
/// replacement cannot pick up a store or data that is being retained or purged.
#[must_use]
pub fn find_claim_conflict(
    snapshot: &ServerTenantSnapshot,
    me: &WaddleTenant,
    server_calls: Option<&ServerCallsSpec>,
) -> Option<ClaimConflict> {
    let my_name = me.metadata.name.as_deref().unwrap_or_default();
    let mine = tenant_claims(&me.spec);
    let my_projected = snapshot
        .projection_of(me)
        .map(|p| p.claims())
        .unwrap_or_default();
    let my_identity: BTreeSet<String> = std::iter::once(me.spec.tenant_id.clone())
        .chain(
            TENANT_COMPONENT_PREFIXES
                .iter()
                .map(|p| format!("{p}.{}", me.spec.tenant_id)),
        )
        .collect();

    // Another server's tenant with the same tenantId keeps it if it was there first.
    if let Some(other) = snapshot.other_servers.iter().find(|other| {
        other.spec.tenant_id == me.spec.tenant_id
            && my_projected.is_empty()
            && (!is_live(other)
                || other
                    .status
                    .as_ref()
                    .is_some_and(|s| s.openfga_store_id.is_some())
                || is_older(other, me))
    }) {
        return Some(ClaimConflict {
            claim: me.spec.tenant_id.clone(),
            holder: format!(
                "{} (server {})",
                other.metadata.name.as_deref().unwrap_or_default(),
                other.spec.server_ref.name
            ),
            is_hostname: false,
            held_by_me: false,
        });
    }

    for other in &snapshot.tenants {
        let other_name = other.metadata.name.as_deref().unwrap_or_default();
        if other_name == my_name {
            continue;
        }
        let other_projected = snapshot
            .projection_of(other)
            .map(|p| p.claims())
            .unwrap_or_default();
        let other_desired = if validate_tenant_spec(&other.spec).is_ok()
            && server_calls.is_none_or(|calls| {
                validate_tenant_calls_against_server(&other.spec, calls).is_ok()
            }) {
            tenant_claims(&other.spec)
        } else {
            BTreeSet::new()
        };
        for claim in &mine {
            let other_holds = other_projected.contains(claim);
            if !other_holds && !other_desired.contains(claim) {
                continue;
            }
            let other_wins = match (my_projected.contains(claim), other_holds) {
                (true, false) => false,
                (false, true) => true,
                _ => !is_live(other) || is_older(other, me),
            };
            if other_wins {
                return Some(ClaimConflict {
                    claim: claim.clone(),
                    holder: other_name.to_owned(),
                    is_hostname: !my_identity.contains(claim),
                    held_by_me: my_projected.contains(claim),
                });
            }
        }
    }
    None
}

/// The `<server>-tenants` data the server should see: the manifests of live tenants of
/// `server_name` (from the projection ConfigMaps they own) and a purge request for each
/// `Purge` tombstone of the server whose `tenantId` is not live again.
///
/// Claims are arbitrated again here: tenants are taken oldest first and a manifest that
/// shares any name with one already taken is left out. Two reconciles admitting
/// overlapping tenants at the same time can therefore never put two manifests with one
/// hostname in front of the server, which would refuse the whole reload.
///
/// A live tenant is only removed by an explicit withdrawal: its projection ConfigMap
/// exists without a manifest key ([`withdraw_projection_config_map`]). While a live
/// tenant has no projection ConfigMap at all, the manifest the server serves for it
/// (`snapshot.served`) is kept until its own reconcile writes a projection.
#[must_use]
pub fn desired_server_tenants_data(
    snapshot: &ServerTenantSnapshot,
    tombstones: &BTreeMap<String, TenantTombstone>,
    server_name: &str,
) -> BTreeMap<String, String> {
    let mut live: Vec<&WaddleTenant> = snapshot.tenants.iter().filter(|wt| is_live(wt)).collect();
    live.sort_by(|a, b| {
        if is_older(a, b) {
            std::cmp::Ordering::Less
        } else if is_older(b, a) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });

    let mut data = BTreeMap::new();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for wt in live {
        let key = manifest_key(&wt.spec.tenant_id);
        let Some(manifest) = snapshot.manifest_of(wt) else {
            continue;
        };
        // A manifest this operator cannot parse still claims at least its tenantId; it
        // is kept rather than dropped, because dropping it takes the tenant offline.
        let claims = serde_json::from_str::<TenantProjectionSpec>(&manifest).map_or_else(
            |_| BTreeSet::from([wt.spec.tenant_id.clone()]),
            |p| p.claims(),
        );
        if claims.iter().any(|claim| taken.contains(claim)) || data.contains_key(&key) {
            continue;
        }
        taken.extend(claims);
        data.insert(key, manifest);
    }

    for tombstone in tombstones.values() {
        if tombstone.server_name != server_name
            || tombstone.deletion_policy != TenantDeletionPolicy::Purge
            || data.contains_key(&manifest_key(&tombstone.tenant_id))
        {
            continue;
        }
        if let Ok(request) =
            serde_json::to_string_pretty(&TenantPurgeRequest::from_tombstone(tombstone))
        {
            data.insert(
                format!("{}{PURGE_REQUEST_KEY_SUFFIX}", tombstone.tenant_id),
                request,
            );
        }
    }
    data
}

/// Rebuilds `<server>-tenants` from the server's live projections and tombstones.
///
/// Reads the ConfigMap first and writes it back with its `resourceVersion`, so a
/// concurrent rebuild from another tenant's reconcile makes this write fail and retry
/// with fresh data instead of overwriting newer state.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or Kubernetes API failures.
pub async fn sync_server_tenants_config_map(
    client: &Client,
    ns: &str,
    server_name: &str,
    ws: Option<&WaddleServer>,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let cm_name = resources::tenants_config_map_name_for_server(server_name);
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);

    for _ in 0..MAX_WRITE_ATTEMPTS {
        let existing = cm_api
            .get_opt(&cm_name)
            .await
            .map_err(|source| OperatorError::Kube {
                context: "get server aggregated tenants ConfigMap",
                source,
            })?;
        let mut snapshot = ServerTenantSnapshot::load(client, ns, server_name).await?;
        // Judge against the exact version this write replaces.
        snapshot.served = existing
            .as_ref()
            .and_then(|cm| cm.data.clone())
            .unwrap_or_default();
        let tombstones = crate::tenant_tombstone::load_tombstones(client, ns).await?;
        let desired = desired_server_tenants_data(&snapshot, &tombstones, server_name);

        let result = match existing {
            Some(mut cm) => {
                if cm.data.clone().unwrap_or_default() == desired {
                    return Ok(());
                }
                cm.data = Some(desired);
                leadership.ensure_valid()?;
                cm_api
                    .replace(&cm_name, &PostParams::default(), &cm)
                    .await
                    .map(|_| ())
            }
            None => {
                // Without its WaddleServer nobody mounts the ConfigMap; do not leave an
                // ownerless one behind.
                if desired.is_empty() || ws.is_none() {
                    return Ok(());
                }
                let mut labels = BTreeMap::new();
                labels.insert(
                    resources::MANAGED_BY_LABEL.to_owned(),
                    resources::MANAGED_BY_VALUE.to_owned(),
                );
                labels.insert(resources::SERVER_LABEL.to_owned(), server_name.to_owned());
                let owner_references: Option<Vec<OwnerReference>> = ws
                    .and_then(|ws| resources::owner_reference(ws).ok())
                    .map(|owner| vec![owner]);
                let cm = ConfigMap {
                    metadata: ObjectMeta {
                        name: Some(cm_name.clone()),
                        labels: Some(labels),
                        owner_references,
                        ..ObjectMeta::default()
                    },
                    data: Some(desired),
                    ..ConfigMap::default()
                };
                leadership.ensure_valid()?;
                cm_api.create(&PostParams::default(), &cm).await.map(|_| ())
            }
        };
        match result {
            Ok(()) => return Ok(()),
            Err(kube::Error::Api(status)) if status.code == 409 => {}
            // Nothing can be created in a terminating namespace, and nothing there will
            // read the ConfigMap again.
            Err(kube::Error::Api(status)) if is_namespace_terminating(&status) => return Ok(()),
            Err(source) => {
                return Err(OperatorError::Kube {
                    context: "write server aggregated tenants ConfigMap",
                    source,
                });
            }
        }
    }
    Err(OperatorError::InvalidClusterState(format!(
        "ConfigMap {cm_name} kept changing during {MAX_WRITE_ATTEMPTS} write attempts"
    )))
}

/// Whether the API refused a write because the namespace is being deleted.
#[must_use]
pub fn is_namespace_terminating(status: &kube::core::Status) -> bool {
    status.code == 403
        && (status.reason == "Forbidden" || status.reason.is_empty())
        && status.message.contains("terminat")
}

fn projection_labels(wt: &WaddleTenant) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    labels.insert(
        resources::MANAGED_BY_LABEL.to_owned(),
        resources::MANAGED_BY_VALUE.to_owned(),
    );
    labels.insert(COMPONENT_LABEL.to_owned(), PROJECTION_COMPONENT.to_owned());
    labels.insert(
        resources::SERVER_LABEL.to_owned(),
        wt.spec.server_ref.name.clone(),
    );
    // A label value holds at most 63 characters; longer tenant IDs stay in the annotation.
    if wt.spec.tenant_id.len() <= MAX_LABEL_VALUE_LEN {
        labels.insert(
            resources::TENANT_LABEL.to_owned(),
            wt.spec.tenant_id.clone(),
        );
    }
    labels
}

/// Server-side applies the tenant's projection ConfigMap `waddle-tenant-<cr-name>`.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss, missing metadata, or API failures.
pub async fn apply_projection_config_map(
    client: &Client,
    ns: &str,
    wt: &WaddleTenant,
    projection_json: &str,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let cr_name = resources::tenant_name(wt)?;
    let cm_name = resources::tenant_projection_config_map_name(cr_name);
    let owner = resources::tenant_owner_reference(wt)?;

    let labels = projection_labels(wt);
    let mut annotations = BTreeMap::new();
    annotations.insert(
        resources::TENANT_LABEL.to_owned(),
        wt.spec.tenant_id.clone(),
    );

    let mut data = BTreeMap::new();
    data.insert(manifest_key(&wt.spec.tenant_id), projection_json.to_owned());

    let cm = ConfigMap {
        metadata: ObjectMeta {
            name: Some(cm_name.clone()),
            labels: Some(labels),
            annotations: Some(annotations),
            owner_references: Some(vec![owner]),
            ..ObjectMeta::default()
        },
        data: Some(data),
        ..ConfigMap::default()
    };

    leadership.ensure_valid()?;
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    let params = PatchParams::apply(FIELD_MANAGER_TENANT).force();
    cm_api
        .patch(&cm_name, &params, &Patch::Apply(&cm))
        .await
        .map_err(|source| OperatorError::Kube {
            context: "apply tenant projection ConfigMap",
            source,
        })?;
    Ok(())
}

/// Withdraws the tenant from its server: its projection ConfigMap is kept (or created)
/// without a manifest key, which tells every `<server>-tenants` rebuild to leave the
/// tenant out. Only a ConfigMap the tenant owns is touched.
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss, missing metadata, or API failures.
pub async fn withdraw_projection_config_map(
    client: &Client,
    ns: &str,
    wt: &WaddleTenant,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let cr_name = resources::tenant_name(wt)?;
    let cm_name = resources::tenant_projection_config_map_name(cr_name);
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    let existing = cm_api
        .get_opt(&cm_name)
        .await
        .map_err(|source| OperatorError::Kube {
            context: "get tenant projection ConfigMap for withdrawal",
            source,
        })?;
    let result = match existing {
        Some(mut cm) => {
            let uid = wt.metadata.uid.as_deref().unwrap_or_default();
            if !owned_by(&cm, uid) || cm.data.as_ref().is_none_or(BTreeMap::is_empty) {
                return Ok(());
            }
            cm.data = Some(BTreeMap::new());
            leadership.ensure_valid()?;
            cm_api
                .replace(&cm_name, &PostParams::default(), &cm)
                .await
                .map(|_| ())
        }
        None => {
            let cm = ConfigMap {
                metadata: ObjectMeta {
                    name: Some(cm_name.clone()),
                    labels: Some(projection_labels(wt)),
                    owner_references: Some(vec![resources::tenant_owner_reference(wt)?]),
                    ..ObjectMeta::default()
                },
                data: Some(BTreeMap::new()),
                ..ConfigMap::default()
            };
            leadership.ensure_valid()?;
            cm_api.create(&PostParams::default(), &cm).await.map(|_| ())
        }
    };
    match result {
        Ok(()) => Ok(()),
        // A concurrent write re-runs the reconcile; the next pass withdraws again.
        Err(kube::Error::Api(status)) if status.code == 409 => {
            Err(OperatorError::InvalidClusterState(format!(
                "ConfigMap {cm_name} changed during withdrawal; retrying"
            )))
        }
        Err(source) => Err(OperatorError::Kube {
            context: "withdraw tenant projection ConfigMap",
            source,
        }),
    }
}

/// Deletes the tenant's projection ConfigMap when it owns it (used once the tenant is
/// terminating; a terminating tenant is never projected).
///
/// # Errors
/// Returns [`OperatorError`] on leadership loss or Kubernetes API failures.
pub async fn delete_projection_config_map(
    client: &Client,
    ns: &str,
    wt: &WaddleTenant,
    leadership: &LeadershipFence,
) -> Result<(), OperatorError> {
    let cr_name = resources::tenant_name(wt)?;
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    let proj_name = resources::tenant_projection_config_map_name(cr_name);
    let Some(existing_cm) =
        cm_api
            .get_opt(&proj_name)
            .await
            .map_err(|source| OperatorError::Kube {
                context: "get tenant projection ConfigMap for cleanup",
                source,
            })?
    else {
        return Ok(());
    };
    let owned = wt
        .metadata
        .uid
        .as_deref()
        .is_none_or(|uid| owned_by(&existing_cm, uid));
    if !owned {
        return Ok(());
    }
    leadership.ensure_valid()?;
    let params = DeleteParams {
        preconditions: existing_cm.uid().map(|uid| Preconditions {
            uid: Some(uid),
            resource_version: None,
        }),
        ..DeleteParams::default()
    };
    match cm_api.delete(&proj_name, &params).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
        Err(source) => Err(OperatorError::Kube {
            context: "delete tenant projection ConfigMap",
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use serde_json::json;

    use super::*;

    fn tenant(name: &str, uid: &str, created: &str, spec: serde_json::Value) -> WaddleTenant {
        serde_json::from_value(json!({
            "apiVersion": "waddle.social/v1alpha1",
            "kind": "WaddleTenant",
            "metadata": {
                "name": name,
                "namespace": "waddle-next",
                "uid": uid,
                "creationTimestamp": created
            },
            "spec": spec
        }))
        .expect("tenant")
    }

    fn spec(tenant_id: &str, hostnames: &[&str]) -> serde_json::Value {
        json!({
            "serverRef": { "name": "waddle" },
            "tenantId": tenant_id,
            "admins": [format!("rawkode@{tenant_id}")],
            "ingress": { "mode": "Disabled", "hostnames": hostnames }
        })
    }

    fn projection(wt: &WaddleTenant) -> ConfigMap {
        let manifest =
            TenantProjectionSpec::for_tenant(wt, None, None, wt.spec.effective_hostnames());
        let name = wt.metadata.name.clone().unwrap_or_default();
        serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {
                "name": format!("waddle-tenant-{name}"),
                "namespace": "waddle-next",
                "ownerReferences": [{
                    "apiVersion": "waddle.social/v1alpha1",
                    "kind": "WaddleTenant",
                    "name": name,
                    "uid": wt.metadata.uid.clone().unwrap_or_default()
                }]
            },
            "data": { manifest_key(&wt.spec.tenant_id): serde_json::to_string(&manifest).expect("json") }
        }))
        .expect("configmap")
    }

    #[test]
    fn a_serving_tenant_keeps_its_names_against_an_older_newcomer() {
        // `squatter` is older but `serving` already publishes the hostname.
        let squatter = tenant(
            "squatter",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("other.example", &["chat.example"]),
        );
        let serving = tenant(
            "serving",
            "uid-b",
            "2026-06-01T00:00:00Z",
            spec("chat.example", &[]),
        );
        let snapshot = ServerTenantSnapshot {
            tenants: vec![squatter.clone(), serving.clone()],
            projections: vec![projection(&serving)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        assert_eq!(find_claim_conflict(&snapshot, &serving, None), None);
        let conflict = find_claim_conflict(&snapshot, &squatter, None).expect("squatter blocked");
        assert_eq!(conflict.holder, "serving");
        assert_eq!(conflict.claim, "chat.example");
        assert!(conflict.is_hostname);
    }

    #[test]
    fn the_older_tenant_wins_when_nobody_holds_the_name() {
        let first = tenant(
            "first",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        let second = tenant(
            "second",
            "uid-b",
            "2026-02-01T00:00:00Z",
            spec("muc.waddle.social", &[]),
        );
        let snapshot = ServerTenantSnapshot {
            tenants: vec![first.clone(), second.clone()],
            projections: Vec::new(),
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        assert_eq!(find_claim_conflict(&snapshot, &first, None), None);
        let conflict = find_claim_conflict(&snapshot, &second, None).expect("second blocked");
        assert_eq!(conflict.holder, "first");
        assert!(
            !conflict.is_hostname,
            "a component-domain clash is a tenantId clash"
        );
    }

    #[test]
    fn terminating_tenants_block_until_gone_and_invalid_tenants_do_not() {
        let mut leaving = tenant(
            "leaving",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        leaving.metadata.deletion_timestamp =
            Some(Time("2026-11-28T00:00:00Z".parse().expect("timestamp")));
        let invalid = tenant(
            "invalid",
            "uid-c",
            "2026-01-02T00:00:00Z",
            json!({ "serverRef": { "name": "waddle" }, "tenantId": "waddle.social", "admins": [] }),
        );
        let newcomer = tenant(
            "newcomer",
            "uid-b",
            "2026-06-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        let snapshot = ServerTenantSnapshot {
            tenants: vec![leaving.clone(), invalid.clone(), newcomer.clone()],
            projections: vec![projection(&leaving)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        assert_eq!(
            find_claim_conflict(&snapshot, &newcomer, None).map(|c| c.holder),
            Some("leaving".to_owned())
        );

        let snapshot = ServerTenantSnapshot {
            tenants: vec![invalid, newcomer.clone()],
            projections: Vec::new(),
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        assert_eq!(find_claim_conflict(&snapshot, &newcomer, None), None);
    }

    #[test]
    fn out_of_bounds_calls_do_not_claim_new_names_on_a_known_server() {
        let mut invalid_spec = spec("waddle.social", &[]);
        invalid_spec["calls"] = json!({ "auditRetentionDays": 29 });
        let invalid = tenant("invalid", "uid-a", "2026-01-01T00:00:00Z", invalid_spec);
        let newcomer = tenant(
            "newcomer",
            "uid-b",
            "2026-06-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        assert!(validate_tenant_spec(&invalid.spec).is_ok());
        let snapshot = ServerTenantSnapshot {
            tenants: vec![invalid, newcomer.clone()],
            ..ServerTenantSnapshot::default()
        };
        assert_eq!(
            find_claim_conflict(&snapshot, &newcomer, None).map(|c| c.holder),
            Some("invalid".to_owned()),
            "without a server, the fixed spec ranges still apply"
        );
        assert_eq!(
            find_claim_conflict(&snapshot, &newcomer, Some(&ServerCallsSpec::default())),
            None,
            "the effective server minimum is 30"
        );
    }

    #[test]
    fn legacy_served_manifests_with_out_of_bounds_calls_are_kept() {
        let mut invalid_spec = spec("waddle.social", &[]);
        invalid_spec["calls"] = json!({ "auditRetentionDays": 29 });
        let mut wt = tenant("legacy", "uid-a", "2026-01-01T00:00:00Z", invalid_spec);
        assert!(
            validate_tenant_calls_against_server(&wt.spec, &ServerCallsSpec::default()).is_err()
        );
        wt.status = Some(waddle_operator_crd::WaddleTenantStatus {
            lease_epoch: Some(1),
            ..waddle_operator_crd::WaddleTenantStatus::default()
        });
        // This manifest can be read by the server, but misses fields the operator's
        // current TenantProjectionSpec requires.
        let manifest = json!({
            "tenantId": wt.spec.tenant_id,
            "admins": wt.spec.admins,
            "calls": { "auditRetentionDays": 29 }
        });
        let key = manifest_key(&wt.spec.tenant_id);
        let snapshot = ServerTenantSnapshot {
            tenants: vec![wt],
            served: BTreeMap::from([(key, manifest.to_string())]),
            ..ServerTenantSnapshot::default()
        };
        assert!(serde_json::from_value::<TenantProjectionSpec>(manifest.clone()).is_err());
        let tombstones = BTreeMap::from([(
            "waddle.social".to_owned(),
            TenantTombstone {
                tenant_id: "waddle.social".to_owned(),
                server_name: "waddle".to_owned(),
                tenant_name: "previous".to_owned(),
                tenant_uid: "uid-previous".to_owned(),
                deletion_policy: TenantDeletionPolicy::Purge,
                deleted_at: "2025-11-28T00:00:00Z".to_owned(),
                openfga_store_id: None,
                openfga_store_deleted: true,
            },
        )]);
        assert_eq!(
            desired_server_tenants_data(&snapshot, &tombstones, "waddle"),
            snapshot.served,
            "a live legacy manifest keeps serving and is not replaced by a purge request"
        );
    }

    #[test]
    fn an_edit_that_conflicts_keeps_the_serving_projection_and_overlaps_never_reach_the_server() {
        let a = tenant(
            "a",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &["waddle.social"]),
        );
        let b = tenant(
            "b",
            "uid-b",
            "2026-02-01T00:00:00Z",
            spec("rawkode.chat", &["waddle.rawkode.chat"]),
        );
        let mut a_edited = a.clone();
        if let Some(ingress) = a_edited.spec.ingress.as_mut() {
            ingress.hostnames.push("waddle.rawkode.chat".to_owned());
        }
        let snapshot = ServerTenantSnapshot {
            tenants: vec![a_edited.clone(), b.clone()],
            projections: vec![projection(&a), projection(&b)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        let conflict = find_claim_conflict(&snapshot, &a_edited, None).expect("edit refused");
        assert_eq!(conflict.holder, "b");
        assert!(!conflict.held_by_me, "a keeps serving its last projection");

        // Two overlapping projections (a race) never both reach the server: the older wins.
        let snapshot = ServerTenantSnapshot {
            tenants: vec![a_edited.clone(), b.clone()],
            projections: vec![projection(&a_edited), projection(&b)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        let data = desired_server_tenants_data(&snapshot, &BTreeMap::new(), "waddle");
        let keys: Vec<&str> = data.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["waddle.social.json"]);
    }

    #[test]
    fn extension_module_settings_are_projected_per_tenant() {
        let module = |tenant: &str| {
            json!({ "enabledPlugins": ["github-bot"], "modules": { "github-bot": {
                "config": { "org": tenant },
                "configSecretFiles": { "api_token": format!("/secrets/{tenant}/token") },
                "providerRoomGrants": [format!("general@muc.{tenant}")],
                "providerWebhooks": { "github": { "secretFile": format!("/secrets/{tenant}/hook") } }
            } } })
        };
        let mut waddle = spec("waddle.social", &[]);
        waddle["extensions"] = module("waddle.social");
        let mut rawkode = spec("rawkode.chat", &["waddle.rawkode.chat"]);
        rawkode["extensions"] = module("rawkode.chat");
        let a = tenant("waddle-social", "uid-a", "2026-01-01T00:00:00Z", waddle);
        let b = tenant("rawkode-chat", "uid-b", "2026-02-01T00:00:00Z", rawkode);
        let snapshot = ServerTenantSnapshot {
            tenants: vec![a.clone(), b.clone()],
            projections: vec![projection(&a), projection(&b)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        let data = desired_server_tenants_data(&snapshot, &BTreeMap::new(), "waddle");
        for (file, tenant_id) in [
            ("waddle.social.json", "waddle.social"),
            ("rawkode.chat.json", "rawkode.chat"),
        ] {
            let manifest: serde_json::Value = serde_json::from_str(&data[file]).expect("manifest");
            let settings = &manifest["extensions"]["modules"]["github-bot"];
            assert_eq!(settings["config"], json!({ "org": tenant_id }));
            assert_eq!(
                settings["configSecretFiles"]["api_token"],
                json!(format!("/secrets/{tenant_id}/token"))
            );
            assert_eq!(
                settings["providerRoomGrants"],
                json!([format!("general@muc.{tenant_id}")])
            );
            assert_eq!(
                settings["providerWebhooks"]["github"]["secretFile"],
                json!(format!("/secrets/{tenant_id}/hook"))
            );
        }
    }

    #[test]
    fn federation_trusted_homes_are_projected_per_tenant() {
        let mut waddle = spec("waddle.social", &[]);
        waddle["federation"] = json!({ "trustedHomes": ["home.example", "other.example"] });
        let rawkode = spec("rawkode.chat", &["waddle.rawkode.chat"]);
        let a = tenant("waddle-social", "uid-a", "2026-01-01T00:00:00Z", waddle);
        let b = tenant("rawkode-chat", "uid-b", "2026-02-01T00:00:00Z", rawkode);
        let snapshot = ServerTenantSnapshot {
            tenants: vec![a.clone(), b.clone()],
            projections: vec![projection(&a), projection(&b)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        // Trusted homes are not claims: another tenant listing the same domain never conflicts.
        assert_eq!(find_claim_conflict(&snapshot, &a, None), None);
        let data = desired_server_tenants_data(&snapshot, &BTreeMap::new(), "waddle");
        let waddle_manifest: serde_json::Value =
            serde_json::from_str(&data["waddle.social.json"]).expect("manifest");
        assert_eq!(
            waddle_manifest["federation"]["trustedHomes"],
            json!(["home.example", "other.example"])
        );
        let rawkode_manifest: serde_json::Value =
            serde_json::from_str(&data["rawkode.chat.json"]).expect("manifest");
        assert!(
            rawkode_manifest.get("federation").is_none(),
            "a tenant that lists no trusted homes projects none: {rawkode_manifest}"
        );
    }

    #[test]
    fn declared_rooms_are_projected_into_the_manifest() {
        let mut waddle = spec("waddle.social", &[]);
        waddle["rooms"] = json!([
            { "id": "chat", "name": "Chat", "default": true },
            { "id": "announcements", "name": "Announcements", "kind": "announcement" },
            { "id": "github-actions", "posting": "owners" }
        ]);
        let wt = tenant("waddle-social", "uid-a", "2026-01-01T00:00:00Z", waddle);
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &wt,
            None,
            None,
            wt.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert_eq!(
            manifest["rooms"],
            json!([
                { "id": "chat", "name": "Chat", "kind": "text", "default": true },
                { "id": "announcements", "name": "Announcements", "kind": "announcement" },
                { "id": "github-actions", "kind": "text", "posting": "owners" }
            ])
        );

        // A tenant that declares no rooms projects none: the server's built-in
        // rooms apply.
        let plain = tenant(
            "rawkode-chat",
            "uid-b",
            "2026-01-01T00:00:00Z",
            spec("rawkode.chat", &[]),
        );
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &plain,
            None,
            None,
            plain.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert!(manifest.get("rooms").is_none());
    }

    #[test]
    fn push_credentials_are_projected_into_the_manifest() {
        let mut waddle = spec("waddle.social", &[]);
        waddle["push"] = json!({
            "apns": {
                "keyFile": "/var/run/tenant-secrets/waddle.social/apns.p8",
                "teamId": "TEAMA00000",
                "keyId": "KEYA000000",
                "bundleId": "social.waddle.app"
            },
            "fcm": {
                "serviceAccountFile": "/var/run/tenant-secrets/waddle.social/fcm.json",
                "projectId": "waddle-social",
                "appId": "social.waddle.app.android"
            }
        });
        let wt = tenant("waddle-social", "uid-a", "2026-01-01T00:00:00Z", waddle);
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &wt,
            None,
            None,
            wt.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert_eq!(
            manifest["push"],
            wt.spec
                .push
                .as_ref()
                .map_or(json!(null), |p| serde_json::to_value(p).expect("push"))
        );
        assert_eq!(manifest["push"]["apns"]["teamId"], json!("TEAMA00000"));
        assert_eq!(
            manifest["push"]["fcm"]["serviceAccountFile"],
            json!("/var/run/tenant-secrets/waddle.social/fcm.json")
        );

        // A tenant without credentials projects no push block.
        let plain = tenant(
            "rawkode-chat",
            "uid-b",
            "2026-01-01T00:00:00Z",
            spec("rawkode.chat", &[]),
        );
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &plain,
            None,
            None,
            plain.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert!(manifest.get("push").is_none());
    }

    #[test]
    fn calls_policy_and_dedicated_sfu_are_projected_into_the_manifest() {
        let mut waddle = spec("waddle.social", &[]);
        waddle["calls"] = json!({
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
                "wsUrl": "wss://livekit.waddle.social",
                "apiKey": "APIa1b2c3",
                "apiSecretFile": "livekit-api-secret",
                "webhookSecretFile": "livekit-webhook-secret",
                "turnHost": "turn.waddle.social",
                "turnTlsPort": 443,
                "turnUdpPort": 3478,
                "turnSharedSecretFile": "livekit-turn-secret"
            }
        });
        let wt = tenant("waddle-social", "uid-a", "2026-01-01T00:00:00Z", waddle);
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &wt,
            None,
            None,
            wt.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert_eq!(
            manifest["calls"],
            json!({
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
                    "wsUrl": "wss://livekit.waddle.social",
                    "apiKey": "APIa1b2c3",
                    "apiSecretFile": "livekit-api-secret",
                    "webhookSecretFile": "livekit-webhook-secret",
                    "turnHost": "turn.waddle.social",
                    "turnTlsPort": 443,
                    "turnUdpPort": 3478,
                    "turnSharedSecretFile": "livekit-turn-secret"
                }
            })
        );

        // Only what is set is projected; calls default to enabled.
        let mut partial = spec("rawkode.chat", &[]);
        partial["calls"] = json!({ "maxConcurrentRooms": 2 });
        let wt = tenant("rawkode-chat", "uid-c", "2026-01-01T00:00:00Z", partial);
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &wt,
            None,
            None,
            wt.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert_eq!(
            manifest["calls"],
            json!({ "enabled": true, "maxConcurrentRooms": 2 })
        );

        // A tenant without a calls block projects none.
        let plain = tenant(
            "rawkode-chat",
            "uid-b",
            "2026-01-01T00:00:00Z",
            spec("rawkode.chat", &[]),
        );
        let manifest = serde_json::to_value(TenantProjectionSpec::for_tenant(
            &plain,
            None,
            None,
            plain.spec.effective_hostnames(),
        ))
        .expect("manifest");
        assert!(manifest.get("calls").is_none());
    }

    #[test]
    fn a_tenant_id_is_reserved_across_servers_of_one_namespace() {
        let first = tenant(
            "first",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        let mut elsewhere = tenant(
            "elsewhere",
            "uid-b",
            "2026-02-01T00:00:00Z",
            spec("waddle.social", &["other.example"]),
        );
        elsewhere.spec.server_ref.name = "staging".to_owned();
        let snapshot = ServerTenantSnapshot {
            tenants: vec![elsewhere.clone()],
            projections: Vec::new(),
            other_servers: vec![first],
            served: BTreeMap::new(),
        };
        let conflict = find_claim_conflict(&snapshot, &elsewhere, None).expect("reserved");
        assert_eq!(conflict.claim, "waddle.social");
        assert_eq!(conflict.holder, "first (server waddle)");
    }

    #[test]
    fn aggregated_data_holds_only_live_owned_manifests_and_pending_purges() {
        let live = tenant(
            "live",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        let mut leaving = tenant(
            "leaving",
            "uid-b",
            "2026-01-02T00:00:00Z",
            spec("example.waddle.social", &[]),
        );
        leaving.metadata.deletion_timestamp =
            Some(Time("2026-11-28T00:00:00Z".parse().expect("timestamp")));
        let orphan = tenant(
            "orphan",
            "uid-gone",
            "2026-01-03T00:00:00Z",
            spec("rawkode.chat", &[]),
        );
        let snapshot = ServerTenantSnapshot {
            tenants: vec![live.clone(), leaving.clone()],
            projections: vec![projection(&live), projection(&leaving), projection(&orphan)],
            other_servers: Vec::new(),
            served: BTreeMap::new(),
        };
        let mut tombstones = BTreeMap::new();
        tombstones.insert(
            "purged.example".to_owned(),
            TenantTombstone {
                tenant_id: "purged.example".to_owned(),
                server_name: "waddle".to_owned(),
                tenant_name: "purged".to_owned(),
                tenant_uid: "uid-p".to_owned(),
                deletion_policy: TenantDeletionPolicy::Purge,
                deleted_at: "2026-11-28T00:00:00Z".to_owned(),
                openfga_store_id: None,
                openfga_store_deleted: false,
            },
        );
        tombstones.insert(
            "retained.example".to_owned(),
            TenantTombstone {
                tenant_id: "retained.example".to_owned(),
                server_name: "waddle".to_owned(),
                tenant_name: "retained".to_owned(),
                tenant_uid: "uid-r".to_owned(),
                deletion_policy: TenantDeletionPolicy::Retain,
                deleted_at: "2026-11-28T00:00:00Z".to_owned(),
                openfga_store_id: Some("01STORE".to_owned()),
                openfga_store_deleted: false,
            },
        );

        let mut snapshot = snapshot;
        snapshot
            .served
            .insert("rawkode.chat.json".to_owned(), "{}".to_owned());
        let data = desired_server_tenants_data(&snapshot, &tombstones, "waddle");
        let keys: Vec<&str> = data.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["purged.example.purge", "waddle.social.json"],
            "the orphan's key goes: no live tenant owns rawkode.chat"
        );
    }

    #[test]
    fn a_live_tenant_keeps_its_key_and_names_until_it_is_withdrawn_explicitly() {
        // `squatter` is older by name order and wants `serving`'s component domain.
        let serving = tenant(
            "serving",
            "uid-a",
            "2026-01-01T00:00:00Z",
            spec("waddle.social", &[]),
        );
        let squatter = tenant(
            "a-squatter",
            "uid-b",
            "2026-01-01T00:00:00Z",
            spec("muc.waddle.social", &[]),
        );
        let manifest = projection(&serving)
            .data
            .and_then(|mut d| d.remove("waddle.social.json"))
            .expect("manifest");
        let served = BTreeMap::from([("waddle.social.json".to_owned(), manifest)]);

        // `serving` has no projection ConfigMap (first rollout, or deleted out of band):
        // what the server serves stands in for it, for the rebuild and for arbitration.
        let snapshot = ServerTenantSnapshot {
            tenants: vec![serving.clone(), squatter.clone()],
            projections: Vec::new(),
            other_servers: Vec::new(),
            served: served.clone(),
        };
        let data = desired_server_tenants_data(&snapshot, &BTreeMap::new(), "waddle");
        assert!(data.contains_key("waddle.social.json"));
        assert_eq!(
            find_claim_conflict(&snapshot, &squatter, None).map(|c| c.holder),
            Some("serving".to_owned())
        );
        assert_eq!(find_claim_conflict(&snapshot, &serving, None), None);

        // Withdrawn: the ConfigMap is there without a manifest key.
        let mut withdrawn = projection(&serving);
        withdrawn.data = Some(BTreeMap::new());
        let snapshot = ServerTenantSnapshot {
            tenants: vec![serving],
            projections: vec![withdrawn],
            other_servers: Vec::new(),
            served,
        };
        let data = desired_server_tenants_data(&snapshot, &BTreeMap::new(), "waddle");
        assert!(data.is_empty());
    }
}
