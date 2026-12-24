//! Production storage startup (ADR-0022): every tenant's durable state is its
//! own Turso database under one data directory, and there is no global store.
//!
//! The default tenant's database is opened before the server state exists. Its
//! services are the deployment-wide stores (`AppState::db_pool`, the inbox,
//! PubSub, Spaces, MAM, pending-delivery and push stores) so every consumer
//! that has not yet moved to its own tenant's runtime keeps working on the
//! default tenant's file. Every other accepted manifest tenant gets its own
//! file and services; one whose file cannot be provisioned or whose lineage
//! cannot be verified is disabled alone.

use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use tracing::{error, info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::ownership::{NodeIdentity, SharedNodeIdentity};

use crate::config::{LineageConfig, StorageConfig};
use crate::db::lineage::{self, LineageError, LineageUuid};
use crate::db::{Database, DatabaseError};
use crate::server::state::AppState;
use crate::server::tenant_purge::{TenantDataPurger, TenantPurgeRequest, TenantPurgeResult};
use crate::server::tenant_routing::{ResolvedTenant, TenantStorageProvisioner};
use crate::server::tenant_row_move::{move_stranded_rows, RowMoveReport, RowMoveTarget};
use crate::server::tenant_services::{TenantServices, TenantServicesFactory};

/// Open `tenant_id`'s services and bring its lineage under the operator's
/// action (`WADDLE_DB_LINEAGE_ACTION`), returning the old lineage an
/// `adopt=` action matched.
///
/// Verification is the caller's: the default tenant tolerates a tenant that
/// is not enrolled yet (the startup attestation gate then keeps the node
/// unready), every other tenant is disabled by it.
async fn open_and_bootstrap(
    factory: &TenantServicesFactory,
    lineage_config: &LineageConfig,
    tenant_id: &TenantId,
) -> anyhow::Result<(TenantServices, Option<LineageUuid>)> {
    let services = factory
        .open(tenant_id)
        .await
        .with_context(|| format!("open the database of tenant '{tenant_id}'"))?;
    let matched = lineage::bootstrap_tenant(services.db.global(), lineage_config)
        .await
        .with_context(|| format!("bootstrap the lineage of tenant '{tenant_id}'"))?;
    if let Some(matched) = matched {
        info!(tenant_id = %tenant_id, matched = %matched, "adopted tenant database lineage");
    }
    Ok((services, matched))
}

/// A tenant database that is open, enrolled and attested.
pub(crate) async fn open_verified(
    factory: &TenantServicesFactory,
    lineage_config: &LineageConfig,
    tenant_id: &TenantId,
) -> anyhow::Result<(TenantServices, Option<LineageUuid>)> {
    let (services, matched) = open_and_bootstrap(factory, lineage_config, tenant_id).await?;
    let attested = match lineage::verify_tenant(services.db.global(), lineage_config).await {
        Ok(attested) => attested,
        Err(DatabaseError::Lineage(LineageError::MissingRow))
            if lineage::enroll_if_never_activated(services.db.global(), lineage_config)
                .await
                .with_context(|| format!("enroll the new database of tenant '{tenant_id}'"))? =>
        {
            info!(tenant_id = %tenant_id, "enrolled the lineage of a tenant database that has never served");
            lineage::verify_tenant(services.db.global(), lineage_config)
                .await
                .with_context(|| format!("verify the lineage of tenant '{tenant_id}'"))?
        }
        Err(error) => {
            return Err(anyhow::Error::new(error)
                .context(format!("verify the lineage of tenant '{tenant_id}'")));
        }
    };
    services.note_lineage(attested.lineage_uuid);
    // The tenant's accounts are on its own database (ADR-0022): every
    // provisioning, session creation and offline-store write of the tenant
    // reads its ledger of retired JIDs, so an unreadable one disables the
    // tenant here rather than failing each of them later.
    crate::auth::retirement::verify_ledger_readable(services.db.global())
        .await
        .with_context(|| format!("read the retired-JID ledger of tenant '{tenant_id}'"))?;
    // Only a database attested as this deployment's is taken over: a
    // mis-pointed one keeps the sessions of whichever process owns them.
    factory
        .detach_previous_owners_once(tenant_id, &services)
        .await
        .with_context(|| {
            format!("detach the sessions a previous process left owned on tenant '{tenant_id}'")
        })?;
    Ok((services, matched))
}

/// Move the rows `deployment` (the default tenant's database) holds for each
/// tenant of `targets` to that tenant's database
/// ([`crate::server::tenant_row_move`]), before any of them is served.
/// `tenant_of` names the tenant an address is at. Nothing moves out of a
/// deployment database whose lineage does not verify as this deployment's.
/// No tenant of [`RowMoveReport::unmoved`] may be served.
pub(crate) async fn move_stranded_rows_into(
    deployment: &Database,
    lineage_config: &LineageConfig,
    default_tenant: &TenantId,
    targets: &[(TenantId, &TenantServices)],
    tenant_of: &(dyn Fn(&jid::BareJid) -> Option<TenantId> + Sync),
) -> RowMoveReport {
    let targets: Vec<RowMoveTarget> = targets
        .iter()
        .filter(|(tenant_id, _)| tenant_id != default_tenant)
        .map(|(tenant_id, services)| RowMoveTarget {
            tenant_id: tenant_id.clone(),
            db: services.db.global().clone(),
        })
        .collect();
    if targets.is_empty() {
        return RowMoveReport::default();
    }
    if let Err(error) = lineage::verify_tenant(deployment, lineage_config).await {
        warn!(%error, "the deployment's database lineage is not verified; stranded tenant rows are not moved");
        return RowMoveReport::default();
    }
    move_stranded_rows(deployment, default_tenant, &targets, tenant_of).await
}

/// The opened storage of a starting server: the default tenant's services and
/// what is needed to open every other tenant's.
pub struct TenantStorage {
    factory: TenantServicesFactory,
    lineage_config: LineageConfig,
    default_tenant: TenantId,
    default_services: Arc<TenantServices>,
    adopt_matched: Option<LineageUuid>,
}

impl TenantStorage {
    /// Create the data directory, provision (if absent) and open the default
    /// tenant's database, and bootstrap its lineage. A database whose lineage
    /// describes another deployment is refused; one with no lineage row yet
    /// is let through to the startup attestation gate, as an un-enrolled
    /// global database was.
    pub async fn open(
        config: &StorageConfig,
        default_tenant: &TenantId,
        lineage_config: &LineageConfig,
    ) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(&config.data_dir)
            .await
            .with_context(|| {
                format!(
                    "failed to create the tenant data directory {}",
                    config.data_dir.display()
                )
            })?;
        let factory = TenantServicesFactory::new(&config.data_dir)
            .with_node_identity(SharedNodeIdentity::new(NodeIdentity::local()));
        let (services, adopt_matched) =
            open_and_bootstrap(&factory, lineage_config, default_tenant).await?;
        match lineage::verify_tenant(services.db.global(), lineage_config).await {
            Ok(attested) => services.note_lineage(attested.lineage_uuid),
            Err(DatabaseError::Lineage(LineageError::MissingRow)) => {
                info!(
                    tenant_id = %default_tenant,
                    "default tenant database has no lineage row yet; startup attestation will hold the node unready until it is enrolled"
                );
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "refusing to serve: the lineage of the default tenant '{default_tenant}' database does not describe this deployment (mis-pointed data directory, unadopted restore, or missing WADDLE_DEPLOYMENT_UUID): {error}"
                ));
            }
        }
        // The server's startup detaches the default tenant's previous
        // owners on this database, once, after this lineage gate.
        factory.note_taken_over(default_tenant);
        info!(
            tenant_id = %default_tenant,
            data_dir = %config.data_dir.display(),
            "Opened the default tenant's database"
        );
        Ok(Self {
            factory,
            lineage_config: lineage_config.clone(),
            default_tenant: default_tenant.clone(),
            default_services: Arc::new(services),
            adopt_matched,
        })
    }

    pub(crate) fn default_tenant(&self) -> &TenantId {
        &self.default_tenant
    }

    pub(crate) fn default_services(&self) -> &Arc<TenantServices> {
        &self.default_services
    }

    pub(crate) fn adopt_matched(&self) -> Option<LineageUuid> {
        self.adopt_matched
    }

    /// Open every manifest tenant in `tenant_ids` other than the default
    /// tenant. A tenant whose database cannot be provisioned or verified is
    /// logged and left out of the result, so it is disabled alone.
    pub async fn open_tenants(
        &self,
        tenant_ids: impl IntoIterator<Item = TenantId>,
    ) -> Vec<(TenantId, Arc<TenantServices>, Option<LineageUuid>)> {
        let mut opened = Vec::new();
        for tenant_id in tenant_ids {
            if tenant_id == self.default_tenant {
                continue;
            }
            match open_verified(&self.factory, &self.lineage_config, &tenant_id).await {
                Ok((services, matched)) => {
                    info!(tenant_id = %tenant_id, "Opened tenant database");
                    opened.push((tenant_id, Arc::new(services), matched));
                }
                Err(error) => {
                    warn!(tenant_id = %tenant_id, error = %format!("{error:#}"), "failed to provision tenant database; its tenant is disabled");
                    waddle_xmpp::telemetry::reliability::add_tenant_manifest_rejected(
                        waddle_xmpp::telemetry::attributes::TenantManifestRejection::ProvisioningFailed,
                    );
                }
            }
        }
        opened
    }

    /// Move the rows the deployment's database holds for the tenants of
    /// `opened` (each verified by [`Self::open_tenants`]) to their own
    /// databases ([`move_stranded_rows_into`]), and leave out of `opened`
    /// every tenant whose rows did not all move: like one whose database did
    /// not open, it is disabled alone. `tenant_of` names the tenant an
    /// address is at.
    pub async fn move_stranded_rows(
        &self,
        opened: &mut Vec<(TenantId, Arc<TenantServices>, Option<LineageUuid>)>,
        tenant_of: &(dyn Fn(&jid::BareJid) -> Option<TenantId> + Sync),
    ) {
        let targets: Vec<(TenantId, &TenantServices)> = opened
            .iter()
            .map(|(tenant_id, services, _)| (tenant_id.clone(), services.as_ref()))
            .collect();
        let report = move_stranded_rows_into(
            self.default_services.db.global(),
            &self.lineage_config,
            &self.default_tenant,
            &targets,
            tenant_of,
        )
        .await;
        for tenant_id in &report.unmoved {
            error!(tenant_id = %tenant_id, "the tenant's rows on the deployment's database did not all move to its own database; its tenant is disabled");
            waddle_xmpp::telemetry::reliability::add_tenant_manifest_rejected(
                waddle_xmpp::telemetry::attributes::TenantManifestRejection::ProvisioningFailed,
            );
        }
        opened.retain(|(tenant_id, _, _)| !report.unmoved.contains(tenant_id));
    }

    /// The provisioner the tenants-directory reloader uses to open a tenant
    /// that appears after startup, and to release one that goes away.
    pub(crate) fn provisioner(&self, state: Arc<AppState>) -> Arc<dyn TenantStorageProvisioner> {
        Arc::new(TenantServicesProvisioner {
            factory: self.factory.clone(),
            lineage_config: self.lineage_config.clone(),
            purger: TenantDataPurger::new(
                self.factory.data_dir().to_path_buf(),
                Arc::clone(&state.blob_storage),
                self.default_tenant.clone(),
            ),
            state,
            default_tenant: self.default_tenant.clone(),
        })
    }
}

