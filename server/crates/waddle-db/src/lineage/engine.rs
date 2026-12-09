use crate::lineage::LineageConfig;
use crate::{
    ConnectionGuard, Database, DatabaseError, Row, Rows, Transaction, Value, WriteTransaction,
};

use super::sql::{
    lineage_table_sql, read_row_sql, LINEAGE_COLUMNS, LINEAGE_FORMAT, SINGLE_ROW_SQL,
};
use super::{DeploymentUuid, LineageError, LineageRecord, LineageUuid};

/// A lineage record successfully attested against the database currently serving the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestedLineage {
    pub lineage_uuid: LineageUuid,
    pub deployment_uuid: DeploymentUuid,
}

/// Create and validate the lineage bootstrap table without writing its row.
pub async fn ensure_table(db: &Database) -> Result<(), DatabaseError> {
    db.write(ensure_table_in_write).await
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
    let config = config.clone();
    db.write(move |tx| {
        ensure_table_in_write(tx)?;
        ensure_single_row_in_write(tx)?;
        match read_record_in_write(tx)? {
            Some(_) => verify_in_write_transaction(tx, &config),
            None => {
                let lineage_uuid = LineageUuid::new();
                insert_record_in_write(
                    tx,
                    LineageRecord {
                        format: LINEAGE_FORMAT,
                        lineage_uuid,
                        deployment_uuid,
                    },
                )?;
                Ok(AttestedLineage {
                    lineage_uuid,
                    deployment_uuid,
                })
            }
        }
    })
    .await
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
    let expected = expected.to_vec();
    db.write(move |tx| adopt_in_write(tx, &expected, deployment_uuid))
        .await
}

/// Rotate the lineage of a boundary whose current lineage is one of
/// `expected`, in the caller's write transaction.
pub(super) fn adopt_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    expected: &[LineageUuid],
    deployment_uuid: DeploymentUuid,
) -> Result<AdoptOutcome, DatabaseError> {
    ensure_table_in_write(tx)?;
    ensure_single_row_in_write(tx)?;
    let matched = read_record_in_write(tx)?
        .map(|row| row.lineage_uuid)
        .filter(|current| expected.contains(current));
    let Some(matched) = matched else {
        return Ok(AdoptOutcome::NotMatched);
    };
    let attested = rotate_lineage_in_write(tx, deployment_uuid)?;
    Ok(AdoptOutcome::Adopted { matched, attested })
}

/// Replace the lineage UUID of the enrolled row, keeping its deployment.
fn rotate_lineage_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    deployment_uuid: DeploymentUuid,
) -> Result<AttestedLineage, DatabaseError> {
    let lineage_uuid = LineageUuid::new();
    update_record_in_write(
        tx,
        LineageRecord {
            format: LINEAGE_FORMAT,
            lineage_uuid,
            deployment_uuid,
        },
    )?;
    Ok(AttestedLineage {
        lineage_uuid,
        deployment_uuid,
    })
}

/// Verify the persisted lineage record without writing to the database.
pub async fn verify(
    db: &Database,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    // A read snapshot: readiness runs this every probe, and a write
    // transaction would queue behind (and block) every writer (#3416).
    let mut tx = db.begin_read().await?;
    let result = verify_in_transaction(&mut tx, config).await?;
    tx.rollback().await?;
    Ok(result)
}

pub(super) fn ensure_table_in_write(
    tx: &mut WriteTransaction<'_, '_>,
) -> Result<(), DatabaseError> {
    tx.execute(lineage_table_sql(), ())?;
    let mut rows = tx.query("PRAGMA table_info('_lineage')", ())?;

    let mut found = Vec::new();
    while let Some(row) = rows.next_row() {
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
pub async fn verify_in_transaction(
    tx: &mut Transaction<'_>,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    verify_via_query(tx, config).await
}

/// [`verify_in_transaction`] for a synchronous [`Database::write`] closure:
/// the same statements, in the same order, with the same refusals.
pub fn verify_in_write_transaction(
    tx: &mut WriteTransaction<'_, '_>,
    config: &LineageConfig,
) -> Result<AttestedLineage, DatabaseError> {
    let row = tx.query_one(SINGLE_ROW_SQL, ())?;
    check_single_row(row)?;
    let row = tx.query_one(&read_row_sql("_lineage"), ())?;
    let record = decode_record(row)?.ok_or(LineageError::MissingRow)?;
    verify_deployment_uuid(&record, config)?;
    Ok(AttestedLineage {
        lineage_uuid: record.lineage_uuid,
        deployment_uuid: record.deployment_uuid,
    })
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
    let mut rows = query.lineage_query(SINGLE_ROW_SQL, Vec::new()).await?;
    check_single_row(rows.next().await?)
}

pub(super) fn ensure_single_row_in_write(
    tx: &mut WriteTransaction<'_, '_>,
) -> Result<(), DatabaseError> {
    check_single_row(tx.query_one(SINGLE_ROW_SQL, ())?)
}

fn check_single_row(row: Option<Row>) -> Result<(), DatabaseError> {
    let row = row.ok_or_else(|| LineageError::MalformedTable {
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
    decode_record(rows.next().await?)
}

pub(super) fn read_record_in_write(
    tx: &mut WriteTransaction<'_, '_>,
) -> Result<Option<LineageRecord>, DatabaseError> {
    decode_record(tx.query_one(&read_row_sql("_lineage"), ())?)
}

fn decode_record(row: Option<Row>) -> Result<Option<LineageRecord>, DatabaseError> {
    match row {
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

fn insert_record_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    record: LineageRecord,
) -> Result<(), DatabaseError> {
    tx.execute(
        "INSERT INTO _lineage (id, format, lineage_uuid, deployment_uuid) VALUES (1, ?, ?, ?)",
        record_values(&record),
    )?;
    Ok(())
}

pub(super) fn update_record_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    record: LineageRecord,
) -> Result<(), DatabaseError> {
    tx.execute(
        "UPDATE _lineage SET format = ?, lineage_uuid = ?, deployment_uuid = ?, \
         stamped_at = CURRENT_TIMESTAMP WHERE id = 1",
        record_values(&record),
    )?;
    Ok(())
}

fn record_values(record: &LineageRecord) -> Vec<Value> {
    crate::db_params![
        record.format,
        record.lineage_uuid.to_string(),
        record.deployment_uuid.to_string(),
    ]
}
