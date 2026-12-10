//! The account binding store over the server database.

use async_trait::async_trait;
use chrono::Utc;
use jid::{BareJid, FullJid};
use waddle_xmpp::ownership::account_coordinator::Presentation;
use waddle_xmpp::ownership::account_resource_transition::{
    AccountResourceExecution, AccountResourceOperation, AccountResourceOperationOutcome,
    AccountResourceRevision, ACCOUNT_RESOURCE_OPERATION_CAPACITY,
};
use waddle_xmpp::ownership::joint_identity::SmBinding;
use waddle_xmpp::ownership::{BindingRef, SmSessionKey, UserClaimIdentity};

use super::decision::{
    check_account, decide, decide_presentation, operation_key, Decision, MutationKind,
    OperationFingerprint, RecordedOperation,
};
use super::error::AccountBindingStoreError;
use super::row::{self, StoredResource};
use super::schema::bootstrap_schema_owner;
use super::store::{AccountBindingStore, PresentationMark, StoredExecution};
use crate::db::{write_settled, Database, Settle, WriteTransaction};

/// `sm_durable_sessions.state` of a session that has ended and cannot
/// resume; every other state can.
const SESSION_STATE_TERMINAL: i64 = 4;

/// Account resource rows in SQLite (single node) or PostgreSQL.
///
/// The store holds no resource state in memory.
#[derive(Clone)]
pub struct DatabaseAccountBindingStore {
    db: Database,
}

impl DatabaseAccountBindingStore {
    /// Open the store. On the attested runtime pool the owner-prepared
    /// relations and the runtime role's exact privileges are verified in one
    /// read-only snapshot and nothing is created. On SQLite, or PostgreSQL
    /// without a restricted runtime role, the relations are created if
    /// absent.
    pub async fn open(db: Database) -> Result<Self, AccountBindingStoreError> {
        {
            bootstrap_schema_owner(&db).await?;
        }
        Ok(Self { db })
    }

    /// The store over a tenant database provisioned from the consolidated
    /// baseline schema, which already holds its relations (ADR-0022).
    pub fn from_baseline_database(db: Database) -> Result<Self, AccountBindingStoreError> {
        if !db.schema_is_baseline() {
            return Err(AccountBindingStoreError::BaselineSchemaRequired);
        }
        Ok(Self { db })
    }
}

/// Row lock suffix: PostgreSQL locks the selected row; SQLite's immediate
/// transaction already excludes every other writer.
fn for_update() -> &'static str {
    ""
}

fn session_reference(stored: &StoredResource) -> Option<SmBinding> {
    stored
        .image
        .binding
        .as_ref()
        .and_then(|binding| binding.snapshot.stream_management_ref)
}

/// Require the durable session row a new reference names, bound at the
/// generation the reference names. The row is read in the write's
/// transaction; the foreign key keeps it from being deleted afterwards.
fn check_session(
    tx: &mut WriteTransaction<'_, '_>,
    reference: SmBinding,
) -> Result<(), AccountBindingStoreError> {
    let Some(found) = tx.query_one(
        "SELECT generation FROM sm_durable_sessions WHERE session_id = ?",
        crate::db_params![reference.session.as_uuid().to_string()],
    )?
    else {
        return Err(AccountBindingStoreError::SessionUnknown);
    };
    let generation = row::unsigned(found.get(0)?, "session generation")?;
    if generation == reference.generation.value() {
        Ok(())
    } else {
        Err(AccountBindingStoreError::SessionGenerationMismatch)
    }
}

fn load_resource_sql(lock: bool) -> String {
    let suffix = if lock { for_update() } else { "" };
    format!(
        "SELECT {} FROM account_resource_bindings WHERE full_jid = ?{suffix}",
        row::SELECTED
    )
}

fn load_resource(
    tx: &mut WriteTransaction<'_, '_>,
    full_jid: &FullJid,
) -> Result<Option<(StoredResource, u64)>, AccountBindingStoreError> {
    tx.query_one(
        &load_resource_sql(true),
        crate::db_params![full_jid.to_string()],
    )?
    .as_ref()
    .map(row::decode)
    .transpose()
}

fn load_operation(
    tx: &mut WriteTransaction<'_, '_>,
    operation: &AccountResourceOperation,
) -> Result<Option<RecordedOperation>, AccountBindingStoreError> {
    let Some(found) = tx.query_one(
        "SELECT full_jid, kind, binding_ref, expected_revision, committed_revision \
         FROM account_resource_operations WHERE operation_id = ?",
        crate::db_params![operation_key(operation).to_string()],
    )?
    else {
        return Ok(None);
    };
    let corrupt = |field| AccountBindingStoreError::CorruptRow { field };
    Ok(Some(RecordedOperation {
        fingerprint: OperationFingerprint {
            full_jid: found
                .get::<String>(0)?
                .parse()
                .map_err(|_| corrupt("operation full_jid"))?,
            kind: MutationKind::from_storage(found.get(1)?)?,
            binding_ref: row::from_json(&found.get::<String>(2)?, "operation binding_ref")?,
            expected_revision: AccountResourceRevision::new(row::unsigned(
                found.get(3)?,
                "expected_revision",
            )?),
        },
        committed_revision: AccountResourceRevision::new(row::unsigned(
            found.get(4)?,
            "committed_revision",
        )?),
    }))
}

