use crate::config::LineageConfig;
use crate::db::{ConnectionGuard, Database, DatabaseError, Row, Rows, Transaction, Value};
use sqlx::sqlite::SqlitePool;
use sqlx::Row as SqlxRow;

use super::sql::{lineage_table_sql, read_row_sql, LINEAGE_COLUMNS, LINEAGE_FORMAT};
use super::{DeploymentUuid, LineageError, LineageRecord, LineageUuid};

/// A lineage record successfully attested against the database currently serving the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestedLineage {
    pub lineage_uuid: LineageUuid,
    pub deployment_uuid: DeploymentUuid,
}

/// Create and validate the lineage bootstrap table without writing its row.
pub async fn ensure_table(db: &Database) -> Result<(), DatabaseError> {
    let mut tx = db.begin_immediate().await?;
    ensure_table_in_transaction(&mut tx).await?;
    tx.commit().await
}

/// Enroll this durable database boundary, or attest the existing enrollment without modifying it.
///
/// A cancelled or unacknowledged COMMIT has an indeterminate outcome. The
/// newly generated lineage UUID has no durable operation result for automatic
/// recovery, so this function does not retry it.
pub async fn enroll(
    db: &Database,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    let deployment_uuid = required_deployment_uuid(config)?;
    let mut tx = db.begin_immediate().await?;
    ensure_table_in_transaction(&mut tx).await?;
    ensure_single_row(&mut tx).await?;

    let result = match read_record(&mut tx).await? {
        Some(_) => verify_in_transaction(&mut tx, config).await?,
        None => {
            let lineage_uuid = LineageUuid::new();
            insert_record(
                &mut tx,
                LineageRecord {
                    format: LINEAGE_FORMAT,
                    lineage_uuid,
                    deployment_uuid,
                },
            )
            .await?;
            AttestedLineage {
                lineage_uuid,
                deployment_uuid,
            }
        }
    };

    tx.commit().await?;
    Ok(result)
}

/// Outcome of [`adopt_if_matched`] for one durable boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptOutcome {
    Adopted {
        /// Which `adopt=` list entry this boundary's row held.
        matched: LineageUuid,
        attested: AttestedLineage,
    },
    /// This boundary's row holds none of the expected lineage UUIDs (or has
    /// no row). No write happened; the boundary proceeds to normal verify.
    NotMatched,
}

/// Boundary-safe adoption: `WADDLE_DB_LINEAGE_ACTION=adopt=<uuid>` is one
/// process-wide value applied at every durable boundary, but the expected
/// UUID can only ever name ONE boundary's row — and several stores usually
/// share a single database (and therefore a single row). Rotating on the
/// first match and erroring on the rest would rotate the shared row and then
/// crash the process against its own rotation. So adoption rotates exactly
/// where the row matches and is a read-only no-op everywhere else; the
/// startup gate separately fails attestation when the action matched no
/// boundary at all (an operator typo must stay loud).
///
/// A cancelled or unacknowledged COMMIT has an indeterminate outcome. The
/// newly generated lineage UUID has no durable operation result for automatic
/// recovery, so this function does not retry it.
pub async fn adopt_if_matched(
    db: &Database,
    config: &LineageConfig,
    expected: &[LineageUuid],
) -> Result<AdoptOutcome, DatabaseError> {
    let deployment_uuid = required_deployment_uuid(config)?;
    let mut tx = db.begin_immediate().await?;
    ensure_table_in_transaction(&mut tx).await?;
    ensure_single_row(&mut tx).await?;

    let record = read_record(&mut tx).await?;
    let matched = record
        .as_ref()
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
    tx.commit().await?;

    Ok(AdoptOutcome::Adopted {
        matched,
        attested: AttestedLineage {
            lineage_uuid,
            deployment_uuid,
        },
    })
}

/// Verify the persisted lineage record without writing to the database.
pub async fn verify(
    db: &Database,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    let mut tx = db.begin().await?;
    let result = verify_in_transaction(&mut tx, config).await?;
    tx.commit().await?;
    Ok(result)
}

