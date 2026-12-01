use super::{DatabaseError, NotificationOutboxError, NotificationOutboxStore, SuppressedReason};
use crate::db::DatabaseDriver;
use crate::db::Transaction;

impl NotificationOutboxStore {
    pub(super) async fn initialize(&self) -> Result<(), NotificationOutboxError> {
        self.validate_typed_schema_contract()?;
        {
            self.initialize_schema().await?;
            self.adopt_legacy_candidate_ids().await?;
            self.adopt_legacy_ancestry().await?;
        }
        Ok(())
    }

    pub(super) fn validate_typed_schema_contract(&self) -> Result<(), NotificationOutboxError> {
        // Startup invariant: every closed-set typed `SuppressedReason`
        // db value MUST round-trip through `from_db_value`. This is a
        // typed sanity check that the enum, its db values, the schema
        // CHECK constraint, and the prometheus labels are in lockstep.
        // A mismatched build fails fast at process start rather than
        // surfacing as a confusing `CHECK violation` during the first
        // real suppression.
        for reason in SuppressedReason::ALL.iter().copied() {
            let db = reason.as_db_value();
            let decoded = SuppressedReason::from_db_value(db)?;
            if decoded != reason {
                return Err(NotificationOutboxError::InvalidSuppressedReason(format!(
                    "round-trip mismatch for {db}: decoded {decoded:?}",
                )));
            }
        }
        Ok(())
    }