fn write_resource(
    tx: &mut WriteTransaction<'_, '_>,
    stored: &StoredResource,
    operation_seq: u64,
    exists: bool,
) -> Result<(), AccountBindingStoreError> {
    let params = row::write_params(stored, operation_seq, Utc::now().timestamp_millis())?;
    let sql = if exists {
        row::update_sql()
    } else {
        row::insert_sql()
    };
    tx.execute(&sql, params)?;
    Ok(())
}

#[async_trait]
impl AccountBindingStore for DatabaseAccountBindingStore {
    async fn execute(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        operation: &AccountResourceOperation,
    ) -> Result<StoredExecution, AccountBindingStoreError> {
        check_account(authority, full_jid)?;
        let fingerprint = OperationFingerprint::of(full_jid, operation);
        let (full_jid, operation) = (full_jid.clone(), operation.clone());
        write_settled(&self.db, move |tx| {
            if let Some(recorded) = load_operation(tx, &operation)? {
                return Ok(Settle::Rollback(StoredExecution {
                    execution: recorded.replay(&fingerprint)?,
                    stored: None,
                }));
            }
            let existing = load_resource(tx, &full_jid)?;
            let exists = existing.is_some();
            let previous_seq = existing.as_ref().map_or(0, |(_, seq)| *seq);
            let previous_session = existing
                .as_ref()
                .and_then(|(stored, _)| session_reference(stored));
            let decision = decide(existing.map(|(stored, _)| stored), &full_jid, &operation)?;
            let (revision, stored) = match decision {
                Decision::Rejected(error) => {
                    return Ok(Settle::Rollback(StoredExecution {
                        execution: AccountResourceExecution::Applied(
                            AccountResourceOperationOutcome::Rejected(error),
                        ),
                        stored: None,
                    }));
                }
                Decision::Committed { revision, stored } => (revision, stored),
            };
            if let Some(reference) =
                session_reference(&stored).filter(|reference| Some(*reference) != previous_session)
            {
                check_session(tx, reference)?;
            }
            let operation_seq = previous_seq
                .checked_add(1)
                .ok_or(AccountBindingStoreError::CounterOutOfRange)?;
            write_resource(tx, &stored, operation_seq, exists)?;
            tx.execute(
                "INSERT INTO account_resource_operations \
                 (operation_id, full_jid, kind, binding_ref, expected_revision, \
                  committed_revision, operation_seq, recorded_at_ms) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                crate::db_params![
                    operation_key(&operation).to_string(),
                    full_jid.to_string(),
                    fingerprint.kind.to_storage(),
                    row::to_json(&fingerprint.binding_ref, "operation binding_ref")?,
                    row::signed(fingerprint.expected_revision.value())?,
                    row::signed(revision.value())?,
                    row::signed(operation_seq)?,
                    Utc::now().timestamp_millis(),
                ],
            )?;
            // Keep as many recorded operations per resource as the slot's own
            // journal holds.
            let capacity = ACCOUNT_RESOURCE_OPERATION_CAPACITY as u64;
            if operation_seq > capacity {
                tx.execute(
                    "DELETE FROM account_resource_operations \
                     WHERE full_jid = ? AND operation_seq <= ?",
                    crate::db_params![full_jid.to_string(), row::signed(operation_seq - capacity)?],
                )?;
            }
            Ok(Settle::Commit(StoredExecution {
                execution: AccountResourceExecution::Applied(
                    AccountResourceOperationOutcome::Committed { revision },
                ),
                stored: Some(*stored),
            }))
        })
        .await
    }

    async fn mark_presented(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        binding_ref: &BindingRef,
        presentation: Presentation,
    ) -> Result<PresentationMark, AccountBindingStoreError> {
        check_account(authority, full_jid)?;
        let (full_jid, binding_ref) = (full_jid.clone(), binding_ref.clone());
        write_settled(&self.db, move |tx| {
            let existing = load_resource(tx, &full_jid)?;
            let operation_seq = existing.as_ref().map_or(0, |(_, seq)| *seq);
            let (mark, write) = decide_presentation(
                existing.map(|(stored, _)| stored),
                &binding_ref,
                presentation,
            );
            Ok(match write {
                Some(stored) => {
                    write_resource(tx, &stored, operation_seq, true)?;
                    Settle::Commit(mark)
                }
                None => Settle::Rollback(mark),
            })
        })
        .await
    }

    async fn forget(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        expected_revision: AccountResourceRevision,
    ) -> Result<bool, AccountBindingStoreError> {
        check_account(authority, full_jid)?;
        let full_jid = full_jid.clone();
        write_settled(&self.db, move |tx| {
            let free = load_resource(tx, &full_jid)?.is_some_and(|(stored, _)| {
                stored.image.binding.is_none() && stored.image.revision == expected_revision
            });
            if !free {
                return Ok(Settle::Rollback(false));
            }
            tx.execute(
                "DELETE FROM account_resource_operations WHERE full_jid = ?",
                crate::db_params![full_jid.to_string()],
            )?;
            tx.execute(
                "DELETE FROM account_resource_bindings WHERE full_jid = ?",
                crate::db_params![full_jid.to_string()],
            )?;
            Ok(Settle::Commit(true))
        })
        .await
    }

    async fn load(
        &self,
        full_jid: &FullJid,
    ) -> Result<Option<StoredResource>, AccountBindingStoreError> {
        let conn = self.db.guard().await?;
        let mut rows = conn
            .query(
                &load_resource_sql(false),
                crate::db_params![full_jid.to_string()],
            )
            .await?;
        let stored = rows.next().await?.as_ref().map(row::decode).transpose()?;
        Ok(stored.map(|(stored, _)| stored))
    }

    async fn resources_for_session(
        &self,
        account: &BareJid,
        session: SmSessionKey,
    ) -> Result<Vec<FullJid>, AccountBindingStoreError> {
        let mut tx = self.db.begin_read().await?;
        let mut resources = Vec::new();
        {
            let mut rows = tx
                .query(
                    "SELECT full_jid FROM account_resource_bindings \
                     WHERE sm_session_id = ? AND bare_jid = ? ORDER BY full_jid",
                    crate::db_params![session.as_uuid().to_string(), account.to_string()],
                )
                .await?;
            while let Some(found) = rows.next().await? {
                resources.push(
                    found
                        .get::<String>(0)?
                        .parse()
                        .map_err(|_| AccountBindingStoreError::CorruptRow { field: "full_jid" })?,
                );
            }
        }
        tx.rollback().await?;
        Ok(resources)
    }

    async fn session_resumable(
        &self,
        account: &BareJid,
        session: SmSessionKey,
    ) -> Result<bool, AccountBindingStoreError> {
        let mut tx = self.db.begin_read().await?;
        let resumable = {
            let mut rows = tx
                .query(
                    "SELECT state FROM sm_durable_sessions WHERE session_id = ? AND bare_jid = ?",
                    crate::db_params![session.as_uuid().to_string(), account.to_string()],
                )
                .await?;
            match rows.next().await? {
                Some(found) => found.get::<i64>(0)? != SESSION_STATE_TERMINAL,
                None => false,
            }
        };
        tx.rollback().await?;
        Ok(resumable)
    }

    async fn bound_accounts(
        &self,
        after: Option<&BareJid>,
        limit: u32,
    ) -> Result<Vec<BareJid>, AccountBindingStoreError> {
        let mut tx = self.db.begin_read().await?;
        let mut accounts = Vec::new();
        {
            let mut rows = tx
                .query(
                    "SELECT DISTINCT bare_jid FROM account_resource_bindings \
                     WHERE binding_ref IS NOT NULL AND bare_jid > ? \
                     ORDER BY bare_jid LIMIT ?",
                    crate::db_params![
                        after.map(ToString::to_string).unwrap_or_default(),
                        i64::from(limit)
                    ],
                )
                .await?;
            while let Some(found) = rows.next().await? {
                accounts.push(
                    found
                        .get::<String>(0)?
                        .parse()
                        .map_err(|_| AccountBindingStoreError::CorruptRow { field: "bare_jid" })?,
                );
            }
        }
        tx.rollback().await?;
        Ok(accounts)
    }

    async fn load_account(
        &self,
        account: &BareJid,
    ) -> Result<Vec<StoredResource>, AccountBindingStoreError> {
        let mut tx = self.db.begin_read().await?;
        let mut resources = Vec::new();
        {
            let mut rows = tx
                .query(
                    &format!(
                        "SELECT {} FROM account_resource_bindings \
                         WHERE bare_jid = ? ORDER BY full_jid",
                        row::SELECTED
                    ),
                    crate::db_params![account.to_string()],
                )
                .await?;
            while let Some(found) = rows.next().await? {
                resources.push(row::decode(&found)?.0);
            }
        }
        tx.rollback().await?;
        Ok(resources)
    }
}
