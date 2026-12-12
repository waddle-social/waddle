use super::CallTeardownOutboxError;
use crate::db::ConnectionGuard;
use crate::db::Database;

pub(super) async fn initialize(db: &Database) -> Result<(), CallTeardownOutboxError> {
    let timestamp_type = crate::db::i64_sql_type();
    let connection = db.guard().await?;
    connection
        .execute(&table_sql("call_teardown_outbox", timestamp_type), ())
        .await?;
    add_non_blank_text_column_if_missing(&connection, "producing_node").await?;
    add_non_blank_text_column_if_missing(&connection, "session_binding").await?;
    add_non_blank_text_column_if_missing(&connection, "occupant").await?;
    add_non_blank_text_column_if_missing(&connection, "unbound_occupant").await?;
    add_non_blank_text_column_if_missing(&connection, "binding_id").await?;
    if !sqlite_column_present(&connection, "expected_admission_ms").await? {
        connection.execute("ALTER TABLE call_teardown_outbox ADD COLUMN expected_admission_ms INTEGER NULL CHECK (expected_admission_ms IS NULL OR expected_admission_ms >= 0)", ()).await?;
    }
    if !sqlite_column_present(&connection, "retirement_cause").await? {
        connection.execute("ALTER TABLE call_teardown_outbox ADD COLUMN retirement_cause INTEGER NOT NULL DEFAULT 0 CHECK (retirement_cause IN (0,1,2) AND (retirement_cause=0 OR action='retire_displaced_participant'))", ()).await?;
    }
    if !sqlite_column_present(&connection, "authorization_cause").await? {
        connection.execute("ALTER TABLE call_teardown_outbox ADD COLUMN authorization_cause INTEGER NOT NULL DEFAULT 0 CHECK (authorization_cause IN (0,1,2,3,4) AND (authorization_cause=0 OR action='recheck_muc_authorization' OR (action='remove_participant' AND authorization_cause IN (2,3))))", ()).await?;
    }
    if !sqlite_column_present(&connection, "observed_revocation").await? {
        connection.execute("ALTER TABLE call_teardown_outbox ADD COLUMN observed_revocation INTEGER NOT NULL DEFAULT 0 CHECK (observed_revocation IN (0,1) AND (observed_revocation=0 OR (action='remove_participant' AND authorization_cause=3 AND binding_id IS NOT NULL AND participant_sid IS NOT NULL AND participant_sid<>'')))", ()).await?;
    }
    drop(connection);
    upgrade_retirement_action(db).await?;
    let connection = db.guard().await?;
    connection
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_call_teardown_outbox_status_due \
             ON call_teardown_outbox (status, next_attempt_at_ms, created_at_ms)",
            (),
        )
        .await?;
    // The enqueue-path dedupe SELECT filters on (status, call_id,
    // action, …); without its own index it degrades to scanning the
    // queued backlog on the websocket/webhook hot path (#1612 review
    // round 12).
    connection
        .execute(
            "CREATE INDEX IF NOT EXISTS idx_call_teardown_outbox_dedupe \
             ON call_teardown_outbox (status, call_id, action)",
            (),
        )
        .await?;
    Ok(())
}

/// Adds a `TEXT NULL CHECK (<column> IS NULL OR <column> <> '')` column
/// to `call_teardown_outbox` when it is missing. Postgres delegates to
/// `ADD COLUMN IF NOT EXISTS`; SQLite has no such clause, so the column
/// is probed via `PRAGMA table_info` first. Either way every DDL
/// failure surfaces as the typed `DatabaseError` — no substring
/// matching on `error.to_string()`.
///
/// `column` MUST be a compile-time identifier constant: DDL cannot bind
/// parameters, so it is interpolated into the statement.
async fn add_non_blank_text_column_if_missing(
    connection: &ConnectionGuard,
    column: &'static str,
) -> Result<(), CallTeardownOutboxError> {
    {
        if sqlite_column_present(connection, column).await? {
            return Ok(());
        }
        connection
            .execute(
                &format!(
                    "ALTER TABLE call_teardown_outbox ADD COLUMN \
                         {column} TEXT NULL CHECK ({column} IS NULL OR {column} <> '')"
                ),
                (),
            )
            .await?;
    }
    Ok(())
}

