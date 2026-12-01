//! Reconcile durable extension authority before accepting extension invocations,
//! and keep every tenant's extension runtime in line with the tenants served.

use std::sync::Arc;

use jid::{BareJid, DomainPart};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use waddle_extensions::{ExtensionCapability, ExtensionManager};

use crate::ingress_uow::IngressUnitOfWork;
use crate::ingress_uow::{
    ConfiguredPluginGrants, ExtensionGrantRepository, GrantSync, IngressUowError,
};
use crate::server::extension_bot_avatar::BotAvatars;
use crate::server::tenant_extensions::{TenantExtensions, TenantExtensionsInput};
use crate::server::AppState;

/// Reconcile the grants of `tenant` (its XMPP account domain) with the
/// plugins its runtime runs: `served` is the runtime's manager and the
/// tenant's MUC service, whose rooms alone take provider room grants. A
/// tenant without a runtime holds none.
pub(crate) async fn sync_extension_grants(
    tenant: &DomainPart,
    served: Option<(&ExtensionManager, &DomainPart)>,
    uow: &IngressUnitOfWork,
) -> Result<GrantSync, IngressUowError> {
    let configured: Vec<_> = served
        .into_iter()
        .flat_map(|(manager, muc_domain)| {
            manager
                .configured_plugins()
                .map(move |(manifest, provider_rooms)| ConfiguredPluginGrants {
                    can_send: manifest.declares_capability(ExtensionCapability::HostMessageSend),
                    plugin: manifest.id,
                    provider_rooms: provider_rooms
                        .into_iter()
                        .filter(|room| room.domain().as_str() == muc_domain.as_str())
                        .collect(),
                })
        })
        .collect();
    let mut tx = uow.begin().await?;
    let result = ExtensionGrantRepository::sync_configured(&mut tx, tenant, &configured).await?;
    tx.commit().await?;
    Ok(result)
}

/// Reconcile the grants of every tenant in `inputs` with its runtime.
async fn sync_tenant_grants(
    extensions: &TenantExtensions,
    inputs: &[TenantExtensionsInput],
    uow: &IngressUnitOfWork,
) -> Result<(), IngressUowError> {
    for input in inputs {
        let manager = extensions.manager(&input.tenant_id);
        sync_extension_grants(
            &input.account_domain,
            manager
                .as_deref()
                .map(|manager| (manager, &input.muc_domain)),
            uow,
        )
        .await?;
    }
    Ok(())
}

/// Reconcile every served tenant's extension grants now, then follow each
/// tenants-directory reload: rebuild the runtimes whose tenant changed,
/// reconcile their grants and fetch their bots' avatars.
pub(crate) async fn start_tenant_extension_reconciliation(
    extensions: Arc<TenantExtensions>,
    state: Arc<AppState>,
    default_extensions_service: BareJid,
    bot_avatars: Arc<BotAvatars>,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let uow =
        IngressUnitOfWork::open(state.db_pool.global().clone(), state.lineage_config.clone())?;
    let mut updates = state.tenant_resolver.subscribe_table_updates();
    updates.mark_unchanged();
    // A reload between the first build and this subscription is marked
    // seen above, so the runtimes follow the table read after it.
    let inputs = TenantExtensionsInput::all_from_resolver(
        &state.tenant_resolver,
        &default_extensions_service,
    );
    let (changed, _errors) = extensions.reconcile(&inputs).await;
    for tenant in changed {
        if let Some(runtime) = tenant.runtime.as_ref() {
            bot_avatars.prefetch(runtime.manager());
        }
    }
    sync_tenant_grants(&extensions, &inputs, &uow).await?;
    if !state.tenant_resolver.is_multi_tenant() {
        return Ok(());
    }
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
            let inputs = TenantExtensionsInput::all_from_resolver(
                &state.tenant_resolver,
                &default_extensions_service,
            );
            let (changed, _errors) = extensions.reconcile(&inputs).await;
            for tenant in changed {
                if let Some(runtime) = tenant.runtime.as_ref() {
                    bot_avatars.prefetch(runtime.manager());
                }
                if let Err(error) = sync_extension_grants(
                    &tenant.account_domain,
                    tenant
                        .runtime
                        .as_ref()
                        .map(|runtime| (runtime.manager().as_ref(), runtime.muc_domain())),
                    &uow,
                )
                .await
                {
                    warn!(tenant_id = %tenant.tenant_id, %error, "failed to reconcile the tenant's extension grants");
                }
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests;