/// Verify through a raw sqlx SQLite pool that owns the physical connection.
pub async fn verify_via_sqlite_pool(
    pool: &SqlitePool,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    ensure_single_row_sqlite(pool).await?;
    let sql = read_row_sql("_lineage");
    let row = sqlx::query(&sql)
        .fetch_optional(pool)
        .await
        .map_err(DatabaseError::from)?;
    let row = row.ok_or(LineageError::MissingRow)?;
    let format: i64 = row.try_get(0).map_err(DatabaseError::from)?;
    if format != LINEAGE_FORMAT {
        return Err(LineageError::UnknownFormat { found: format }.into());
    }
    let lineage_uuid = row
        .try_get::<String, _>(1)
        .map_err(DatabaseError::from)?
        .parse::<LineageUuid>()?;
    let deployment_uuid = row
        .try_get::<String, _>(2)
        .map_err(DatabaseError::from)?
        .parse::<DeploymentUuid>()?;
    verify_deployment_uuid(
        &LineageRecord {
            format,
            lineage_uuid,
            deployment_uuid,
        },
        config,
    )?;
    Ok(AttestedLineage {
        lineage_uuid,
        deployment_uuid,
    })
}

async fn ensure_single_row_sqlite(pool: &SqlitePool) -> Result<(), DatabaseError> {
    let row = sqlx::query(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN id = 1 THEN 0 ELSE 1 END), 0) FROM _lineage",
    )
    .fetch_one(pool)
    .await
    .map_err(DatabaseError::from)?;
    let count: i64 = row.try_get(0).map_err(DatabaseError::from)?;
    let stray: i64 = row.try_get(1).map_err(DatabaseError::from)?;
    ensure_singleton_shape(count, stray)
}

/// Determine whether a raw SQLite pool is backed by SQLite's process-local
/// in-memory store.
pub async fn sqlite_pool_is_in_memory(pool: &SqlitePool) -> Result<bool, DatabaseError> {
    let row = sqlx::query("PRAGMA database_list")
        .fetch_one(pool)
        .await
        .map_err(DatabaseError::from)?;
    let filename: String = row.try_get(2).map_err(DatabaseError::from)?;
    Ok(matches!(filename.as_str(), "" | ":memory:"))
}

pub(super) async fn ensure_table_in_transaction(
    tx: &mut Transaction<'_>,
) -> Result<(), DatabaseError> {
    tx.execute(lineage_table_sql(), ()).await?;
    validate_column_set(tx).await
}

async fn validate_column_set(tx: &mut Transaction<'_>) -> Result<(), DatabaseError> {
    let mut rows = tx.query("PRAGMA table_info('_lineage')", ()).await?;

    let mut found = Vec::new();
    while let Some(row) = rows.next().await? {
        let name: String = row.get(1)?;
        found.push(name);
    }

    // Require format-1's columns as a SUBSET of what exists rather than an
    // exact match: `_lineage` versions itself via `format` (it lives outside
    // the migration ledger), so a future additive format must not make this
    // binary refuse the table before it can even read `format` and produce
    // the typed `UnknownFormat` refusal.
    let missing: Vec<&str> = LINEAGE_COLUMNS
        .iter()
        .filter(|expected| !found.iter().any(|name| name == *expected))
        .copied()
        .collect();
    if !missing.is_empty() {
        return Err(LineageError::MalformedTable {
            detail: format!("missing columns {missing:?}, found {found:?}"),
        }
        .into());
    }
    Ok(())
}

/// Verify lineage while preserving the caller's existing transaction boundary.
///
/// Callers that compose durable writes with lineage attestation must invoke
/// this before their writes and let the transaction drop on an error.
pub(crate) async fn verify_in_transaction(
    tx: &mut Transaction<'_>,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    verify_via_query(tx, config).await
}

#[async_trait::async_trait]
pub(super) trait LineageQuery {
    async fn lineage_query(&mut self, sql: &str, params: Vec<Value>)
        -> Result<Rows, DatabaseError>;
}

#[async_trait::async_trait]
impl LineageQuery for Transaction<'_> {
    async fn lineage_query(
        &mut self,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Rows, DatabaseError> {
        self.query(sql, params).await
    }
}

#[async_trait::async_trait]
impl LineageQuery for ConnectionGuard {
    async fn lineage_query(
        &mut self,
        sql: &str,
        params: Vec<Value>,
    ) -> Result<Rows, DatabaseError> {
        self.query(sql, params).await
    }
}

