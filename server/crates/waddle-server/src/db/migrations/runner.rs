use std::collections::{HashMap, HashSet};

use tracing::{debug, info, instrument};

use super::baseline;
use super::sql::migrations_table_sql;
use super::tenant_scoped_channels;
use super::tenant_scoped_extensions;
use super::tenant_scoped_tuples;
use super::{migration_checksum, Migration, MigrationLedgerError};
#[cfg(test)]
use crate::db::ConnectionGuard;
use crate::db::{Database, DatabaseDriver, DatabaseError, Transaction};

/// Table the schema baseline creates first among those it shares with no
/// bootstrap. Finding it without a ledger means a schema the runner did not
/// record, which it refuses to build over.
pub(super) const SENTINEL_TABLE: &str = "users";

/// Migration runner for applying migrations to a database.
pub struct MigrationRunner {
    pub(super) migrations: Vec<Migration>,
}

impl MigrationRunner {
    /// Create a runner for exactly the given migrations. It owns every
    /// version in the ledger.
    pub fn new(migrations: Vec<Migration>) -> Self {
        let mut sorted = migrations;
        sorted.sort_by_key(|migration| migration.version);
        Self { migrations: sorted }
    }

    /// The deployment catalog, under the name tests have long used for it.
    #[cfg(test)]
    pub fn global() -> Self {
        Self::single()
    }

    /// The deployment catalog: the initial schema (`version: 1`) and the
    /// versions after it. Every ledger reader in a process builds its runner
    /// with this, so the runner that applies, the owner preparations that
    /// verify and the runtime preflight that pins agree.
    pub fn single() -> Self {
        Self::new(vec![
            baseline::migration(),
            tenant_scoped_channels::migration(),
            tenant_scoped_tuples::migration(),
            tenant_scoped_extensions::migration(),
        ])
    }

    /// The highest version in this runner's catalog: the version a database
    /// that has applied every migration records last.
    pub fn latest_version(&self) -> Option<i64> {
        self.migrations
            .iter()
            .map(|migration| migration.version)
            .max()
    }

    /// Run all pending migrations on one immediate transaction.
    #[instrument(skip_all, fields(db_name = %db.name()))]
    pub async fn run(&self, db: &Database) -> Result<Vec<i64>, DatabaseError> {
        let driver = db.driver();
        let mut tx = db.begin_immediate().await?;
        let newly_applied = match self.apply_pending_in_transaction(&mut tx, driver).await {
            Ok(applied) => applied,
            Err(error) => {
                // A dropped SQLite transaction rolls back only when its
                // connection is returned, so a caller could otherwise read
                // the schema while the refused attempt still holds it.
                tx.rollback().await?;
                return Err(error);
            }
        };

        tx.commit().await?;

        if newly_applied.is_empty() {
            debug!("No new migrations to apply");
        } else {
            info!(count = newly_applied.len(), "Applied new migrations");
        }

        Ok(newly_applied)
    }

    /// Apply the catalog in the caller's transaction without acquiring locks or
    /// committing. The caller must establish write serialization first.
    pub(super) async fn apply_pending_in_transaction(
        &self,
        tx: &mut Transaction<'_>,
        driver: DatabaseDriver,
    ) -> Result<Vec<i64>, DatabaseError> {
        let checksum_column_added = self.bootstrap(tx, driver).await?;
        self.apply_pending_to_ledger(tx, driver, "_migrations", checksum_column_added)
            .await
    }

    async fn apply_pending_to_ledger(
        &self,
        tx: &mut Transaction<'_>,
        driver: DatabaseDriver,
        ledger_table: &str,
        checksum_column_added: bool,
    ) -> Result<Vec<i64>, DatabaseError> {
        let applied_rows = self.read_ledger_from(tx, ledger_table).await?;
        self.validate_schema_has_ledger(tx, driver, &applied_rows)
            .await?;
        let adoption_backfill =
            self.validate_ledger(&applied_rows, driver, checksum_column_added)?;

        for (version, checksum) in adoption_backfill {
            tx.execute(
                &format!(
                    "UPDATE {ledger_table} SET checksum = ? WHERE version = ? AND checksum IS NULL"
                ),
                (checksum, version),
            )
            .await?;
        }

        let applied: HashSet<i64> = applied_rows.iter().map(|row| row.version).collect();
        debug!(?applied, "Already applied migrations");

        let mut newly_applied = Vec::new();
        for migration in &self.migrations {
            if applied.contains(&migration.version) {
                debug!(
                    version = migration.version,
                    "Skipping already applied migration"
                );
                continue;
            }

            info!(
                version = migration.version,
                description = %migration.description,
                "Applying migration"
            );
            let apply_result = if migration.version == baseline::INITIAL_SCHEMA_VERSION {
                baseline::apply(tx, migration).await
            } else {
                tx.execute_batch(migration.sql_sqlite).await
            };
            apply_result.map_err(|source| DatabaseError::MigrationApply {
                version: migration.version,
                description: migration.description.clone(),
                source: Box::new(source),
            })?;
            tx.execute(
                &format!(
                    "INSERT INTO {ledger_table} (version, description, checksum) VALUES (?, ?, ?)"
                ),
                crate::db_params![
                    migration.version,
                    migration.description.as_str(),
                    migration_checksum(migration)
                ],
            )
            .await
            .map_err(|source| DatabaseError::MigrationApply {
                version: migration.version,
                description: migration.description.clone(),
                source: Box::new(source),
            })?;

            newly_applied.push(migration.version);
            info!(version = migration.version, "Applied migration");
        }

        Ok(newly_applied)
    }

