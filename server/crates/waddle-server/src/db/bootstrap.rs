//! Global owner bootstrap: lineage enrollment or adoption, then migrations.

use thiserror::Error;
use tracing::info;

use crate::config::LineageConfig;

use super::lineage::{self, LineageAction, LineageError, LineageUuid};
use super::{Database, DatabaseError, MigrationRunner};

#[derive(Debug, Error)]
pub enum OwnerBootstrapError {
    #[error("failed to bootstrap database lineage table")]
    LineageTable(#[source] DatabaseError),
    #[error("failed to enroll global database lineage")]
    Enrollment(#[source] DatabaseError),
    #[error("failed to apply global database lineage adoption")]
    Adoption(#[source] DatabaseError),
    #[error(
        "refusing to run migrations: the global database's lineage does not \
         describe this deployment (mis-pointed DSN, unadopted restore, or \
         missing WADDLE_DEPLOYMENT_UUID)"
    )]
    PreMigrationLineage(#[source] DatabaseError),
    #[error("failed to run migrations")]
    Migrations(#[source] DatabaseError),
}

#[derive(Debug, Error)]
pub enum StoreOwnerBootstrapError {
    #[error("failed to bootstrap store database lineage table")]
    LineageTable(#[source] DatabaseError),
    #[error("failed to enroll store database lineage")]
    Enrollment(#[source] DatabaseError),
    #[error("failed to apply store database lineage adoption")]
    Adoption(#[source] DatabaseError),
}

/// The existing owner startup path, made explicit so a later credential split
/// can move it before restricted runtime attachment. This still runs under the
/// current startup credential and is not a role transition.
pub async fn bootstrap_global_owner(
    db: &Database,
    config: &LineageConfig,
) -> Result<Option<LineageUuid>, OwnerBootstrapError> {
    lineage::ensure_table(db)
        .await
        .map_err(OwnerBootstrapError::LineageTable)?;

    let global_adopt_matched = match config.action.as_ref() {
        Some(LineageAction::Enroll) => {
            info!(store = "global", "enrolling database lineage");
            lineage::enroll(db, config)
                .await
                .map_err(OwnerBootstrapError::Enrollment)?;
            None
        }
        Some(LineageAction::Adopt(expected)) => {
            match lineage::adopt_if_matched(db, config, expected)
                .await
                .map_err(OwnerBootstrapError::Adoption)?
            {
                lineage::AdoptOutcome::Adopted { matched, .. } => {
                    info!(store = "global", matched = %matched, "adopted database lineage");
                    Some(matched)
                }
                lineage::AdoptOutcome::NotMatched => None,
            }
        }
        None => None,
    };

    match lineage::verify(db, config).await {
        Ok(_) => {}
        Err(DatabaseError::Lineage(LineageError::MissingRow)) => {
            info!("global database has no lineage row yet; proceeding to migrations un-enrolled");
        }
        Err(error) => return Err(OwnerBootstrapError::PreMigrationLineage(error)),
    }

    MigrationRunner::single()
        .run(db)
        .await
        .map_err(OwnerBootstrapError::Migrations)?;
    Ok(global_adopt_matched)
}

/// Preserve the existing per-store lineage owner action. Store schema
/// constructors currently precede this call, so this is not yet a complete
/// owner bootstrap or a runtime attachment boundary.
pub async fn bootstrap_store_owner(
    db: &Database,
    config: &LineageConfig,
) -> Result<Option<LineageUuid>, StoreOwnerBootstrapError> {
    lineage::ensure_table(db)
        .await
        .map_err(StoreOwnerBootstrapError::LineageTable)?;
    match config.action.as_ref() {
        Some(LineageAction::Enroll) => {
            lineage::enroll(db, config)
                .await
                .map_err(StoreOwnerBootstrapError::Enrollment)?;
            Ok(None)
        }
        Some(LineageAction::Adopt(expected)) => {
            match lineage::adopt_if_matched(db, config, expected)
                .await
                .map_err(StoreOwnerBootstrapError::Adoption)?
            {
                lineage::AdoptOutcome::Adopted { matched, .. } => Ok(Some(matched)),
                lineage::AdoptOutcome::NotMatched => Ok(None),
            }
        }
        None => Ok(None),
    }
}