/// A `_lineage` table that predates this binary (no PK / no `CHECK (id = 1)`)
/// could hold several rows, or a single row whose id is not 1 — the
/// `WHERE id = 1` reads would miss the latter and enrollment would then
/// write a SECOND row into a table already deemed singleton. Both shapes
/// are typed malformed-table refusals.
pub(super) async fn ensure_single_row(query: &mut impl LineageQuery) -> Result<(), DatabaseError> {
    let mut rows = query
        .lineage_query(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN id = 1 THEN 0 ELSE 1 END), 0) \
             FROM _lineage",
            Vec::new(),
        )
        .await?;
    let row = rows
        .next()
        .await?
        .ok_or_else(|| LineageError::MalformedTable {
            detail: "lineage row count query returned no row".to_string(),
        })?;
    let count: i64 = row.get(0)?;
    let stray: i64 = row.get(1)?;
    ensure_singleton_shape(count, stray)
}

fn ensure_singleton_shape(count: i64, stray: i64) -> Result<(), DatabaseError> {
    if count > 1 {
        return Err(LineageError::MalformedTable {
            detail: format!("expected at most one lineage row, found {count}"),
        }
        .into());
    }
    if stray > 0 {
        return Err(LineageError::MalformedTable {
            detail: "lineage row exists whose id is not 1 (including NULL)".to_string(),
        }
        .into());
    }
    Ok(())
}

async fn verify_via_query(
    query: &mut impl LineageQuery,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    ensure_single_row(query).await?;
    let record = read_record(query).await?.ok_or(LineageError::MissingRow)?;
    verify_deployment_uuid(&record, config)?;
    Ok(AttestedLineage {
        lineage_uuid: record.lineage_uuid,
        deployment_uuid: record.deployment_uuid,
    })
}

fn verify_deployment_uuid(
    record: &LineageRecord,
    config: &LineageConfig,
) -> Result<(), LineageError> {
    match config.deployment_uuid {
        Some(configured) if configured == record.deployment_uuid => Ok(()),
        Some(configured) => Err(LineageError::DeploymentUuidMismatch {
            configured,
            persisted: record.deployment_uuid,
        }),
        None => Err(LineageError::DeploymentUuidUnconfigured {
            persisted: record.deployment_uuid,
        }),
    }
}

pub(super) fn required_deployment_uuid(
    config: &LineageConfig,
) -> Result<DeploymentUuid, DatabaseError> {
    config
        .deployment_uuid
        .ok_or(LineageError::DeploymentUuidRequired.into())
}

pub(super) async fn read_record(
    query: &mut impl LineageQuery,
) -> Result<Option<LineageRecord>, DatabaseError> {
    let sql = read_row_sql("_lineage");
    let mut rows = query.lineage_query(&sql, Vec::new()).await?;
    match rows.next().await? {
        Some(row) => Ok(Some(record_from_row(&row)?)),
        None => Ok(None),
    }
}

fn record_from_row(row: &Row) -> Result<LineageRecord, DatabaseError> {
    let format: i64 = row.get(0)?;
    if format != LINEAGE_FORMAT {
        return Err(LineageError::UnknownFormat { found: format }.into());
    }
    let lineage_uuid: String = row.get(1)?;
    let deployment_uuid: String = row.get(2)?;
    let lineage_uuid = lineage_uuid.parse()?;
    let deployment_uuid = deployment_uuid
        .parse::<DeploymentUuid>()
        .map_err(DatabaseError::from)?;
    Ok(LineageRecord {
        format,
        lineage_uuid,
        deployment_uuid,
    })
}

async fn insert_record(
    tx: &mut Transaction<'_>,
    record: LineageRecord,
) -> Result<(), DatabaseError> {
    tx.execute(
        "INSERT INTO _lineage (id, format, lineage_uuid, deployment_uuid) VALUES (1, ?, ?, ?)",
        record_values(&record),
    )
    .await?;
    Ok(())
}

pub(super) async fn update_record(
    tx: &mut Transaction<'_>,
    record: LineageRecord,
) -> Result<(), DatabaseError> {
    tx.execute(
        "UPDATE _lineage SET format = ?, lineage_uuid = ?, deployment_uuid = ?, \
         stamped_at = CURRENT_TIMESTAMP WHERE id = 1",
        record_values(&record),
    )
    .await?;
    Ok(())
}

fn record_values(record: &LineageRecord) -> Vec<Value> {
    crate::db_params![
        record.format,
        record.lineage_uuid.to_string(),
        record.deployment_uuid.to_string(),
    ]
}