    async fn bootstrap(
        &self,
        tx: &mut Transaction<'_>,
        _driver: DatabaseDriver,
    ) -> Result<bool, DatabaseError> {
        tx.execute(migrations_table_sql(), ()).await?;

        let has_checksum_column = Self::has_checksum_column(tx).await?;
        if !has_checksum_column {
            tx.execute("ALTER TABLE _migrations ADD COLUMN checksum TEXT", ())
                .await?;
        }

        Ok(!has_checksum_column)
    }

    async fn has_checksum_column(tx: &mut Transaction<'_>) -> Result<bool, DatabaseError> {
        let mut rows = tx.query("PRAGMA table_info('_migrations')", ()).await?;
        while let Some(row) = rows.next().await? {
            let column_name: String = row.get(1)?;
            if column_name == "checksum" {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn read_ledger_from(
        &self,
        tx: &mut Transaction<'_>,
        ledger_table: &str,
    ) -> Result<Vec<LedgerRow>, DatabaseError> {
        let sql =
            format!("SELECT version, description, checksum FROM {ledger_table} ORDER BY version");
        let mut rows = tx.query(&sql, ()).await?;
        let mut ledger = Vec::new();
        while let Some(row) = rows.next().await? {
            ledger.push(LedgerRow {
                version: row.get(0)?,
                description: row.get(1)?,
                checksum: row.get(2)?,
            });
        }
        Ok(ledger)
    }

    /// Refuse to build the baseline over a schema that exists without any
    /// ledger row: the runner did not record it, and plain `CREATE` would
    /// either fail part-way or build next to tables it does not know.
    async fn validate_schema_has_ledger(
        &self,
        tx: &mut Transaction<'_>,
        _driver: DatabaseDriver,
        applied_rows: &[LedgerRow],
    ) -> Result<(), DatabaseError> {
        if !applied_rows.is_empty() {
            return Ok(());
        }
        let mut rows = tx
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                crate::db_params![SENTINEL_TABLE],
            )
            .await?;
        if rows.next().await?.is_some() {
            return Err(MigrationLedgerError::SchemaWithoutLedger {
                table: SENTINEL_TABLE.to_string(),
            }
            .into());
        }
        Ok(())
    }

    fn validate_ledger(
        &self,
        applied_rows: &[LedgerRow],
        _driver: DatabaseDriver,
        checksum_column_added: bool,
    ) -> Result<Vec<(i64, String)>, DatabaseError> {
        let expected: HashMap<i64, &Migration> = self
            .migrations
            .iter()
            .map(|migration| (migration.version, migration))
            .collect();
        let mut applied_versions = Vec::new();
        let mut adoption_backfill = Vec::new();

        for row in applied_rows {
            let Some(migration) = expected.get(&row.version) else {
                return Err(MigrationLedgerError::UnknownVersion {
                    version: row.version,
                    description: row.description.clone(),
                }
                .into());
            };
            if migration.description != row.description {
                return Err(MigrationLedgerError::DescriptionMismatch {
                    version: row.version,
                    expected: migration.description.clone(),
                    found: row.description.clone(),
                }
                .into());
            }

            let expected_checksum = migration_checksum(migration);
            match &row.checksum {
                Some(found) if found != &expected_checksum => {
                    return Err(MigrationLedgerError::ChecksumMismatch {
                        version: row.version,
                        expected: expected_checksum,
                        found: found.clone(),
                    }
                    .into());
                }
                Some(_) => {}
                None if checksum_column_added => {
                    adoption_backfill.push((row.version, expected_checksum));
                }
                None => {
                    return Err(MigrationLedgerError::MissingChecksum {
                        version: row.version,
                    }
                    .into())
                }
            }
            applied_versions.push(row.version);
        }

        for migration in &self.migrations {
            if applied_versions.contains(&migration.version) {
                continue;
            }
            if let Some(applied_after) = applied_versions
                .iter()
                .copied()
                .find(|version| *version > migration.version)
            {
                return Err(MigrationLedgerError::VersionGap {
                    missing: migration.version,
                    applied_after,
                }
                .into());
            }
        }

        Ok(adoption_backfill)
    }

    /// Get the current schema version.
    #[cfg(test)]
    #[instrument(skip_all, fields(db_name = %db.name()))]
    pub async fn current_version(&self, db: &Database) -> Result<Option<i64>, DatabaseError> {
        let conn = db.guard().await?;
        self.current_version_with_connection(&conn, db.driver())
            .await
    }

    /// Internal method to get current version with a given connection.
    #[cfg(test)]
    async fn current_version_with_connection(
        &self,
        conn: &ConnectionGuard,
        _driver: DatabaseDriver,
    ) -> Result<Option<i64>, DatabaseError> {
        conn.execute(migrations_table_sql(), ()).await?;
        let mut rows = conn
            .query("SELECT MAX(version) FROM _migrations", ())
            .await?;

        match rows.next().await? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    }

    /// Check if there are pending migrations.
    #[cfg(test)]
    pub async fn has_pending(&self, db: &Database) -> Result<bool, DatabaseError> {
        let current = self.current_version(db).await?.unwrap_or(0);
        let latest = self
            .migrations
            .last()
            .map(|migration| migration.version)
            .unwrap_or(0);
        Ok(current < latest)
    }
}

struct LedgerRow {
    version: i64,
    description: String,
    checksum: Option<String>,
}