/// How long a released tenant's ingress authority may take to finish the
/// work it admitted before it is stopped.
const TENANT_INGRESS_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Stop the ingress authority of a tenant whose services were released, and
/// wait for the work it admitted, within [`TENANT_INGRESS_DRAIN`].
pub(crate) async fn drain_tenant_ingress(tenant_id: &TenantId, services: &TenantServices) {
    let Some(authority) = services.ingress() else {
        return;
    };
    if !authority.drain_and_join(TENANT_INGRESS_DRAIN).await {
        warn!(tenant_id = %tenant_id, "the released tenant's ingress authority did not drain in time; its unfinished work was stopped");
    }
}

/// Stop serving `tenant_id`, which the routing table no longer names, from
/// its services. Its data stays.
pub(crate) async fn release_tenant(state: &AppState, tenant_id: &TenantId) {
    if let Some(manager) = state.call_binding_manager() {
        manager.detach_tenant(tenant_id).await;
    }
    let held = state.take_tenant_services(tenant_id);
    state.reconcile_tenant_runtimes();
    if let Some(services) = held {
        drain_tenant_ingress(tenant_id, &services).await;
    }
}

/// Opens a tenant's database into the running server state.
struct TenantServicesProvisioner {
    state: Arc<AppState>,
    factory: TenantServicesFactory,
    lineage_config: LineageConfig,
    default_tenant: TenantId,
    purger: TenantDataPurger,
}

