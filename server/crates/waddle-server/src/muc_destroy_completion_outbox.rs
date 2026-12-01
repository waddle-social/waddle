//! Clustering-owned crash-recovery outbox for completed MUC destroys.
//!
//! The table is intentionally outside the application migration ledger: it is
//! support state for clustered MUC recovery, not application schema history.

use crate::db::{Database, DatabaseDriver, DatabaseError};

/// A restricted runtime may only adopt an owner-prepared outbox on its
/// physically attested main lane. The legacy constructor still owns bootstrap.
#[derive(Debug, thiserror::Error)]
pub enum MucDestroyRuntimeAttachError {
    #[error("MUC destroy outbox attachment requires PostgreSQL")]
    PostgresRequired,
    #[error("MUC destroy outbox attachment requires the main admission lane")]
    MainLaneRequired,
    #[error("MUC destroy outbox attachment requires a physically attested pool")]
    AttestedPoolRequired,
    #[error("MUC destroy outbox attachment found a different active schema")]
    ActiveSchemaMismatch,
    #[error("could not verify the PostgreSQL {setting} bound for MUC destroy outbox attachment")]
    InvalidTimeoutSetting { setting: &'static str },
    #[error("MUC destroy outbox relation or index has an unexpected shape")]
    InvalidSchema,
    #[error("the MUC destroy outbox runtime role or grants are unsafe")]
    UnsafeRuntimeRole,
    #[error("failed to inspect the MUC destroy outbox relation: {0}")]
    Relation(#[source] DatabaseError),
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

/// Completions waiting in the outbox and the age of the oldest, on the
/// caller's clock. A row armed for a destroy that has not committed carries
/// `available_at_ms = i64::MAX` and is not waiting.
pub(crate) async fn destroy_completion_backlog(
    db: &Database,
    now_ms: i64,
) -> Result<(u64, std::time::Duration), DatabaseError> {
    let connection = db.guard().await?;
    let mut rows = connection
        .query(
            "SELECT CAST(COUNT(*) AS BIGINT), CAST(COALESCE(MIN(available_at_ms), ?) AS BIGINT) \
             FROM clustering_muc_destroy_outbox WHERE available_at_ms <> ?",
            crate::db_params![now_ms, i64::MAX],
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok((0, std::time::Duration::ZERO));
    };
    let waiting = u64::try_from(row.get::<i64>(0)?).unwrap_or_default();
    let oldest_ms = u64::try_from(now_ms.saturating_sub(row.get::<i64>(1)?)).unwrap_or_default();
    Ok((waiting, std::time::Duration::from_millis(oldest_ms)))
}

/// Owns startup schema bootstrap for the MUC destroy completion outbox.
#[derive(Clone)]
pub struct MucDestroyCompletionOutboxStore {
    _db: Database,
}

impl MucDestroyCompletionOutboxStore {
    pub async fn try_new(db: Database) -> Result<Self, DatabaseError> {
        Self::ensure_schema(&db).await?;
        Ok(Self { _db: db })
    }

    async fn ensure_schema(db: &Database) -> Result<(), DatabaseError> {
        match db.driver() {
            DatabaseDriver::Sqlite => Self::ensure_sqlite_schema(db).await,
        }
    }

    async fn ensure_sqlite_schema(db: &Database) -> Result<(), DatabaseError> {
        let connection = db.guard().await?;
        connection
            .execute(
                r#"
                CREATE TABLE IF NOT EXISTS clustering_muc_destroy_outbox (
                attempt_id      TEXT PRIMARY KEY,
                payload_json    TEXT NOT NULL,
                lifecycle_id    TEXT,
                origin_instance_id TEXT,
                available_at_ms INTEGER NOT NULL,
                    lease_token     TEXT,
                    leased_at_ms    INTEGER
                )
                "#,
                (),
            )
            .await?;
        if let Err(error) = connection
            .execute(
                "ALTER TABLE clustering_muc_destroy_outbox ADD COLUMN lifecycle_id TEXT",
                (),
            )
            .await
        {
            let message = error.to_string().to_lowercase();
            if !message.contains("duplicate column") && !message.contains("already exists") {
                return Err(error);
            }
        }
        if let Err(error) = connection
            .execute(
                "ALTER TABLE clustering_muc_destroy_outbox ADD COLUMN origin_instance_id TEXT",
                (),
            )
            .await
        {
            let message = error.to_string().to_lowercase();
            if !message.contains("duplicate column") && !message.contains("already exists") {
                return Err(error);
            }
        }
        connection
            .execute(
                "CREATE INDEX IF NOT EXISTS clustering_muc_destroy_outbox_due_idx \
                 ON clustering_muc_destroy_outbox (available_at_ms, leased_at_ms)",
                (),
            )
            .await?;
        Ok(())
    }
}

/// Lease token under which a committed destroy completion is armed for the
/// owner-IQ handler that requested it.
///
/// The row becomes due in the transaction that commits the destroy, and
/// every node's completion janitor leases due rows. Arming the row already
/// leased keeps it out of every janitor's reach for one lease window, so the
/// handler is the one that delivers the completion and can put the
/// requester's destroy presence ahead of its IQ result. The token is derived
/// from the attempt, which only the committing handler and the row itself
/// know; the handler exchanges it for a private token when it claims. If the
/// handler never claims, the lease lapses and a janitor completes the work.
pub(crate) fn inline_destroy_lease_token(attempt: &waddle_xmpp::muc::DestroyAttemptId) -> String {
    format!("inline:{}", attempt.as_uuid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DatabaseConfig;

    async fn column_nullability(db: &Database, column: &str) -> Option<String> {
        let conn = db.guard().await.expect("guard");
        let mut rows = conn
            .query(
                "SELECT is_nullable FROM information_schema.columns \
                 WHERE table_schema = current_schema() \
                   AND table_name = 'clustering_muc_destroy_outbox' \
                   AND column_name = ?",
                crate::db_params![column],
            )
            .await
            .expect("query outbox column nullability");
        rows.next()
            .await
            .expect("read outbox column nullability")
            .map(|row| row.get(0).expect("decode outbox column nullability"))
    }
}
