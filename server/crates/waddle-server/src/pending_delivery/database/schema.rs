use super::{debug, info, DatabaseDriver, PendingStorageError};
use crate::db::{Database, IntoParams, Rows, Value};

pub(super) const LEGACY_MAM_CLEANUP_MARKER: &str = "legacy_mam_query_frames_v1";
pub(super) const V1014_CLAIM_RESET_MARKER: &str = "ingress_v1014_pending_claim_reset_v1";
const LEGACY_MAM_CLEANUP_SELECT_BATCH: i64 = 128;
const LEGACY_MAM_CLEANUP_DELETE_BATCH: usize = 128;

/// Owner-side access keeps the existing per-statement pool acquisition and
/// error mapping without constructing a live pending-delivery storage object.
struct OwnerSchemaDb<'a> {
    db: &'a Database,
}

impl OwnerSchemaDb<'_> {
    async fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, PendingStorageError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        conn.execute(sql, params)
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))
    }

    async fn query(&self, sql: &str, params: impl IntoParams) -> Result<Rows, PendingStorageError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        conn.query(sql, params)
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))
    }
}

pub async fn bootstrap_schema_owner(db: &Database) -> Result<(), PendingStorageError> {
    {
        initialize(&OwnerSchemaDb { db }).await
    }
}

fn timestamp_millis_sql_type(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::Sqlite => "INTEGER",
    }
}

async fn startup_migration_marker_completed(
    storage: &OwnerSchemaDb<'_>,
    marker: &str,
) -> Result<bool, PendingStorageError> {
    let mut rows = storage
        .query(
            "SELECT 1 FROM pending_delivery_startup_migrations \
             WHERE name = ? \
             LIMIT 1",
            crate::db_params![marker],
        )
        .await?;
    Ok(rows
        .next()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?
        .is_some())
}

async fn mark_startup_migration_completed(
    storage: &OwnerSchemaDb<'_>,
    marker: &str,
) -> Result<(), PendingStorageError> {
    let sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => {
            "INSERT OR IGNORE INTO pending_delivery_startup_migrations (name, completed_at) \
             VALUES (?, ?)"
        }
    };
    storage
        .execute(
            sql,
            crate::db_params![marker, chrono::Utc::now().timestamp_millis()],
        )
        .await?;
    Ok(())
}

async fn delete_legacy_mam_query_frames(
    storage: &OwnerSchemaDb<'_>,
) -> Result<u64, PendingStorageError> {
    let mut after_row_id = None;
    let mut deleted = 0;
    loop {
        let candidates = legacy_mam_query_frame_candidate_batch(storage, after_row_id).await?;
        let Some((last_row_id, _)) = candidates.last() else {
            break;
        };
        after_row_id = Some(last_row_id.clone());

        let mut row_ids = Vec::new();
        for (row_id, xml) in candidates {
            let Ok(element) = xml.parse::<xmpp_parsers::minidom::Element>() else {
                continue;
            };
            let Ok(message) = xmpp_parsers::message::Message::try_from(element) else {
                continue;
            };
            if waddle_xmpp_core::mam::is_mam_query_response_message(&message) {
                row_ids.push(row_id);
            }
        }
        deleted += delete_legacy_mam_query_frame_rows(storage, &row_ids).await?;
    }

    Ok(deleted)
}

async fn legacy_mam_query_frame_candidate_batch(
    storage: &OwnerSchemaDb<'_>,
    after_row_id: Option<String>,
) -> Result<Vec<(String, String)>, PendingStorageError> {
    let (sql, params) = match after_row_id {
        Some(row_id) => (
            "SELECT row_id, transient_xml \
             FROM pending_delivery \
             WHERE payload_kind = 'transient' \
               AND transient_xml IS NOT NULL \
               AND transient_xml LIKE '%urn:xmpp:mam:2%' \
               AND row_id > ? \
             ORDER BY row_id \
             LIMIT ?",
            crate::db_params![row_id, LEGACY_MAM_CLEANUP_SELECT_BATCH],
        ),
        None => (
            "SELECT row_id, transient_xml \
             FROM pending_delivery \
             WHERE payload_kind = 'transient' \
               AND transient_xml IS NOT NULL \
               AND transient_xml LIKE '%urn:xmpp:mam:2%' \
             ORDER BY row_id \
             LIMIT ?",
            crate::db_params![LEGACY_MAM_CLEANUP_SELECT_BATCH],
        ),
    };
    let mut rows = storage.query(sql, params).await?;
    let mut candidates = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?
    {
        let row_id: String = row
            .get(0)
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        let xml: String = row
            .get(1)
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        candidates.push((row_id, xml));
    }
    Ok(candidates)
}

