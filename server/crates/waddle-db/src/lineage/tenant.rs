//! Per-tenant lineage attestation (ADR-0022): a tenant database is one
//! durable boundary holding every store of the tenant, so a single `_lineage`
//! row inside it attests the whole tenant. It runs on a
//! [`Database::from_tenant_db`] handle over the consolidated baseline schema,
//! with no migration runner.
//!
//! The baseline has no `_lineage` table (the schema version is carried by the
//! tenant file itself), so [`bootstrap_tenant`] creates it, as the global path
//! does. The ingress protocol epoch is bound to the lineage that activated it
//! (`ingress_protocol_epoch.lineage_uuid`): a tenant file whose lineage was
//! replaced while its epoch row was kept fails readiness with
//! [`LineageError::EpochLineageMismatch`] instead of serving under another
//! database's epoch.

use std::sync::Arc;

use async_trait::async_trait;

use crate::lineage::LineageConfig;
use crate::{Database, DatabaseDriver, DatabaseError, Transaction};

use super::engine::{
    ensure_single_row, ensure_table_in_transaction, read_record, required_deployment_uuid,
    update_record, verify_in_transaction,
};
use super::record::LineageRecord;
use super::sql::LINEAGE_FORMAT;
use super::{
    AdoptOutcome, AttestedLineage, DurableStore, LineageAction, LineageAttestor, LineageError,
    LineageRegistry, LineageRegistryBuilder, LineageUuid,
};

/// Verify the tenant's lineage record and that its protocol epoch, if
/// activated, is bound to that lineage. Read-only.
pub async fn verify_tenant(
    db: &Database,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    // A read snapshot, not a write transaction: readiness probes this every
    // few seconds and must not queue behind (or block) the writer (#3416).
    let mut tx = db.begin_read().await?;
    // The baseline has no `_lineage` table; an unenrolled tenant is a missing
    // row, not an SQL error.
    let mut rows = tx
        .query(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_lineage'",
            (),
        )
        .await?;
    let present = rows.next().await?.is_some();
    drop(rows);
    if !present {
        return Err(LineageError::MissingRow.into());
    }
    let attested = verify_in_transaction(&mut tx, config).await?;
    check_epoch_binding(&mut tx, attested.lineage_uuid).await?;
    tx.rollback().await?;
    Ok(attested)
}

async fn check_epoch_binding(
    tx: &mut Transaction<'_>,
    lineage: LineageUuid,
) -> Result<(), DatabaseError> {
    let mut rows = tx
        .query(
            "SELECT epoch, lineage_uuid FROM ingress_protocol_epoch WHERE id = 1",
            (),
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Err(LineageError::MalformedTable {
            detail: "ingress_protocol_epoch has no row".to_string(),
        }
        .into());
    };
    let epoch: i64 = row.get(0)?;
    let recorded: Option<String> = row.get(1)?;
    drop(rows);
    match recorded {
        // Epoch 0 is not activated; the baseline's CHECK keeps its lineage NULL.
        None if epoch == 0 => Ok(()),
        Some(recorded) if recorded == lineage.to_string() => Ok(()),
        recorded => Err(LineageError::EpochLineageMismatch {
            epoch,
            recorded: recorded.unwrap_or_default(),
            attested: lineage,
        }
        .into()),
    }
}

/// Enroll a tenant database that has no lineage row and has never served:
/// its ingress protocol epoch is not activated. Only the operator's one-shot
/// `enroll` action enrolled a database before, so a tenant added after that
/// action ran, or whose first start failed before it was enrolled, stayed
/// without a lineage row and was disabled for good. A database that has
/// activated its epoch is not touched: a lineage that went missing there is a
/// restore or a mis-pointed directory, which an operator decides.
/// Returns whether it enrolled.
pub async fn enroll_if_never_activated(
    db: &Database,
    config: &LineageConfig,
) -> Result<bool, DatabaseError> {
    let mut tx = db.begin().await?;
    let mut rows = tx
        .query("SELECT epoch FROM ingress_protocol_epoch WHERE id = 1", ())
        .await?;
    let epoch: Option<i64> = match rows.next().await? {
        Some(row) => Some(row.get(0)?),
        None => None,
    };
    drop(rows);
    tx.commit().await?;
    if epoch != Some(0) {
        return Ok(false);
    }
    super::ensure_table(db).await?;
    super::enroll(db, config).await?;
    Ok(true)
}