    async fn initialize_schema(&self) -> Result<(), NotificationOutboxError> {
        let i64_type = crate::db::i64_sql_type(self.db.driver());
        self.execute(&format!("CREATE TABLE IF NOT EXISTS notification_outbox_lineage (candidate_delivery_id TEXT NOT NULL, job_id TEXT NOT NULL, settled_at_ms {i64_type}, PRIMARY KEY (candidate_delivery_id, job_id))"), ()).await?;
        self.execute("CREATE INDEX IF NOT EXISTS idx_notification_outbox_lineage_job ON notification_outbox_lineage (job_id)", ()).await?;
        self.execute(&notification_candidates_table_sql(i64_type, true), ())
            .await?;
        self.query("SELECT sender_jid FROM notification_candidates LIMIT 0", ())
            .await?;
        self.add_column_if_missing(
            "notification_candidates",
            "policy_error_count INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        let candidate_next_attempt_column = format!("next_attempt_at_ms {i64_type}");
        self.add_column_if_missing("notification_candidates", &candidate_next_attempt_column)
            .await?;
        // Add every copied column before CHECK rebuilds, which must preserve
        // frozen payloads, scheduling identities and quarantine evidence.
        self.add_column_if_missing("notification_candidates", "suppressed_reason TEXT")
            .await?;
        self.add_column_if_missing(
            "notification_candidates",
            "noping INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        self.add_column_if_missing(
            "notification_candidates",
            "no_store INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        self.add_column_if_missing(
            "notification_candidates",
            "no_permanent_store INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        // #719: message-body snapshot for the optional XEP-0357 §5.4
        // `last-message-body`. Nullable — dropped when a XEP-0334
        // storage hint applies.
        self.add_column_if_missing("notification_candidates", "last_message_body TEXT")
            .await?;
        // #780: XEP-0444 reaction-only hint, message-frozen at T0 like
        // `noping`; T1 suppresses with `xep0444_reaction`.
        self.add_column_if_missing(
            "notification_candidates",
            "reaction INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        self.add_column_if_missing("notification_candidates", "delivery_id TEXT")
            .await?;
        self.add_column_if_missing(
            "notification_candidates",
            &format!("quarantined_at_ms {i64_type}"),
        )
        .await?;
        self.add_column_if_missing(
            "notification_candidates",
            "quarantined_suppressed_reason TEXT",
        )
        .await?;
        self.add_column_if_missing("notification_candidates", "call_sid TEXT")
            .await?;
        self.add_column_if_missing("notification_candidates", "call_video INTEGER")
            .await?;
        self.quarantine_legacy_candidates_before_checks().await?;
        self.migrate_notification_candidates_reason_constraint(i64_type)
            .await?;
        self.migrate_notification_candidates_class_constraint(i64_type)
            .await?;
        self.migrate_notification_candidates_suppressed_reason_constraint(i64_type)
            .await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_candidates_recipient_created \
             ON notification_candidates (recipient_bare_jid, created_at_ms)",
            (),
        )
        .await?;
        self.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_notification_candidates_identity \
             ON notification_candidates (recipient_bare_jid, conversation_jid, thread_id, stanza_id, class)",
            (),
        )
        .await?;
        self.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_notification_candidates_missed_call \
             ON notification_candidates (recipient_bare_jid, conversation_jid, call_sid) \
             WHERE class = 'missed_call'",
            (),
        )
        .await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_candidates_pending_worker \
             ON notification_candidates (created_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) \
             WHERE outboxed_at_ms IS NULL",
            (),
        )
        .await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_candidates_outboxed_prune \
             ON notification_candidates (outboxed_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) \
             WHERE outboxed_at_ms IS NOT NULL",
            (),
        )
        .await?;
        self.execute(&notification_outbox_table_sql(i64_type, true), ())
            .await?;
        self.query(
            "SELECT sender_jid, sender_jids FROM notification_outbox LIMIT 0",
            (),
        )
        .await?;
        self.add_column_if_missing("notification_outbox", "claim_token TEXT")
            .await?;
        self.add_column_if_missing(
            "notification_outbox",
            "policy_error_count INTEGER NOT NULL DEFAULT 0",
        )
        .await?;
        // Add frozen state before a CHECK rebuild, then copy it with the
        // original fields. Older writers may have accepted even unfrozen jobs,
        // including on another database: unclassified legacy rows retain custody.
        self.add_column_if_missing("notification_outbox", "summary_sender_jid TEXT")
            .await?;
        self.add_column_if_missing("notification_outbox", "summary_body TEXT")
            .await?;
        self.add_column_if_missing("notification_outbox", "approved_payload_xml TEXT")
            .await?;
        self.add_column_if_missing("notification_outbox", "approved_publish_options_xml TEXT")
            .await?;
        self.add_column_if_missing("notification_outbox", "queue_acceptance_may_exist INTEGER NOT NULL DEFAULT 1 CHECK (queue_acceptance_may_exist IN (0, 1))").await?;
        self.migrate_notification_outbox_class_constraint(i64_type)
            .await?;
        self.migrate_coalescing_index().await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_outbox_conversation_status \
             ON notification_outbox (recipient_bare_jid, conversation_jid, thread_id, status)",
            (),
        )
        .await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_outbox_status_next_attempt \
             ON notification_outbox (status, next_attempt_at_ms, created_at_ms)",
            (),
        )
        .await?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS idx_notification_outbox_retention_prune \
             ON notification_outbox (status, updated_at_ms, job_id) \
             WHERE status IN ('published', 'failed')",
            (),
        )
        .await?;
        Ok(())
    }

    async fn migrate_coalescing_index(&self) -> Result<(), NotificationOutboxError> {
        let mut tx = self.db.begin_immediate().await?;
        let result = migrate_coalescing_index_tx(&mut tx).await;
        match result {
            Ok(()) => {
                tx.commit().await?;
                Ok(())
            }
            Err(error) => {
                tx.rollback().await?;
                Err(error)
            }
        }
    }

    /// Scheduling identities confer neither canonical nor provider authority.
    /// Assign them in bounded batches without changing frozen candidate data.
    async fn adopt_legacy_candidate_ids(&self) -> Result<(), NotificationOutboxError> {
        let sql = match self.db.driver() {
            DatabaseDriver::Sqlite => {
                // Each row receives an independent UUIDv4 scheduler identity.
                "UPDATE notification_candidates SET delivery_id = lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-4' || substr(lower(hex(randomblob(2))), 2, 3) || '-8' || substr(lower(hex(randomblob(2))), 2, 3) || '-' || lower(hex(randomblob(6))) WHERE rowid IN (SELECT rowid FROM notification_candidates WHERE delivery_id IS NULL AND quarantined_at_ms IS NULL LIMIT 128) AND delivery_id IS NULL AND quarantined_at_ms IS NULL"
            }
        };
        loop {
            let mut tx = self.db.begin_immediate().await?;
            let adopted = tx.execute(sql, ()).await?;
            tx.commit().await?;
            if adopted == 0 {
                return Ok(());
            }
        }
    }

    async fn migrate_notification_candidates_reason_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        match self.db.driver() {
            DatabaseDriver::Sqlite => {
                self.migrate_sqlite_notification_candidates_reason_constraint(i64_type)
                    .await
            }
        }
    }

    async fn migrate_sqlite_notification_candidates_reason_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        if !self
            .sqlite_notification_candidates_reason_constraint_is_stale()
            .await?
        {
            return Ok(());
        }

        let mut tx = self.db.begin().await?;
        for index in NOTIFICATION_CANDIDATES_INDEXES {
            tx.execute(&format!("DROP INDEX IF EXISTS {index}"), ())
                .await?;
        }
        tx.execute(
            "ALTER TABLE notification_candidates RENAME TO notification_candidates_old_reason_check",
            (),
        )
        .await?;
        tx.execute(&notification_candidates_table_sql(i64_type, false), ())
            .await?;
        tx.execute(
            &copy_notification_candidates_sql("notification_candidates_old_reason_check"),
            (),
        )
        .await?;
        tx.execute("DROP TABLE notification_candidates_old_reason_check", ())
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn sqlite_notification_candidates_reason_constraint_is_stale(
        &self,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notification_candidates'",
                (),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(false);
        };
        let create_sql: String = row.get(0)?;
        Ok(!notification_candidates_reason_constraint_matches_expected(
            &create_sql,
        ))
    }

    async fn migrate_notification_candidates_class_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        match self.db.driver() {
            DatabaseDriver::Sqlite => {
                self.migrate_sqlite_notification_candidates_class_constraint(i64_type)
                    .await
            }
        }
    }

    async fn migrate_sqlite_notification_candidates_class_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        if !self
            .sqlite_notification_candidates_class_constraint_is_stale()
            .await?
        {
            return Ok(());
        }

        let mut tx = self.db.begin().await?;
        for index in NOTIFICATION_CANDIDATES_INDEXES {
            tx.execute(&format!("DROP INDEX IF EXISTS {index}"), ())
                .await?;
        }
        tx.execute(
            "ALTER TABLE notification_candidates RENAME TO notification_candidates_old_class_check",
            (),
        )
        .await?;
        tx.execute(&notification_candidates_table_sql(i64_type, false), ())
            .await?;
        tx.execute(
            &copy_notification_candidates_sql("notification_candidates_old_class_check"),
            (),
        )
        .await?;
        tx.execute("DROP TABLE notification_candidates_old_class_check", ())
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn sqlite_notification_candidates_class_constraint_is_stale(
        &self,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notification_candidates'",
                (),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(false);
        };
        let create_sql: String = row.get(0)?;
        Ok(!notification_candidates_class_constraint_matches_expected(
            &create_sql,
        ))
    }

    async fn migrate_notification_candidates_suppressed_reason_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        match self.db.driver() {
            DatabaseDriver::Sqlite => {
                self.migrate_sqlite_notification_candidates_suppressed_reason_constraint(i64_type)
                    .await
            }
        }
    }

    /// SQLite does not enforce CHECK constraints added after CREATE
    /// TABLE for existing rows, and adding a new CHECK requires a
    /// rebuild. Following the existing pattern, when the current
    /// schema text does not advertise the expected suppressed_reason
    /// CHECK we rebuild via rename-old → create-new → copy.
    async fn migrate_sqlite_notification_candidates_suppressed_reason_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        if !self
            .sqlite_notification_candidates_suppressed_reason_constraint_is_stale()
            .await?
        {
            return Ok(());
        }

        let mut tx = self.db.begin().await?;
        for index in NOTIFICATION_CANDIDATES_INDEXES {
            tx.execute(&format!("DROP INDEX IF EXISTS {index}"), ())
                .await?;
        }
        tx.execute(
            "ALTER TABLE notification_candidates RENAME TO notification_candidates_old_suppressed_reason_check",
            (),
        )
        .await?;
        tx.execute(&notification_candidates_table_sql(i64_type, false), ())
            .await?;
        // This rebuild runs AFTER every add_column_if_missing in
        // `initialize` (unlike the legacy reason/class rebuilds), so
        // the copy list must carry the FULL current column set — a
        // pre-existing DB forced through this rebuild by a new
        // suppressed_reason value must not lose in-flight candidates'
        // `last_message_body` / `reaction` bits (Codex review on the
        // #780 PR).
        tx.execute(
            &copy_notification_candidates_sql(
                "notification_candidates_old_suppressed_reason_check",
            ),
            (),
        )
        .await?;
        tx.execute(
            "DROP TABLE notification_candidates_old_suppressed_reason_check",
            (),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn sqlite_notification_candidates_suppressed_reason_constraint_is_stale(
        &self,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notification_candidates'",
                (),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(false);
        };
        let create_sql: String = row.get(0)?;
        Ok(!notification_candidates_suppressed_reason_constraint_matches_expected(&create_sql))
    }

    async fn migrate_notification_outbox_class_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        match self.db.driver() {
            DatabaseDriver::Sqlite => {
                self.migrate_sqlite_notification_outbox_class_constraint(i64_type)
                    .await
            }
        }
    }

    async fn migrate_sqlite_notification_outbox_class_constraint(
        &self,
        i64_type: &str,
    ) -> Result<(), NotificationOutboxError> {
        if !self
            .sqlite_notification_outbox_class_constraint_is_stale()
            .await?
        {
            return Ok(());
        }

        let mut tx = self.db.begin().await?;
        for index in NOTIFICATION_OUTBOX_INDEXES {
            tx.execute(&format!("DROP INDEX IF EXISTS {index}"), ())
                .await?;
        }
        tx.execute(
            "ALTER TABLE notification_outbox RENAME TO notification_outbox_old_class_check",
            (),
        )
        .await?;
        tx.execute(&notification_outbox_table_sql(i64_type, false), ())
            .await?;
        tx.execute(
            r#"
            INSERT INTO notification_outbox (
                job_id,
                recipient_bare_jid,
                push_service_jid,
                node,
                conversation_jid,
                sender_jid,
                sender_jids,
                thread_id,
                class,
                message_count,
                context_xml,
                summary_sender_jid,
                summary_body,
                approved_payload_xml,
                approved_publish_options_xml,
                queue_acceptance_may_exist,
                status,
                attempt_count,
                policy_error_count,
                last_error,
                next_attempt_at_ms,
                claimed_at_ms,
                claim_token,
                created_at_ms,
                updated_at_ms,
                published_at_ms
            )
            SELECT
                job_id,
                recipient_bare_jid,
                push_service_jid,
                node,
                conversation_jid,
                sender_jid,
                sender_jids,
                thread_id,
                class,
                message_count,
                context_xml,
                summary_sender_jid,
                summary_body,
                approved_payload_xml,
                approved_publish_options_xml,
                queue_acceptance_may_exist,
                status,
                attempt_count,
                policy_error_count,
                last_error,
                next_attempt_at_ms,
                claimed_at_ms,
                claim_token,
                created_at_ms,
                updated_at_ms,
                published_at_ms
            FROM notification_outbox_old_class_check
            "#,
            (),
        )
        .await?;
        tx.execute("DROP TABLE notification_outbox_old_class_check", ())
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn sqlite_notification_outbox_class_constraint_is_stale(
        &self,
    ) -> Result<bool, NotificationOutboxError> {
        let mut rows = self
            .query(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'notification_outbox'",
                (),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(false);
        };
        let create_sql: String = row.get(0)?;
        Ok(!notification_outbox_class_constraint_matches_expected(
            &create_sql,
        ))
    }

    async fn add_column_if_missing(
        &self,
        table: &str,
        column_def: &str,
    ) -> Result<(), NotificationOutboxError> {
        let alter_sql = match self.db.driver() {
            DatabaseDriver::Sqlite => {
                format!("ALTER TABLE {table} ADD COLUMN {column_def}")
            }
        };
        if let Err(error) = self.execute(&alter_sql, ()).await {
            let msg = error.to_string().to_lowercase();
            if msg.contains("duplicate column") || msg.contains("already exists") {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }
}

fn quoted_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

// Compare tokens rather than deleting whitespace inside SQL identifiers or
// literals. PostgreSQL adds harmless parentheses and text casts when rendering.
pub(super) fn predicate_tokens(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch.is_whitespace() || matches!(ch, '(' | ')') {
            index += 1;
            continue;
        }
        if matches!(ch, '\'' | '"') {
            let quote = ch;
            let mut token = String::from(ch);
            index += 1;
            while index < chars.len() {
                let next = chars[index];
                token.push(next);
                index += 1;
                if next == quote {
                    if chars.get(index) == Some(&quote) {
                        token.push(quote);
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            if quote == '"'
                && [
                    "status",
                    "approved_payload_xml",
                    "queue_acceptance_may_exist",
                ]
                .iter()
                .any(|name| token == quoted_identifier(name))
            {
                token = token.trim_matches('"').to_owned();
            }
            tokens.push(token);
        } else if ch.is_alphanumeric() || ch == '_' {
            let mut token = String::new();
            while index < chars.len() && (chars[index].is_alphanumeric() || chars[index] == '_') {
                token.push(chars[index]);
                index += 1;
            }
            tokens.push(token.to_ascii_lowercase());
        } else if ch == ':' && chars.get(index + 1) == Some(&':') {
            tokens.push("::".to_owned());
            index += 2;
        } else {
            tokens.push(ch.to_string());
            index += 1;
        }
    }
    let mut normalized = Vec::new();
    let mut position = 0;
    while position < tokens.len() {
        if tokens[position] == "::" && tokens.get(position + 1).is_some_and(|next| next == "text") {
            position += 2;
        } else {
            normalized.push(tokens[position].clone());
            position += 1;
        }
    }
    normalized
}

async fn migrate_coalescing_index_tx(
    tx: &mut Transaction<'_>,
) -> Result<(), NotificationOutboxError> {
    let qualified = |name: &str| quoted_identifier(name);
    let current;
    let mut existing = false;
    let mut legacy = false;
    {
        let mut rows = tx
            .query(
                "SELECT name,tbl_name,sql FROM sqlite_master WHERE type='index' AND name IN (?,?)",
                crate::db_params![COALESCE_INDEX_NAME, LEGACY_COALESCE_INDEX_NAME],
            )
            .await?;
        let mut definition = None;
        while let Some(row) = rows.next().await? {
            let name: String = row.get(0)?;
            if row.get::<String>(1)? != "notification_outbox" {
                return Err(DatabaseError::QueryFailed(
                    "outbox index name belongs to another relation".to_owned(),
                )
                .into());
            }
            if name == LEGACY_COALESCE_INDEX_NAME {
                legacy = true;
            } else {
                existing = true;
                definition = row.get::<Option<String>>(2)?;
            }
        }
        drop(rows);
        let mut keys = Vec::new();
        let mut rows = tx
            .query(
                "PRAGMA index_xinfo('idx_notification_outbox_queued_coalesce')",
                (),
            )
            .await?;
        while let Some(row) = rows.next().await? {
            if row.get::<i64>(5)? == 1 {
                let collation: Option<String> = row.get(4)?;
                let name = if collation
                    .as_deref()
                    .is_some_and(|value| value.eq_ignore_ascii_case("BINARY"))
                {
                    row.get::<Option<String>>(2)?
                } else {
                    None
                };
                keys.push(name);
            }
        }
        let expected: Vec<Option<String>> = COALESCE_COLUMNS
            .iter()
            .map(|name| Some((*name).to_owned()))
            .collect();
        current = keys == expected
            && definition.as_deref().is_some_and(|sql| {
                let tokens = predicate_tokens(sql);
                tokens.starts_with(&["create".to_owned(), "unique".to_owned(), "index".to_owned()])
                    && tokens
                        .iter()
                        .position(|token| token == "where")
                        .is_some_and(|position| {
                            tokens[position + 1..] == predicate_tokens(COALESCE_PREDICATE)
                        })
            });
    }
    if existing && !current {
        tx.execute(
            &format!("DROP INDEX {}", qualified(COALESCE_INDEX_NAME)),
            (),
        )
        .await?;
    }
    if legacy {
        tx.execute(
            &format!("DROP INDEX {}", qualified(LEGACY_COALESCE_INDEX_NAME)),
            (),
        )
        .await?;
    }
    if !current {
        let name = qualified(COALESCE_INDEX_NAME);
        tx.execute(
            &format!(
                "CREATE UNIQUE INDEX {name} ON {} ({}) WHERE {COALESCE_PREDICATE}",
                qualified("notification_outbox"),
                COALESCE_COLUMNS.join(", ")
            ),
            (),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "schema/startup_tests.rs"]
mod startup_tests;

#[cfg(test)]
mod tests {
    use crate::db::Database;
    use crate::notification_outbox::types::STATUS_QUEUED;
    use crate::notification_outbox::{
        NotificationCandidate, NotificationCandidateInsertOutcome, WADDLE_PUSH_CONTEXT_NS,
    };
    use jid::Jid;
    use minidom::Element;
    use waddle_xmpp::xep::NS_DATA_FORMS;
    use waddle_xmpp_core::xep0359::StanzaId;

    use super::*;
    use crate::notification_outbox::candidate_persistence::record_candidate_suppressed_reason_tx;
    use crate::notification_outbox::test_support::{bare, store};

    /// Regression: a SQLite `CREATE TABLE` body that contains the
    /// substring `offline_dm` only because the longer value
    /// `offline_dm_mention` is present must be flagged stale for the
    /// reason CHECK migration.
    #[test]
    fn sqlite_reason_constraint_match_rejects_substring_only_definition() {
        let sqlite_create_sql = "CREATE TABLE notification_candidates (reason TEXT NOT NULL CHECK (reason IN ('offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all')))";
        assert!(
            !notification_candidates_reason_constraint_matches_expected(sqlite_create_sql),
            "stale reason constraint missing 'offline_dm' must NOT be treated as current",
        );
    }

    /// SQLite-shape parallel of the substring-only regression. A
    /// `CREATE TABLE` body that only quotes the longer overlapping
    /// `SuppressedReason` variants must be flagged stale.
    #[test]
    fn sqlite_suppressed_reason_constraint_match_rejects_substring_only_definition() {
        let sqlite_create_sql = "CREATE TABLE notification_candidates (suppressed_reason TEXT CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0492_on_mention_miss', 'xep0357_no_registration', 'xep0357_registration_disabled', 'provider_token_expired')))";
        assert!(
            !notification_candidates_suppressed_reason_constraint_matches_expected(sqlite_create_sql),
            "stale SQLite suppressed_reason constraint missing shorter overlapping values must NOT be treated as current",
        );
    }

    #[test]
    fn sqlite_suppressed_reason_constraint_match_rejects_partial_definition() {
        // A schema that advertises only some of the typed reasons must
        // be flagged stale so the migration rebuilds the CHECK.
        let sqlite_create_sql = "CREATE TABLE notification_candidates (suppressed_reason TEXT CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0492_never')))";
        assert!(
            !notification_candidates_suppressed_reason_constraint_matches_expected(
                sqlite_create_sql
            ),
        );
    }

    #[test]
    fn suppressed_reason_constraint_match_rejects_stale_superset_definition() {
        // #719 / Codex review: when the audit set SHRINKS, a legacy
        // CHECK that still lists a removed label (here the dropped
        // `xep0334_no_store`/`xep0334_no_permanent_store`) must be
        // flagged stale — otherwise the DB keeps accepting
        // `suppressed_reason` values the Rust enum no longer
        // understands. A subset-only matcher would wrongly accept this.
        let superset = "suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'xep0334_no_store', 'xep0334_no_permanent_store', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded')";
        assert!(
            !notification_candidates_suppressed_reason_constraint_matches_expected(superset),
            "a CHECK listing removed labels must be treated as stale so the rebuild fires"
        );
    }

    /// On a fresh store, cold-init MUST advertise the
    /// `suppressed_reason` column with the CHECK constraint that
    /// accepts the full closed-set of typed reasons. A direct INSERT
    /// using each typed db value MUST succeed; an INSERT with a
    /// nonsense value MUST be rejected by the CHECK.
    #[tokio::test]
    async fn suppressed_reason_check_constraint_accepts_every_typed_value() {
        let store = store().await;
        let recipient = bare("alice@example.com");
        let sender_jid: Jid = "bob@example.com/web".parse().expect("full sender");
        // Iterate the closed-set `ALL` array so a future enum extension
        // joins this audit automatically — no hand-maintained parallel
        // list to drift.
        for (idx, reason) in SuppressedReason::ALL.iter().enumerate() {
            let stanza_id = format!("audit-{idx}");
            let candidate = NotificationCandidate::direct_message(
                recipient.clone(),
                sender_jid.clone(),
                StanzaId::new(stanza_id.clone(), Jid::from(recipient.clone())),
                false,
            )
            .expect("candidate");
            assert_eq!(
                store
                    .insert_candidate(&candidate)
                    .await
                    .expect("insert candidate"),
                NotificationCandidateInsertOutcome::Inserted,
            );
            let mut tx = store.db.begin().await.expect("begin tx");
            record_candidate_suppressed_reason_tx(&mut tx, &candidate, *reason)
                .await
                .expect("record reason");
            tx.commit().await.expect("commit");
        }

        // A nonsense value MUST be rejected by the CHECK.
        let insert_result = store
            .execute(
                r#"
                INSERT INTO notification_candidates (
                    recipient_bare_jid, conversation_jid, sender_jid, thread_id,
                    stanza_id_by, stanza_id, class, reason, created_at_ms,
                    policy_error_count, next_attempt_at_ms, outboxed_at_ms,
                    suppressed_reason, noping, no_store, no_permanent_store
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, ?, 0, 0, 0)
                "#,
                crate::db_params![
                    "alice@example.com",
                    "bob@example.com",
                    "bob@example.com/web",
                    "",
                    "alice@example.com",
                    "bad-value",
                    "dm",
                    "offline_dm",
                    1_i64,
                    0_i64,
                    "not-a-real-reason",
                ],
            )
            .await;
        assert!(
            insert_result.is_err(),
            "CHECK constraint must reject nonsense suppressed_reason"
        );
    }

    /// #780 Codex review regression: when a NEW suppressed_reason value
    /// forces the SQLite CHECK rebuild on a pre-existing DB, the
    /// rename→create→copy MUST carry the FULL current column set —
    /// in-flight candidates must not lose `last_message_body` or
    /// `reaction` mid-migration.
    #[tokio::test]
    async fn suppressed_reason_rebuild_preserves_body_and_reaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir
            .path()
            .join("outbox-rebuild.sqlite")
            .to_str()
            .expect("utf-8 path")
            .to_string();
        let url = format!("sqlite://{path}");
        {
            // Simulate the pre-#780 schema: full column set, but a
            // 13-value CHECK missing later additions
            // (`policy_retries_exhausted`, `xep0444_reaction`) → stale.
            let db = crate::db::Database::from_config(
                "outbox-rebuild-legacy",
                &crate::db::DatabaseConfig::new(crate::db::DatabaseDriver::Sqlite, url.clone()),
            )
            .await
            .expect("legacy db");
            let conn = db.guard().await.expect("guard");
            conn.execute(
                "CREATE TABLE notification_candidates (                     recipient_bare_jid TEXT NOT NULL,                     conversation_jid TEXT NOT NULL,                     sender_jid TEXT NOT NULL,                     thread_id TEXT NOT NULL DEFAULT '',                     stanza_id_by TEXT NOT NULL,                     stanza_id TEXT NOT NULL,                     class TEXT NOT NULL CONSTRAINT notification_candidates_class_check CHECK (class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all')),                     reason TEXT NOT NULL CONSTRAINT notification_candidates_reason_check CHECK (reason IN ('offline_dm', 'offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all')),                     created_at_ms INTEGER NOT NULL,                     policy_error_count INTEGER NOT NULL DEFAULT 0,                     next_attempt_at_ms INTEGER,                     outboxed_at_ms INTEGER,                     suppressed_reason TEXT CONSTRAINT notification_candidates_suppressed_reason_check CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded', 'unread_zero_at_publish')),                     noping INTEGER NOT NULL DEFAULT 0,                     no_store INTEGER NOT NULL DEFAULT 0,                     no_permanent_store INTEGER NOT NULL DEFAULT 0,                     last_message_body TEXT,                     reaction INTEGER NOT NULL DEFAULT 0,                     PRIMARY KEY (recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class)                 )",
                (),
            )
            .await
            .expect("legacy table");
            conn.execute(
                "INSERT INTO notification_candidates (                     recipient_bare_jid, conversation_jid, sender_jid, thread_id,                     stanza_id_by, stanza_id, class, reason, created_at_ms,                     policy_error_count, suppressed_reason, noping, no_store,                     no_permanent_store, last_message_body, reaction                 ) VALUES (?, ?, ?, '', ?, ?, 'dm', 'offline_dm', 1, 0, NULL, 1, 0, 0, ?, 1)",
                crate::db_params![
                    "alice@example.com",
                    "bob@example.com",
                    "bob@example.com/web",
                    "alice@example.com",
                    "rebuild-probe",
                    "the in-flight body",
                ],
            )
            .await
            .expect("legacy row");
        }

        // Opening the store runs initialize() → the stale CHECK forces
        // the rebuild.
        let db = crate::db::Database::from_config(
            "outbox-rebuild-current",
            &crate::db::DatabaseConfig::new(crate::db::DatabaseDriver::Sqlite, url.clone()),
        )
        .await
        .expect("current db");
        let store = NotificationOutboxStore::try_new(db).await.expect("store");
        let mut rows = store
            .query(
                "SELECT last_message_body, reaction, noping FROM notification_candidates                  WHERE stanza_id = ?",
                crate::db_params!["rebuild-probe"],
            )
            .await
            .expect("query");
        let row = rows.next().await.expect("row").expect("row survives");
        assert_eq!(
            row.get::<Option<String>>(0).expect("body").as_deref(),
            Some("the in-flight body"),
            "rebuild must carry last_message_body"
        );
        assert_eq!(
            row.get::<i64>(1).expect("reaction"),
            1,
            "rebuild must carry reaction"
        );
        assert_eq!(row.get::<i64>(2).expect("noping"), 1);
    }

    /// Schema regression: cold-init MUST produce a
    /// `notification_candidates.suppressed_reason` column with the
    /// named CHECK constraint accepting every typed db value.
    #[tokio::test]
    async fn cold_init_creates_suppressed_reason_column_and_check() {
        let store = store().await;
        // Insert a row, then update suppressed_reason to every typed
        // db value in turn — all MUST succeed.
        let recipient = bare("alice@example.com");
        let sender_jid: Jid = "bob@example.com/web".parse().expect("full sender");
        let candidate = NotificationCandidate::direct_message(
            recipient.clone(),
            sender_jid,
            StanzaId::new("schema-probe", Jid::from(recipient.clone())),
            false,
        )
        .expect("candidate");
        store
            .insert_candidate(&candidate)
            .await
            .expect("insert candidate");
        for reason_db in NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_VALUES {
            store
                .execute(
                    "UPDATE notification_candidates SET suppressed_reason = ? WHERE stanza_id = ?",
                    crate::db_params![reason_db, "schema-probe"],
                )
                .await
                .expect("update suppressed_reason");
        }
        // Reset to NULL also OK (unsuppressed/delivered shape).
        store
            .execute(
                "UPDATE notification_candidates SET suppressed_reason = NULL WHERE stanza_id = ?",
                crate::db_params!["schema-probe"],
            )
            .await
            .expect("reset to NULL");
    }

    #[tokio::test]
    async fn stale_outbox_class_check_preserves_frozen_acceptance_state() {
        let db = Database::in_memory("frozen-outbox-rebuild")
            .await
            .expect("db");
        let legacy_sql = notification_outbox_table_sql("INTEGER", false)
            .replace(NOTIFICATION_OUTBOX_CLASS_CHECK_SQL, "class IN ('dm')");
        db.guard()
            .await
            .expect("guard")
            .execute(&legacy_sql, ())
            .await
            .expect("legacy table");
        let payload = Element::builder("notification", waddle_xmpp::xep::xep0357::NS_PUSH).build();
        let options = Element::builder("x", NS_DATA_FORMS).build();
        for possible in [0_i64, 1] {
            db.guard().await.expect("guard").execute(
                "INSERT INTO notification_outbox (job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, thread_id, class, message_count, context_xml, summary_sender_jid, summary_body, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist, status, created_at_ms, updated_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, 1, 1)",
                crate::db_params![uuid::Uuid::new_v4().to_string(), "alice@example.com", "push.example.com", "web-node", "bob@example.com", "bob@example.com/phone", "[\"bob@example.com/phone\"]", possible.to_string(), "dm", String::from(&payload), "bob@example.com/phone", "frozen body", String::from(&payload), String::from(&options), possible, STATUS_QUEUED],
            ).await.expect("legacy frozen job");
        }
        let store = NotificationOutboxStore::try_new(db)
            .await
            .expect("CHECK rebuild");
        for _ in 0..2 {
            let mut rows = store.query("SELECT summary_sender_jid, summary_body, approved_payload_xml, approved_publish_options_xml, queue_acceptance_may_exist FROM notification_outbox ORDER BY thread_id", ()).await.expect("frozen state");
            for possible in [0_i64, 1] {
                let row = rows.next().await.expect("row").expect("frozen job");
                assert_eq!(
                    row.get::<String>(0).expect("summary sender"),
                    "bob@example.com/phone"
                );
                assert_eq!(row.get::<String>(1).expect("summary body"), "frozen body");
                assert_eq!(
                    row.get::<String>(2).expect("payload"),
                    String::from(&payload)
                );
                assert_eq!(
                    row.get::<String>(3).expect("options"),
                    String::from(&options)
                );
                assert_eq!(row.get::<i64>(4).expect("acceptance marker"), possible);
            }
            drop(rows);
            store.initialize().await.expect("repeat initialization");
        }
    }

    #[tokio::test]
    async fn legacy_outbox_rows_without_frozen_xml_keep_uncertain_custody() {
        let db = Database::in_memory("unclassified-outbox-acceptance")
            .await
            .expect("db");
        let legacy_sql = notification_outbox_table_sql("INTEGER", false)
            .replace("            queue_acceptance_may_exist INTEGER NOT NULL DEFAULT 1 CHECK (queue_acceptance_may_exist IN (0, 1)),\n", "");
        db.guard()
            .await
            .expect("guard")
            .execute(&legacy_sql, ())
            .await
            .expect("legacy table");
        let context = Element::builder("context", WADDLE_PUSH_CONTEXT_NS).build();
        db.guard().await.expect("guard").execute(
            "INSERT INTO notification_outbox (job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, class, message_count, context_xml, status, created_at_ms, updated_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, 1, 1)",
            crate::db_params![uuid::Uuid::new_v4().to_string(), "alice@example.com", "push.example.com", "web-node", "bob@example.com", "bob@example.com/phone", "[\"bob@example.com/phone\"]", "dm", String::from(&context), STATUS_QUEUED],
        ).await.expect("unclassified legacy job");
        let store = NotificationOutboxStore::try_new(db).await.expect("upgrade");
        let jobs = store.pending_outbox_jobs().await.expect("legacy jobs");
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].approved_payload.is_none());
        assert!(
            jobs[0].queue_acceptance_may_exist,
            "historical unfrozen XML does not prove a queue on another database never accepted"
        );
        store.initialize().await.expect("repeat startup");
        assert!(
            store.pending_outbox_jobs().await.expect("legacy jobs")[0].queue_acceptance_may_exist
        );
    }
}

fn copy_notification_candidates_sql(old_table: &str) -> String {
    let columns = "recipient_bare_jid, conversation_jid, sender_jid, thread_id, \
        stanza_id_by, stanza_id, class, reason, created_at_ms, policy_error_count, \
        next_attempt_at_ms, outboxed_at_ms, suppressed_reason, noping, no_store, \
        no_permanent_store, last_message_body, reaction, delivery_id, \
        quarantined_at_ms, quarantined_suppressed_reason, call_sid, call_video";
    format!("INSERT INTO notification_candidates ({columns}) SELECT {columns} FROM {old_table}")
}

fn notification_candidates_class_constraint_matches_expected(definition: &str) -> bool {
    let normalized = definition.to_ascii_lowercase();
    normalized.contains("class")
        && NOTIFICATION_CANDIDATES_CLASS_VALUES
            .iter()
            .all(|class| constraint_definition_quotes_value(&normalized, class))
}

fn notification_candidates_reason_constraint_matches_expected(definition: &str) -> bool {
    let normalized = definition.to_ascii_lowercase();
    normalized.contains("reason")
        && NOTIFICATION_CANDIDATES_REASON_VALUES
            .iter()
            .all(|reason| constraint_definition_quotes_value(&normalized, reason))
}

fn notification_candidates_suppressed_reason_constraint_matches_expected(definition: &str) -> bool {
    let normalized = definition.to_ascii_lowercase();
    if !normalized.contains("suppressed_reason") {
        return false;
    }
    let all_present = NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_VALUES
        .iter()
        .all(|reason| constraint_definition_quotes_value(&normalized, reason));
    // Reject a stale *superset* constraint. The audit set can SHRINK
    // (e.g. the removed `xep0334_no_store`/`xep0334_no_permanent_store`
    // variants), and a subset-only check would treat an old definition
    // that still lists a dropped label as up-to-date — leaving the DB
    // willing to store `suppressed_reason` values the Rust enum no
    // longer understands. The only single-quoted tokens in the CHECK
    // are the reason values (SQLite `'v'` and Postgres `'v'::...`), so
    // an exact token count pins the constraint to exactly the current
    // set and forces a rebuild when it diverges in either direction.
    let quoted_value_count = normalized.matches('\'').count() / 2;

    all_present && quoted_value_count == NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_VALUES.len()
}

fn notification_candidates_table_sql(i64_type: &str, if_not_exists: bool) -> String {
    let if_not_exists = if if_not_exists { "IF NOT EXISTS " } else { "" };
    format!(
        r#"
        CREATE TABLE {if_not_exists}notification_candidates (
            recipient_bare_jid TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            stanza_id_by TEXT NOT NULL,
            stanza_id TEXT NOT NULL,
            class TEXT NOT NULL CONSTRAINT {NOTIFICATION_CANDIDATES_CLASS_CHECK_NAME} CHECK ({NOTIFICATION_CANDIDATES_CLASS_CHECK_SQL}),
            reason TEXT NOT NULL CONSTRAINT {NOTIFICATION_CANDIDATES_REASON_CHECK_NAME} CHECK ({NOTIFICATION_CANDIDATES_REASON_CHECK_SQL}),
            created_at_ms {i64_type} NOT NULL,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            next_attempt_at_ms {i64_type},
            outboxed_at_ms {i64_type},
            suppressed_reason TEXT CONSTRAINT {NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_CHECK_NAME} CHECK ({NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_CHECK_SQL}),
            noping INTEGER NOT NULL DEFAULT 0,
            no_store INTEGER NOT NULL DEFAULT 0,
            no_permanent_store INTEGER NOT NULL DEFAULT 0,
            last_message_body TEXT,
            reaction INTEGER NOT NULL DEFAULT 0,
            delivery_id TEXT,
            quarantined_at_ms {i64_type},
            quarantined_suppressed_reason TEXT,
            call_sid TEXT,
            call_video INTEGER,
            PRIMARY KEY (recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class)
        )
        "#
    )
}

fn notification_outbox_class_constraint_matches_expected(definition: &str) -> bool {
    let normalized = definition.to_ascii_lowercase();
    normalized.contains("class")
        && NOTIFICATION_OUTBOX_CLASS_VALUES
            .iter()
            .all(|class| constraint_definition_quotes_value(&normalized, class))
}

fn notification_outbox_table_sql(i64_type: &str, if_not_exists: bool) -> String {
    let if_not_exists = if if_not_exists { "IF NOT EXISTS " } else { "" };
    format!(
        r#"
        CREATE TABLE {if_not_exists}notification_outbox (
            job_id TEXT PRIMARY KEY,
            recipient_bare_jid TEXT NOT NULL,
            push_service_jid TEXT NOT NULL,
            node TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            sender_jids TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            class TEXT NOT NULL CONSTRAINT {NOTIFICATION_OUTBOX_CLASS_CHECK_NAME} CHECK ({NOTIFICATION_OUTBOX_CLASS_CHECK_SQL}),
            message_count INTEGER NOT NULL,
            context_xml TEXT NOT NULL,
            -- #719 rich XEP-0357 §5.4 summary fields. Both nullable and
            -- written together: `summary_sender_jid` is the
            -- `last-message-sender` (present iff the recipient opted in),
            -- `summary_body` the (hint-stripped) `last-message-body`.
            -- Stored explicitly rather than inferred from the routing
            -- `sender_jid`, so `RichSummary` round-trips 1:1.
            summary_sender_jid TEXT,
            summary_body TEXT,
            approved_payload_xml TEXT,
            approved_publish_options_xml TEXT,
            queue_acceptance_may_exist INTEGER NOT NULL DEFAULT 1 CHECK (queue_acceptance_may_exist IN (0, 1)),
            status TEXT NOT NULL CHECK (status IN ('queued', 'in-progress', 'published', 'failed')),
            attempt_count INTEGER NOT NULL DEFAULT 0,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            next_attempt_at_ms {i64_type},
            claimed_at_ms {i64_type},
            claim_token TEXT,
            created_at_ms {i64_type} NOT NULL,
            updated_at_ms {i64_type} NOT NULL,
            published_at_ms {i64_type}
        )
        "#
    )
}

pub(super) const COALESCE_COLUMNS: [&str; 6] = [
    "recipient_bare_jid",
    "push_service_jid",
    "node",
    "conversation_jid",
    "thread_id",
    "class",
];

pub(super) const COALESCE_INDEX_NAME: &str = "idx_notification_outbox_queued_coalesce";

pub(super) const COALESCE_PREDICATE: &str =
    "status = 'queued' AND approved_payload_xml IS NULL AND queue_acceptance_may_exist = 0";

const LEGACY_COALESCE_INDEX_NAME: &str = "idx_notification_outbox_active_coalesce";

pub(super) const NOTIFICATION_CANDIDATES_INDEXES: [&str; 5] = [
    "idx_notification_candidates_recipient_created",
    "idx_notification_candidates_identity",
    "idx_notification_candidates_missed_call",
    "idx_notification_candidates_pending_worker",
    "idx_notification_candidates_outboxed_prune",
];

pub(super) const NOTIFICATION_OUTBOX_INDEXES: [&str; 4] = [
    "idx_notification_outbox_queued_coalesce",
    "idx_notification_outbox_conversation_status",
    "idx_notification_outbox_status_next_attempt",
    "idx_notification_outbox_retention_prune",
];

pub(super) const NOTIFICATION_CANDIDATES_CLASS_CHECK_NAME: &str =
    "notification_candidates_class_check";

pub(super) const NOTIFICATION_CANDIDATES_CLASS_CHECK_SQL: &str = "class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')";

pub(super) const NOTIFICATION_CANDIDATES_CLASS_VALUES: [&str; 8] = [
    "dm",
    "dm_mention",
    "personal_mention",
    "channel_mention",
    "active_channel_mention",
    "notify_all",
    "call",
    "missed_call",
];

pub(super) const NOTIFICATION_CANDIDATES_REASON_CHECK_NAME: &str =
    "notification_candidates_reason_check";

pub(super) const NOTIFICATION_CANDIDATES_REASON_CHECK_SQL: &str = "reason IN ('offline_dm', 'offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all', 'offline_call', 'call_retracted', 'call_unanswered')";

pub(super) const NOTIFICATION_CANDIDATES_REASON_VALUES: [&str; 9] = [
    "offline_dm",
    "offline_dm_mention",
    "groupchat_personal_mention",
    "groupchat_channel_mention",
    "groupchat_active_channel_mention",
    "groupchat_notify_all",
    "offline_call",
    "call_retracted",
    "call_unanswered",
];

pub(super) const NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_CHECK_NAME: &str =
    "notification_candidates_suppressed_reason_check";

const NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_CHECK_SQL: &str = "suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded', 'unread_zero_at_publish', 'policy_retries_exhausted', 'xep0444_reaction')";

pub(super) const NOTIFICATION_CANDIDATES_SUPPRESSED_REASON_VALUES: [&str; 15] = [
    "xep0357_self",
    "xep0357_no_registration",
    "xep0357_registration_disabled",
    "xep0492_never",
    "xep0492_on_mention_miss",
    "xep0191_blocked",
    "xep0513_noping",
    "xep0513_active_miss",
    "waddle_dnd",
    "provider_rejected",
    "provider_token_expired",
    "xep0357_push_service_degraded",
    "unread_zero_at_publish",
    "policy_retries_exhausted",
    "xep0444_reaction",
];

pub(super) const NOTIFICATION_OUTBOX_CLASS_CHECK_NAME: &str = "notification_outbox_class_check";

const NOTIFICATION_OUTBOX_CLASS_CHECK_SQL: &str = "class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')";

const NOTIFICATION_OUTBOX_CLASS_VALUES: [&str; 8] = [
    "dm",
    "dm_mention",
    "personal_mention",
    "channel_mention",
    "active_channel_mention",
    "notify_all",
    "call",
    "missed_call",
];

/// Returns `true` iff `definition` quotes `value` as a SQL string literal,
/// e.g. `'value'`.
///
/// Postgres' `pg_get_constraintdef` and SQLite's `sqlite_master.sql` both
/// render IN-list literals with single quotes around each enum value
/// (Postgres adds a `::character varying` cast but the leading `'value'`
/// token is the same). Matching against the quoted form prevents false
/// positives where one enum value is a substring of another — e.g.
/// `'dm_mention'` contains the substring `dm`, but the bare token `'dm'`
/// is absent from a CHECK list that only allows `dm_mention`.
fn constraint_definition_quotes_value(definition: &str, value: &str) -> bool {
    let mut needle = String::with_capacity(value.len() + 2);
    needle.push('\'');
    needle.push_str(value);
    needle.push('\'');
    definition.contains(&needle)
}