async fn delete_legacy_mam_query_frame_rows(
    storage: &OwnerSchemaDb<'_>,
    row_ids: &[String],
) -> Result<u64, PendingStorageError> {
    if row_ids.is_empty() {
        return Ok(0);
    }

    let mut tx = storage
        .db
        .begin()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    let mut deleted = 0;
    for chunk in row_ids.chunks(LEGACY_MAM_CLEANUP_DELETE_BATCH) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!("DELETE FROM pending_delivery WHERE row_id IN ({placeholders})");
        let params = chunk.iter().cloned().map(Value::from).collect::<Vec<_>>();
        deleted += tx
            .execute(&sql, params)
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    Ok(deleted)
}

#[cfg(test)]
mod slice5_dedup_index_tests {
    use crate::pending_delivery::database::{DatabasePendingDeliveryStorage, QuotaPolicy};
}

#[cfg(test)]
mod ingress_v1014_claim_reset_tests {
    use crate::pending_delivery::DatabasePendingDeliveryStorage;
    use waddle_xmpp::pending_delivery::QuotaPolicy;

    use super::*;
}

#[cfg(test)]
mod tests {
    use crate::db::{Database, DatabaseConfig};
    use crate::pending_delivery::DatabasePendingDeliveryStorage;
    use waddle_xmpp::pending_delivery::QuotaPolicy;

    use super::*;
}