/// SQLite-only: returns `true` when `column` already exists on
/// `call_teardown_outbox`. `PRAGMA table_info` reports the column name
/// at index 1.
async fn sqlite_column_present(
    connection: &ConnectionGuard,
    column: &str,
) -> Result<bool, CallTeardownOutboxError> {
    let mut rows = connection
        .query("PRAGMA table_info(call_teardown_outbox)", ())
        .await?;
    while let Some(row) = rows.next().await? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

const ACTION_CHECK: &str = "action IN ('remove_participant','retire_displaced_participant','delete_room','muji_presence_clear','muji_presence_clear_only','recheck_muc_authorization','muji_room_sweep','call_thread_end_retry')";
const TARGET_CHECK: &str = "\
    (action = 'remove_participant' AND identity IS NOT NULL AND room_jid IS NULL) \
    OR (action = 'retire_displaced_participant' AND identity IS NOT NULL AND room_jid IS NULL AND (participant_sid IS NULL OR participant_sid <> '') AND (participant_sid IS NOT NULL OR occupant IS NOT NULL)) \
    OR (action = 'delete_room' AND identity IS NULL AND room_jid IS NULL AND participant_sid IS NULL) \
    OR (action = 'muji_presence_clear' AND identity IS NOT NULL AND room_jid IS NOT NULL) \
    OR (action = 'muji_presence_clear_only' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) \
    OR (action = 'recheck_muc_authorization' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) \
    OR (action = 'muji_room_sweep' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND (room_sid IS NOT NULL OR (binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL))) \
    OR (action = 'call_thread_end_retry' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND thread_id IS NOT NULL AND anchor_origin_id IS NOT NULL AND thread_started_at_ms IS NOT NULL AND thread_ended_at_ms IS NOT NULL)";

// Both arguments are compile-time identifiers/types supplied below, never input.
fn table_sql(table: &'static str, timestamp_type: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {table} (\
                    intent_id TEXT PRIMARY KEY, \
                    call_id TEXT NOT NULL, \
                    binding_id TEXT NULL CHECK (binding_id IS NULL OR binding_id <> ''), \
                    expected_admission_ms INTEGER NULL CHECK (expected_admission_ms IS NULL OR expected_admission_ms >= 0), \
                    identity TEXT NULL CHECK (identity IS NULL OR identity <> ''), \
                    room_jid TEXT NULL CHECK (room_jid IS NULL OR room_jid <> ''), \
                    action TEXT NOT NULL CHECK ({ACTION_CHECK}), \
                    generation INTEGER NULL CHECK (generation IS NULL OR generation > 0), \
                    occupant TEXT NULL CHECK (occupant IS NULL OR occupant <> ''), \
                    unbound_occupant TEXT NULL CHECK (unbound_occupant IS NULL OR unbound_occupant <> ''), \
                    room_sid TEXT NULL, \
                    participant_sid TEXT NULL, \
                    session_binding TEXT NULL CHECK (session_binding IS NULL OR session_binding <> ''), \
                    thread_id TEXT NULL CHECK (thread_id IS NULL OR thread_id <> ''), \
                    anchor_origin_id TEXT NULL CHECK (anchor_origin_id IS NULL OR anchor_origin_id <> ''), \
                    thread_started_at_ms {timestamp_type} NULL, \
                    thread_ended_at_ms {timestamp_type} NULL, \
                    producing_node TEXT NULL CHECK (producing_node IS NULL OR producing_node <> ''), \
                    status TEXT NOT NULL CHECK (status IN ('queued','in-progress','done','failed')), \
                    attempt_count INTEGER NOT NULL DEFAULT 0, \
                    last_error TEXT NULL, \
                    next_attempt_at_ms {timestamp_type} NULL, \
                    claimed_at_ms {timestamp_type} NULL, \
                    claim_token TEXT NULL, \
                    created_at_ms {timestamp_type} NOT NULL, \
                    updated_at_ms {timestamp_type} NOT NULL, \
                    retirement_cause INTEGER NOT NULL DEFAULT 0 CHECK (retirement_cause IN (0,1,2) AND (retirement_cause=0 OR action='retire_displaced_participant')), \
                    authorization_cause INTEGER NOT NULL DEFAULT 0 CHECK (authorization_cause IN (0,1,2,3,4) AND (authorization_cause=0 OR action='recheck_muc_authorization' OR (action='remove_participant' AND authorization_cause IN (2,3)))), \
                    observed_revocation INTEGER NOT NULL DEFAULT 0 CHECK (observed_revocation IN (0,1) AND (observed_revocation=0 OR (action='remove_participant' AND authorization_cause=3 AND binding_id IS NOT NULL AND participant_sid IS NOT NULL AND participant_sid<>''))), \
                    CHECK ({TARGET_CHECK}), \
                    CHECK ((thread_id IS NULL AND anchor_origin_id IS NULL AND thread_started_at_ms IS NULL AND thread_ended_at_ms IS NULL) OR action = 'call_thread_end_retry')\
                )"
    )
}