/// Create the lineage table and apply the operator's one-shot action to this
/// tenant's database, as `bootstrap_store_owner` does for a global store.
/// Returns the old lineage UUID an `adopt=` action matched here.
pub async fn bootstrap_tenant(
    db: &Database,
    config: &LineageConfig,
) -> Result<Option<LineageUuid>, DatabaseError> {
    super::ensure_table(db).await?;
    match config.action.as_ref() {
        Some(LineageAction::Enroll) => {
            super::enroll(db, config).await?;
            Ok(None)
        }
        Some(LineageAction::Adopt(expected)) => {
            match adopt_tenant_if_matched(db, config, expected).await? {
                AdoptOutcome::Adopted { matched, .. } => Ok(Some(matched)),
                AdoptOutcome::NotMatched => Ok(None),
            }
        }
        None => Ok(None),
    }
}

/// [`super::adopt_if_matched`] for a tenant database. Rotating the lineage
/// also rebinds an activated protocol epoch to the new UUID in the same
/// transaction; a crash between the two would leave an epoch bound to a UUID
/// no `adopt=` action can name again.
pub async fn adopt_tenant_if_matched(
    db: &Database,
    config: &LineageConfig,
    expected: &[LineageUuid],
) -> Result<AdoptOutcome, DatabaseError> {
    let deployment_uuid = required_deployment_uuid(config)?;
    let mut tx = db.begin_immediate().await?;
    ensure_table_in_transaction(&mut tx).await?;
    ensure_single_row(&mut tx).await?;
    let matched = read_record(&mut tx)
        .await?
        .map(|row| row.lineage_uuid)
        .filter(|current| expected.contains(current));
    let Some(matched) = matched else {
        tx.commit().await?;
        return Ok(AdoptOutcome::NotMatched);
    };
    let lineage_uuid = LineageUuid::new();
    update_record(
        &mut tx,
        LineageRecord {
            format: LINEAGE_FORMAT,
            lineage_uuid,
            deployment_uuid,
        },
    )
    .await?;
    tx.execute(
        "UPDATE ingress_protocol_epoch SET lineage_uuid = ? WHERE id = 1 AND epoch > 0",
        crate::db_params![lineage_uuid.to_string()],
    )
    .await?;
    tx.commit().await?;
    Ok(AdoptOutcome::Adopted {
        matched,
        attested: AttestedLineage {
            lineage_uuid,
            deployment_uuid,
        },
    })
}

/// Readiness probe for one tenant's database.
#[derive(Clone)]
pub struct TenantLineageAttestor {
    database: Database,
}

impl TenantLineageAttestor {
    pub fn new(database: Database) -> Self {
        Self { database }
    }
}

#[async_trait]
impl LineageAttestor for TenantLineageAttestor {
    async fn attest(&self, config: &LineageConfig) -> Result<AttestedLineage, DatabaseError> {
        verify_tenant(&self.database, config).await
    }

    fn driver(&self) -> DatabaseDriver {
        self.database.driver()
    }
}

/// The lineage registry of one tenant: its database is the single probed
/// boundary and every other store of the tenant aliases it.
pub fn tenant_lineage_registry(database: Database) -> LineageRegistry {
    let mut builder = LineageRegistryBuilder::default();
    builder.register_probe(
        DurableStore::Tenant,
        Arc::new(TenantLineageAttestor::new(database)),
    );
    for store in [
        DurableStore::Global,
        DurableStore::Mam,
        DurableStore::Sm,
        DurableStore::PendingDelivery,
        DurableStore::Inbox,
        DurableStore::Pubsub,
        DurableStore::SpacesMetadata,
        DurableStore::ChannelSpaceLinks,
    ] {
        builder.register_alias(store, DurableStore::Tenant);
    }
    builder.seal()
}

#[cfg(test)]
mod tests;