async fn initialize(storage: &OwnerSchemaDb<'_>) -> Result<(), PendingStorageError> {
    // `original_receipt_at` stores `timestamp_millis()` (i64 ms since
    // unix epoch). Postgres `INTEGER` is i32 (max ~2.1B), which
    // overflows on every insert from 2001-09-09 onward — every prod
    // write since the column was introduced in #339 has failed with
    // `numeric_value_out_of_range`, breaking XEP-0160 offline DM
    // delivery on SM session resume / detach promotion. Sibling
    // `sm_persistence/schema.rs` already uses this driver-aware
    // selector for the same reason. SQLite `INTEGER` is dynamic-width,
    // so the same DDL stays correct there.
    let bigint = timestamp_millis_sql_type(storage.db.driver());
    storage
        .execute(
            &format!(
                r#"
        CREATE TABLE IF NOT EXISTS pending_delivery (
            row_id TEXT PRIMARY KEY,
            recipient_jid TEXT NOT NULL,
            original_receipt_at {bigint} NOT NULL,
            payload_kind TEXT NOT NULL,
            archive_stanza_by TEXT,
            archive_stanza_id TEXT,
            transient_xml TEXT,
            flushed_in_session TEXT,
            outbound_sequence INTEGER,
            notification_outboxed_at_ms {bigint},
            claimed_at_ms {bigint},
            claim_token TEXT,
            claim_offered INTEGER NOT NULL DEFAULT 0
        )
        "#
            ),
            (),
        )
        .await?;
    initialize_promotion_receipts(storage).await?;
    // Online migration for existing Postgres tables that were created
    // with the pre-fix `INTEGER` (i32) shape. Widening to BIGINT is
    // lossless — every value that actually made it in fits in i32
    // anyway (writes past i32::MAX rejected at the wire). SQLite
    // columns are dynamic-width, so the type doesn't need rewriting
    // there.
    //
    // Gate the ALTER on the current column type so subsequent restarts
    // (and racing replicas in a rolling deploy) do not re-issue an
    // `ALTER COLUMN ... TYPE BIGINT` that still takes ACCESS EXCLUSIVE
    // even when the column is already BIGINT.
    // Idempotent column-add migration for the locked Q7b
    // outbound_sequence column. Tables created by an older
    // version of waddle-server (before PR #358) were missing this
    // column, and `CREATE TABLE IF NOT EXISTS` is a no-op when the
    // table already exists — so the SELECT/INSERT/UPDATE statements
    // below would fail with "no such column: outbound_sequence" at
    // first use without this ALTER. (Codex/Qodo review on PR #358.)
    //
    // Both backends support `ADD COLUMN IF NOT EXISTS` syntax in
    // recent versions (SQLite ≥ 3.35.0, Postgres ≥ 9.6); for older
    // SQLite we fall through to a tolerant ALTER + best-effort
    // ignore of the "duplicate column" error.
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => {
            "ALTER TABLE pending_delivery ADD COLUMN outbound_sequence INTEGER"
        }
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        // SQLite's `ALTER TABLE … ADD COLUMN` is not idempotent
        // and reports "duplicate column name" when the column
        // already exists. Treat that specific error as a no-op so
        // the migration stays idempotent for both freshly-created
        // tables (where the column exists from CREATE TABLE
        // above) and pre-existing older tables.
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.outbound_sequence column already present");
        } else {
            return Err(error);
        }
    }
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => {
            "ALTER TABLE pending_delivery ADD COLUMN notification_outboxed_at_ms INTEGER"
        }
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.notification_outboxed_at_ms column already present");
        } else {
            return Err(error);
        }
    }
    // #1124: claim recency stamp. `claim_for_session` /
    // `claim_batch_for_session` set it alongside `flushed_in_session`;
    // the release paths clear both together. The claim-expiry janitor
    // only releases claims older than its recency floor, so an
    // in-flight non-SM (`transient:`) flush — whose synthetic session
    // id is never in the live-set — cannot have its claims stolen
    // mid-flush by an overlapping janitor pass.
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => "ALTER TABLE pending_delivery ADD COLUMN claimed_at_ms INTEGER",
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.claimed_at_ms column already present");
        } else {
            return Err(error);
        }
    }
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => "ALTER TABLE pending_delivery ADD COLUMN claim_token TEXT",
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let message = error.to_string().to_lowercase();
        if !message.contains("duplicate column") && !message.contains("already exists") {
            return Err(error);
        }
    }
    // Pre-reservation claims have unknown offer status. Preserve them rather
    // than infer that an already queued, unsequenced row was never offered.
    // Every new claim explicitly initializes this reservation marker to zero.
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => {
            "ALTER TABLE pending_delivery ADD COLUMN claim_offered INTEGER NOT NULL DEFAULT 1"
        }
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let message = error.to_string().to_lowercase();
        if !message.contains("duplicate column") && !message.contains("already exists") {
            return Err(error);
        }
    }
    // ADR-0017 Phase 3 Slice 5 / element 5 — schema-only groundwork
    // (PROPOSED column names/types, per the ADR Implementation Plan's "the
    // schema is specified in one place here to prevent dropping a column
    // group" instruction). Net-new on this table: the origin session's
    // SM-ID (or a server-assigned per-stream id for non-SM origins) and its
    // XEP-0198 inbound `h` value at the moment this stanza was ingested —
    // together the recipient-scoped dedup key `(recipient_jid,
    // origin_stream_id, inbound_seq)` — plus a per-`(origin_stream_id,
    // recipient)` ordering sequence number for sticky-failover gap
    // detection. All three stay NULL until a same-node/cross-node caller
    // populates them (no insert call site does yet — see this migration's
    // own doc note below); `original_receipt_at` (already present, above)
    // already covers the XEP-0203 ingress-timestamp requirement.
    //
    // **Deferred, recorded as a deviation**: populating these columns
    // requires threading the origin stream's id and `h` value through
    // every `pending_delivery` insert call site (Q6 promotion, direct
    // offline-DM fallback, MUC reflection fan-out) and building the
    // per-pair ordering/gap-detection consumer — cross-node stanza
    // ordering/dedup machinery the phase's own Non-goals exclude this
    // phase (no cross-node stanza routing GA; the cross-node
    // janitor-flush leg is deferred to Phase 4). Landing the columns now
    // (nullable, unpopulated) avoids a second migration once that
    // machinery lands, without pretending same-node-only Slice 5 needs
    // them populated yet.
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => "ALTER TABLE pending_delivery ADD COLUMN origin_stream_id TEXT",
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.origin_stream_id column already present");
        } else {
            return Err(error);
        }
    }
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => "ALTER TABLE pending_delivery ADD COLUMN inbound_seq INTEGER",
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.inbound_seq column already present");
        } else {
            return Err(error);
        }
    }
    let alter_sql = match storage.db.driver() {
        DatabaseDriver::Sqlite => "ALTER TABLE pending_delivery ADD COLUMN pair_sequence INTEGER",
    };
    if let Err(error) = storage.execute(alter_sql, ()).await {
        let msg = error.to_string().to_lowercase();
        if msg.contains("duplicate column") || msg.contains("already exists") {
            debug!("pending_delivery.pair_sequence column already present");
        } else {
            return Err(error);
        }
    }
    // Recipient-scoped dedup key (element 5, property 0: scoped by
    // recipient, never table-global — a fan-out of one origin stanza to N
    // recipients must insert N rows). Partial: only rows that actually
    // carry both dedup dimensions participate — legacy/not-yet-populated
    // rows (both NULL) never collide under this index regardless, but the
    // `WHERE` clause makes that explicit rather than relying on Postgres's
    // "NULLs are distinct" default.
    storage
        .execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_pending_delivery_dedup \
         ON pending_delivery (recipient_jid, origin_stream_id, inbound_seq) \
         WHERE origin_stream_id IS NOT NULL AND inbound_seq IS NOT NULL",
            (),
        )
        .await?;
    storage
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_pending_delivery_recipient \
         ON pending_delivery (recipient_jid, row_id)",
            (),
        )
        .await?;
    storage
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_pending_delivery_session \
         ON pending_delivery (flushed_in_session)",
            (),
        )
        .await?;
    // UNIQUE partial index on (recipient_jid, archive_stanza_id)
    // for Archived rows. XEP-0359 stanza-ids are unique per
    // archive (recipient bare JID); two pending_delivery rows
    // pointing at the same MAM entry would replay the same
    // message twice. Both SQLite (since 3.8.0) and Postgres
    // support partial indexes; the WHERE clause limits the
    // constraint to Archived rows so multiple Transient inserts
    // for the same recipient remain allowed (the typed
    // PendingPayload::Transient variant has no archive id to
    // collide on).
    storage
        .execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_pending_delivery_archived_unique \
         ON pending_delivery (recipient_jid, archive_stanza_id) \
         WHERE payload_kind = 'archived'",
            (),
        )
        .await?;
    storage
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_pending_delivery_notification_outbox \
         ON pending_delivery (notification_outboxed_at_ms, row_id) \
         WHERE payload_kind = 'archived' AND flushed_in_session IS NULL",
            (),
        )
        .await?;
    ensure_startup_migration_marker_table(storage).await?;
    reset_claims_for_ingress_v1014_once(storage).await?;
    if !startup_migration_marker_completed(storage, LEGACY_MAM_CLEANUP_MARKER).await? {
        let deleted_mam_frames = delete_legacy_mam_query_frames(storage).await?;
        mark_startup_migration_completed(storage, LEGACY_MAM_CLEANUP_MARKER).await?;
        if deleted_mam_frames > 0 {
            info!(
                deleted = deleted_mam_frames,
                "pending_delivery startup cleanup removed XEP-0313 MAM query frames"
            );
        }
    }
    super::recovery_order::initialize(storage.db).await
}