/// Expand the action set and durable sweep fence atomically. This outbox predates the migration ledger;
/// like its existing column upgrades, its schema is initialized by the store.
async fn upgrade_retirement_action(db: &Database) -> Result<(), CallTeardownOutboxError> {
    db.write(|transaction| {
        let mut rows = transaction.query(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'call_teardown_outbox'",
                (),
            )?;
        let Some(row) = rows.next_row() else {
            return Err(crate::db::DatabaseError::QueryFailed(
                "call_teardown_outbox table is missing".into(),
            )
            .into());
        };
        let current: String = row.get(0)?;
        drop(rows);
        if !current.contains("participant_sid IS NOT NULL OR occupant IS NOT NULL")
            || !current.contains("'muji_presence_clear_only'")
            || !current.contains("'recheck_muc_authorization'")
            || !current.contains("room_sid IS NOT NULL OR (binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL)")
        {
            let mut rows = transaction
                .query(
                    "SELECT sql FROM sqlite_master WHERE tbl_name = 'call_teardown_outbox' \
                     AND type IN ('index', 'trigger') AND sql IS NOT NULL",
                    (),
                )?;
            let mut dependent_schema = Vec::new();
            while let Some(row) = rows.next_row() {
                dependent_schema.push(row.get::<String>(0)?);
            }
            drop(rows);
            transaction
                .execute(&table_sql("call_teardown_outbox_retirement", "INTEGER"), ())?;
            transaction.execute(
                    "INSERT INTO call_teardown_outbox_retirement (\
                        intent_id, call_id, identity, room_jid, action, generation, occupant, \
                        room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, \
                        thread_started_at_ms, thread_ended_at_ms, producing_node, status, \
                        attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, \
                        created_at_ms, updated_at_ms, unbound_occupant, binding_id, expected_admission_ms, retirement_cause, authorization_cause, observed_revocation\
                     ) SELECT intent_id, call_id, identity, room_jid, action, generation, occupant, \
                        room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, \
                        thread_started_at_ms, thread_ended_at_ms, producing_node, status, \
                        attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, \
                        created_at_ms, updated_at_ms, unbound_occupant, binding_id, expected_admission_ms, retirement_cause, authorization_cause, observed_revocation \
                     FROM call_teardown_outbox",
                    (),
                )?;
            transaction
                .execute("DROP TABLE call_teardown_outbox", ())?;
            transaction
                .execute(
                    "ALTER TABLE call_teardown_outbox_retirement RENAME TO call_teardown_outbox",
                    (),
                )?;
            for statement in dependent_schema {
                transaction.execute(&statement, ())?;
            }
        }
        Ok(())
    })
    .await
}