#[async_trait]
impl TenantStorageProvisioner for TenantServicesProvisioner {
    async fn ensure_tenant(&self, tenant: &ResolvedTenant) -> anyhow::Result<()> {
        let tenant_id = &tenant.tenant_id;
        if self.state.has_tenant_services(tenant_id) {
            return Ok(());
        }
        let (services, matched) =
            open_verified(&self.factory, &self.lineage_config, tenant_id).await?;
        if let Some(matched) = matched {
            self.state.note_lineage_adopt_match(matched);
        }
        // The tenant is not in the routing table until it is provisioned, so
        // its own addresses are named by the manifest it is provisioned for.
        self.state
            .serve_tenant_services(tenant_id, services, &|address| {
                if tenant.serves_address(address) {
                    Some(tenant_id.clone())
                } else {
                    self.state.served_tenant_of(address)
                }
            })
            .await?;
        Ok(())
    }

    async fn evict_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        if *tenant_id != self.default_tenant {
            release_tenant(&self.state, tenant_id).await;
        }
        Ok(())
    }

    async fn purge_tenant(
        &self,
        request: &TenantPurgeRequest,
    ) -> anyhow::Result<TenantPurgeResult> {
        // Stop the tenant first: drop its services and runtime, then the
        // purger closes the database so nothing can write the file back.
        let held = if request.tenant_id == self.default_tenant {
            None
        } else {
            if let Some(manager) = self.state.call_binding_manager() {
                manager.detach_tenant(&request.tenant_id).await;
            }
            let held = self.state.take_tenant_services(&request.tenant_id);
            self.state.reconcile_tenant_runtimes();
            // Its ingress authority stops and its admitted work finishes
            // before the file is closed under it.
            if let Some(services) = &held {
                drain_tenant_ingress(&request.tenant_id, services).await;
            }
            held
        };
        Ok(self
            .purger
            .purge(
                request,
                held.as_ref().map(|services| services.db.global()),
                self.state.broker_custody().map(AsRef::as_ref),
            )
            .await?)
    }
}