async fn ensure_startup_migration_marker_table(
    storage: &OwnerSchemaDb<'_>,
) -> Result<(), PendingStorageError> {
    let completed_at_type = timestamp_millis_sql_type(storage.db.driver());
    storage
        .execute(
            &format!(
                "CREATE TABLE IF NOT EXISTS pending_delivery_startup_migrations (\
                name TEXT PRIMARY KEY, \
                completed_at {completed_at_type} NOT NULL\
             )"
            ),
            (),
        )
        .await?;
    Ok(())
}

/// Bootstrap receipts independently of the ingress ledger. Serialize both table
/// creation and additive migration: `IF NOT EXISTS` alone races in PostgreSQL's
/// type catalog when replicas start together.
async fn initialize_promotion_receipts(
    storage: &OwnerSchemaDb<'_>,
) -> Result<(), PendingStorageError> {
    let mut tx = storage
        .db
        .begin_immediate()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS pending_delivery_sm_promotions (\
            origin_stream_id TEXT NOT NULL, \
            sequence BIGINT NOT NULL, \
            created_at_ms BIGINT NOT NULL DEFAULT 0, \
            PRIMARY KEY (origin_stream_id, sequence)\
        )",
        (),
    )
    .await
    .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    // Existing receipts predate this stamp. Zero means unknown age and only
    // selects them for source verification; age never authorizes deletion.
    let alter_sql = "ALTER TABLE pending_delivery_sm_promotions ADD COLUMN created_at_ms BIGINT NOT NULL DEFAULT 0";
    {
        let mut columns = tx
            .query("PRAGMA table_info(pending_delivery_sm_promotions)", ())
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        let mut has_timestamp = false;
        while let Some(column) = columns
            .next()
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?
        {
            let name: String = column
                .get(1)
                .map_err(|error| PendingStorageError::Other(error.to_string()))?;
            has_timestamp |= name == "created_at_ms";
        }
        if !has_timestamp {
            tx.execute(alter_sql, ())
                .await
                .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        }
    }
    tx.commit()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))
}

/// Release pending rows claimed by SM sessions discarded by the V1014
/// ingress cutover. `pending_delivery` owns its schema, so this transition
/// lives here rather than in the global migration ledger.
///
/// The marker check, exact three-column release update, and marker insert are
/// one transaction. Postgres serializes concurrent replicas with a
/// transaction-scoped advisory lock; SQLite's `BEGIN IMMEDIATE` provides the
/// equivalent single-writer exclusion. Re-checking the marker under that lock
/// prevents a later replica from clearing a claim acquired after the first
/// replica completed the cutover reset.
async fn reset_claims_for_ingress_v1014_once(
    storage: &OwnerSchemaDb<'_>,
) -> Result<(), PendingStorageError> {
    let mut tx = storage
        .db
        .begin_immediate()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;

    let mut rows = tx
        .query(
            "SELECT 1 FROM pending_delivery_startup_migrations WHERE name = ? LIMIT 1",
            crate::db_params![V1014_CLAIM_RESET_MARKER],
        )
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    let already_completed = rows
        .next()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?
        .is_some();
    drop(rows);
    if already_completed {
        tx.commit()
            .await
            .map_err(|error| PendingStorageError::Other(error.to_string()))?;
        return Ok(());
    }

    let released = tx
        .execute(
            "UPDATE pending_delivery SET flushed_in_session = NULL, \
                                         outbound_sequence = NULL, \
                                         claimed_at_ms = NULL",
            (),
        )
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    let marker_sql =
        "INSERT OR IGNORE INTO pending_delivery_startup_migrations (name, completed_at) \
             VALUES (?, ?)";
    tx.execute(
        marker_sql,
        crate::db_params![
            V1014_CLAIM_RESET_MARKER,
            chrono::Utc::now().timestamp_millis()
        ],
    )
    .await
    .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    tx.commit()
        .await
        .map_err(|error| PendingStorageError::Other(error.to_string()))?;
    if released > 0 {
        info!(
            released,
            "pending_delivery startup migration released claims discarded by ingress V1014"
        );
    }
    Ok(())
}
