//! The stored authority record and its row codec.

use std::time::Duration;

use chrono::{DateTime, Utc};
use jid::FullJid;
use uuid::Uuid;
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, PrincipalAuthEpoch,
};
use waddle_xmpp::ownership::{BindingRef, SessionGeneration, SmSessionKey};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::durable::{
    DurableSmState, OutboundWindow, OwnerFence, SmOperationId, SmOrdinal, SmResumeTokenDigest,
    TerminalReason,
};
use waddle_xmpp::stream_management::persistence::SmClaimFence;
use waddle_xmpp_core::OccupancySessionGeneration;

use super::error::DurableSmError;
use waddle_db::{Database, Row, Rows, Transaction, Value, WriteTransaction};

pub(super) const COLUMNS: &str = "session_id, full_jid, state, terminal_reason, generation, \
    binding, bare_jid, auth_context_id, auth_context_version, principal_auth_epoch, \
    owner_node_id, owner_node_epoch, claim_epoch, inbound_handled, outbound_acked, \
    outbound_exposure_ceiling, outbound_appended, outbound_unacked_bytes, max_resume_secs, \
    detached_at_ms, enable_operation, last_operation, occupancy_session";

/// The claim a generation was committed under on a clustered node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedClaim {
    pub node_id: String,
    pub node_epoch: String,
    pub claim_epoch: i64,
}

/// One `sm_durable_sessions` row as typed values.
///
/// A record is evidence read from storage. Holding or constructing one
/// authorizes nothing: every store operation reloads the row under its lock
/// and compares the caller's fence there. It holds no resume token; the row
/// stores only the token's digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableSessionRecord {
    pub session: SmSessionKey,
    pub full_jid: FullJid,
    pub state: DurableSmState,
    pub generation: SessionGeneration,
    /// The bind or resume attempt that owns `generation`.
    pub binding: BindingRef,
    pub principal: AuthenticatedPrincipalRef,
    pub claim: Option<RecordedClaim>,
    /// Handled count of client stanzas, as last reported by the owner.
    pub inbound_handled: u64,
    pub window: OutboundWindow,
    /// Payload bytes of the retained frames.
    pub unacked_bytes: u64,
    pub max_resume: Duration,
    /// When the session first lost its transport, if it has.
    pub detached_at: Option<DateTime<Utc>>,
    pub enable_operation: SmOperationId,
    pub last_operation: SmOperationId,
    /// The occupancy generation the resource was bound under. A connection
    /// that resumes the session publishes its endpoint under this value.
    /// Absent for a session enabled before the generation was recorded.
    pub occupancy_session: Option<OccupancySessionGeneration>,
}

impl RecordedClaim {
    pub(super) fn from_fence(claim: &SmClaimFence) -> Self {
        Self {
            node_id: claim.owner().node_id.clone(),
            node_epoch: claim.owner().node_epoch.clone(),
            claim_epoch: claim.epoch().0,
        }
    }
}

impl DurableSessionRecord {
    /// The owner fence the stored generation requires.
    pub fn fence(&self) -> OwnerFence {
        OwnerFence {
            session: self.session,
            generation: self.generation,
            binding: self.binding.clone(),
        }
    }
}

fn decode_state(state: i64, reason: Option<i64>) -> Result<DurableSmState, DurableSmError> {
    Ok(match (state, reason) {
        (1, None) => DurableSmState::Live,
        (2, None) => DurableSmState::Detached,
        (3, None) => DurableSmState::TransferHydrating,
        (4, Some(1)) => DurableSmState::Terminal(TerminalReason::EnableAbandoned),
        (4, Some(2)) => DurableSmState::Terminal(TerminalReason::Expired),
        (4, Some(3)) => DurableSmState::Terminal(TerminalReason::Replaced),
        (4, Some(4)) => DurableSmState::Terminal(TerminalReason::Closed),
        _ => return Err(DurableSmError::CorruptRecord { field: "state" }),
    })
}

fn corrupt(field: &'static str) -> DurableSmError {
    DurableSmError::CorruptRecord { field }
}

fn unsigned(value: i64, field: &'static str) -> Result<u64, DurableSmError> {
    u64::try_from(value).map_err(|_| corrupt(field))
}

fn ordinal(value: i64, field: &'static str) -> Result<SmOrdinal, DurableSmError> {
    SmOrdinal::new(unsigned(value, field)?).ok_or(corrupt(field))
}

fn uuid(value: &str, field: &'static str) -> Result<Uuid, DurableSmError> {
    Uuid::parse_str(value).map_err(|_| corrupt(field))
}

pub(super) fn decode(row: &Row) -> Result<DurableSessionRecord, DurableSmError> {
    let session = SmSessionKey::from_uuid(uuid(&row.get::<String>(0)?, "session_id")?);
    let full_jid = row
        .get::<String>(1)?
        .parse::<FullJid>()
        .map_err(|_| corrupt("full_jid"))?;
    let state = decode_state(row.get(2)?, row.get(3)?)?;
    let generation = SessionGeneration::new(unsigned(row.get(4)?, "generation")?)
        .ok_or(corrupt("generation"))?;
    let binding = serde_json::from_str::<BindingRef>(&row.get::<String>(5)?)
        .map_err(|_| corrupt("binding"))?;
    let principal = AuthenticatedPrincipalRef::new(
        row.get::<String>(6)?
            .parse()
            .map_err(|_| corrupt("bare_jid"))?,
        AuthContextId::new(uuid(&row.get::<String>(7)?, "auth_context_id")?),
        AuthContextVersion::new(unsigned(row.get(8)?, "auth_context_version")?),
        PrincipalAuthEpoch::new(unsigned(row.get(9)?, "principal_auth_epoch")?),
    );
    let claim = match (
        row.get::<Option<String>>(10)?,
        row.get::<Option<String>>(11)?,
        row.get::<Option<i64>>(12)?,
    ) {
        (None, None, None) => None,
        (Some(node_id), Some(node_epoch), Some(claim_epoch)) => Some(RecordedClaim {
            node_id,
            node_epoch,
            claim_epoch,
        }),
        _ => return Err(corrupt("claim")),
    };
    let window = OutboundWindow::new(
        ordinal(row.get(14)?, "outbound_acked")?,
        ordinal(row.get(15)?, "outbound_exposure_ceiling")?,
        ordinal(row.get(16)?, "outbound_appended")?,
    )
    .map_err(|_| corrupt("outbound window"))?;
    let detached_at = row
        .get::<Option<i64>>(19)?
        .map(|millis| {
            DateTime::<Utc>::from_timestamp_millis(millis).ok_or(corrupt("detached_at_ms"))
        })
        .transpose()?;
    Ok(DurableSessionRecord {
        session,
        full_jid,
        state,
        generation,
        binding,
        principal,
        claim,
        inbound_handled: unsigned(row.get(13)?, "inbound_handled")?,
        window,
        unacked_bytes: unsigned(row.get(17)?, "outbound_unacked_bytes")?,
        max_resume: Duration::from_secs(unsigned(row.get(18)?, "max_resume_secs")?),
        detached_at,
        enable_operation: SmOperationId::from_uuid(uuid(
            &row.get::<String>(20)?,
            "enable_operation",
        )?),
        last_operation: SmOperationId::from_uuid(uuid(&row.get::<String>(21)?, "last_operation")?),
        occupancy_session: row
            .get::<Option<String>>(22)?
            .map(|value| {
                uuid(&value, "occupancy_session").map(OccupancySessionGeneration::from_uuid)
            })
            .transpose()?,
    })
}

fn first_record(mut rows: Rows) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    rows.next_row().as_ref().map(decode).transpose()
}

fn load_sql() -> String {
    format!("SELECT {COLUMNS} FROM sm_durable_sessions WHERE session_id = ?")
}

/// Load a session without locking it: one autocommit read.
pub(super) async fn load(
    db: &Database,
    session: SmSessionKey,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    let rows = db
        .guard()
        .await?
        .query(
            &load_sql(),
            waddle_db::db_params![session.as_uuid().to_string()],
        )
        .await?;
    first_record(rows)
}

/// [`load`] inside a read snapshot that a caller holds for several reads.
pub(super) async fn load_in_read(
    tx: &mut Transaction<'_>,
    session: SmSessionKey,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    let rows = tx
        .query(
            &load_sql(),
            waddle_db::db_params![session.as_uuid().to_string()],
        )
        .await?;
    first_record(rows)
}

/// Load a session inside a writer command. SQLite's immediate transaction
/// already excludes every other writer, so no row lock is taken.
pub(super) fn load_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    session: SmSessionKey,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    let rows = tx.query(
        &load_sql(),
        waddle_db::db_params![session.as_uuid().to_string()],
    )?;
    first_record(rows)
}

/// The `stream_id` under which a session's `sm_sessions` and `sm_unacked`
/// rows are stored, and the id of its `sm_session` claim.
pub(super) fn stream_id(session: SmSessionKey) -> SmSessionId {
    SmSessionId::new(session.as_uuid().to_string())
}

fn digest_column(digest: &SmResumeTokenDigest) -> String {
    hex::encode(digest.as_bytes())
}

fn state_columns(state: DurableSmState) -> Result<(i64, Option<i64>), DurableSmError> {
    Ok(match state {
        // `Enabling` precedes the commit that inserts the row.
        DurableSmState::Enabling => return Err(corrupt("state")),
        DurableSmState::Live => (1, None),
        DurableSmState::Detached => (2, None),
        DurableSmState::TransferHydrating => (3, None),
        DurableSmState::Terminal(reason) => (
            4,
            Some(match reason {
                TerminalReason::EnableAbandoned => 1,
                TerminalReason::Expired => 2,
                TerminalReason::Replaced => 3,
                TerminalReason::Closed => 4,
            }),
        ),
    })
}

fn signed(value: u64, field: &'static str) -> Result<i64, DurableSmError> {
    i64::try_from(value).map_err(|_| corrupt(field))
}

/// The mutable columns of a record, in the order `insert` and `update` bind
/// them.
fn mutable_params(
    stored: &DurableSessionRecord,
    now: DateTime<Utc>,
) -> Result<Vec<Value>, DurableSmError> {
    let (state, terminal_reason) = state_columns(stored.state)?;
    let binding = serde_json::to_string(&stored.binding).map_err(|_| corrupt("binding"))?;
    Ok(waddle_db::db_params![
        state,
        terminal_reason,
        signed(stored.generation.value(), "generation")?,
        binding,
        stored.principal.bare_jid().to_string(),
        stored.principal.auth_context_id().as_uuid().to_string(),
        signed(
            stored.principal.auth_context_version().get(),
            "auth_context_version"
        )?,
        signed(stored.principal.auth_epoch().get(), "principal_auth_epoch")?,
        stored.claim.as_ref().map(|claim| claim.node_id.clone()),
        stored.claim.as_ref().map(|claim| claim.node_epoch.clone()),
        stored.claim.as_ref().map(|claim| claim.claim_epoch),
        signed(stored.inbound_handled, "inbound_handled")?,
        signed(stored.window.acked().value(), "outbound_acked")?,
        signed(
            stored.window.exposure_ceiling().value(),
            "outbound_exposure_ceiling"
        )?,
        signed(stored.window.appended().value(), "outbound_appended")?,
        signed(stored.unacked_bytes, "outbound_unacked_bytes")?,
        signed(stored.max_resume.as_secs(), "max_resume_secs")?,
        stored.detached_at.map(|at| at.timestamp_millis()),
        stored.last_operation.as_uuid().to_string(),
        now.timestamp_millis(),
        stored
            .occupancy_session
            .map(|generation| generation.to_string()),
    ])
}

/// Insert a new session row. The unique digest index rejects a token that
/// is already stored.
pub(super) fn insert_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stored: &DurableSessionRecord,
    digest: &SmResumeTokenDigest,
    now: DateTime<Utc>,
) -> Result<(), DurableSmError> {
    let mut params = waddle_db::db_params![
        stored.session.as_uuid().to_string(),
        digest_column(digest),
        stored.full_jid.to_string(),
        stored.enable_operation.as_uuid().to_string(),
    ];
    params.extend(mutable_params(stored, now)?);
    tx.execute(
        "INSERT INTO sm_durable_sessions (session_id, resume_token_sha256, full_jid, \
         enable_operation, state, terminal_reason, generation, binding, bare_jid, \
         auth_context_id, auth_context_version, principal_auth_epoch, owner_node_id, \
         owner_node_epoch, claim_epoch, inbound_handled, outbound_acked, \
         outbound_exposure_ceiling, outbound_appended, outbound_unacked_bytes, \
         max_resume_secs, detached_at_ms, last_operation, updated_at_ms, occupancy_session) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params,
    )?;
    Ok(())
}

pub(super) fn token_exists_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    digest: &SmResumeTokenDigest,
) -> Result<bool, DurableSmError> {
    let mut rows = tx.query(
        "SELECT 1 FROM sm_durable_sessions WHERE resume_token_sha256 = ?",
        waddle_db::db_params![digest_column(digest)],
    )?;
    Ok(rows.next_row().is_some())
}

/// Load a session and take its row for the rest of the transaction. SQLite's
/// immediate transaction already excludes every other writer.
pub(super) fn load_for_update_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    session: SmSessionKey,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    load_in_write(tx, session)
}

/// Write every mutable column of a locked session row.
pub(super) fn update_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    stored: &DurableSessionRecord,
    now: DateTime<Utc>,
) -> Result<(), DurableSmError> {
    let mut params = mutable_params(stored, now)?;
    params.push(Value::from(stored.session.as_uuid().to_string()));
    let changed = tx.execute(
        "UPDATE sm_durable_sessions SET state = ?, terminal_reason = ?, generation = ?, \
             binding = ?, bare_jid = ?, auth_context_id = ?, auth_context_version = ?, \
             principal_auth_epoch = ?, owner_node_id = ?, owner_node_epoch = ?, \
             claim_epoch = ?, inbound_handled = ?, outbound_acked = ?, \
             outbound_exposure_ceiling = ?, outbound_appended = ?, outbound_unacked_bytes = ?, \
             max_resume_secs = ?, detached_at_ms = ?, last_operation = ?, updated_at_ms = ?, \
             occupancy_session = ? WHERE session_id = ?",
        params,
    )?;
    if changed != 1 {
        return Err(corrupt("session row"));
    }
    Ok(())
}

fn by_token_sql() -> String {
    format!("SELECT {COLUMNS} FROM sm_durable_sessions WHERE resume_token_sha256 = ?")
}

/// The session a resume token digest names, as one autocommit read.
pub(super) async fn load_by_token(
    db: &Database,
    digest: &SmResumeTokenDigest,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    let rows = db
        .guard()
        .await?
        .query(
            &by_token_sql(),
            waddle_db::db_params![digest_column(digest)],
        )
        .await?;
    first_record(rows)
}

/// Load the session a resume token digest names inside a writer command.
pub(super) fn load_by_token_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    digest: &SmResumeTokenDigest,
) -> Result<Option<DurableSessionRecord>, DurableSmError> {
    let rows = tx.query(
        &by_token_sql(),
        waddle_db::db_params![digest_column(digest)],
    )?;
    first_record(rows)
}

fn resource_sql() -> String {
    format!("SELECT {COLUMNS} FROM sm_durable_sessions WHERE full_jid = ? ORDER BY session_id")
}

fn records(mut rows: Rows) -> Result<Vec<DurableSessionRecord>, DurableSmError> {
    let mut sessions = Vec::new();
    while let Some(row) = rows.next_row() {
        sessions.push(decode(&row)?);
    }
    Ok(sessions)
}

/// Every session of `resource`, without locking the rows: one autocommit read.
pub(super) async fn load_resource(
    db: &Database,
    resource: &FullJid,
) -> Result<Vec<DurableSessionRecord>, DurableSmError> {
    let rows = db
        .guard()
        .await?
        .query(&resource_sql(), waddle_db::db_params![resource.to_string()])
        .await?;
    records(rows)
}

/// Every session of `resource` inside a writer command, in session-key order
/// so two transactions meet their rows in the same order.
pub(super) fn load_resource_for_update_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    resource: &FullJid,
) -> Result<Vec<DurableSessionRecord>, DurableSmError> {
    let rows = tx.query(&resource_sql(), waddle_db::db_params![resource.to_string()])?;
    records(rows)
}

const COLUMNS_D: &str = "d.session_id, d.full_jid, d.state, d.terminal_reason, d.generation, \
    d.binding, d.bare_jid, d.auth_context_id, d.auth_context_version, d.principal_auth_epoch, \
    d.owner_node_id, d.owner_node_epoch, d.claim_epoch, d.inbound_handled, d.outbound_acked, \
    d.outbound_exposure_ceiling, d.outbound_appended, d.outbound_unacked_bytes, d.max_resume_secs, \
    d.detached_at_ms, d.enable_operation, d.last_operation, d.occupancy_session";

const DURABLE_COLUMNS_COUNT: usize = 23;

const SNAPSHOT_COLUMNS_R: &str = "r.stream_id, r.user_id, r.full_jid, r.occupancy_session, \
    r.inbound_count, r.outbound_count, r.last_acked, r.max_resume_secs, r.detached_at_ms, \
    r.max_resume_duration_ms, r.carbons_enabled, r.roster_interested, r.blocklist_interested, \
    r.presence_available, r.presence_show, r.presence_status, r.presence_priority, \
    r.replay_gap_through, r.presence_payloads";

/// Every session of one account that awaits a resume (`Detached` or
/// `TransferHydrating`), paired with its optional `sm_sessions` resource
/// snapshot in a single `LEFT JOIN` query without an explicit transaction.
pub(super) async fn load_awaiting_resume_account_with_snapshots(
    db: &waddle_db::Database,
    account: &jid::BareJid,
) -> Result<
    Vec<(
        DurableSessionRecord,
        Option<waddle_xmpp::stream_management::persistence::PersistedSession>,
    )>,
    DurableSmError,
> {
    let conn = db.guard().await?;
    let mut rows = conn
        .query(
            &format!(
                "SELECT {COLUMNS_D}, {SNAPSHOT_COLUMNS_R} \
                 FROM sm_durable_sessions d \
                 LEFT JOIN sm_sessions r ON r.stream_id = d.session_id \
                 WHERE d.bare_jid = ? AND d.state IN (2, 3) \
                 ORDER BY d.session_id"
            ),
            waddle_db::db_params![account.to_string()],
        )
        .await?;
    let mut sessions = Vec::new();
    while let Some(row) = rows.next().await? {
        let record = decode(&row)?;
        let snapshot = if row.get::<Option<String>>(DURABLE_COLUMNS_COUNT)?.is_some() {
            Some(crate::sm_persistence::codec::decode_session_at(
                &row,
                DURABLE_COLUMNS_COUNT,
            )?)
        } else {
            None
        };
        sessions.push((record, snapshot));
    }
    Ok(sessions)
}

/// Move every `Live` or `TransferHydrating` session to `Detached`, keeping
/// an existing detach time.
pub(super) fn detach_all_owned_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    now: DateTime<Utc>,
) -> Result<u64, DurableSmError> {
    let now_ms = now.timestamp_millis();
    Ok(tx.execute(
        "UPDATE sm_durable_sessions SET state = 2, \
             detached_at_ms = COALESCE(detached_at_ms, ?), updated_at_ms = ? \
             WHERE state IN (1, 3)",
        waddle_db::db_params![now_ms, now_ms],
    )?)
}

/// Detached sessions whose resume window has elapsed, oldest first.
pub(super) async fn due_for_expiry(
    db: &Database,
    now: DateTime<Utc>,
    limit: u32,
) -> Result<Vec<SmSessionKey>, DurableSmError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT session_id FROM sm_durable_sessions \
             WHERE state = 2 AND detached_at_ms IS NOT NULL \
               AND detached_at_ms + max_resume_secs * 1000 <= ? \
             ORDER BY detached_at_ms LIMIT ?",
            waddle_db::db_params![now.timestamp_millis(), i64::from(limit)],
        )
        .await?;
    let mut due = Vec::new();
    while let Some(row) = rows.next_row() {
        due.push(SmSessionKey::from_uuid(uuid(
            &row.get::<String>(0)?,
            "session_id",
        )?));
    }
    Ok(due)
}

/// Terminal sessions that still hold custody: retained frames, a resource
/// snapshot or operation outcomes. Oldest first.
pub(super) async fn terminal_with_custody(
    db: &Database,
    limit: u32,
) -> Result<Vec<SmSessionKey>, DurableSmError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT s.session_id FROM sm_durable_sessions s              WHERE s.state = 4 AND (s.outbound_acked < s.outbound_appended                OR EXISTS (SELECT 1 FROM sm_sessions r WHERE r.stream_id = s.session_id)                OR EXISTS (SELECT 1 FROM sm_durable_operations o                           WHERE o.session_id = s.session_id))              ORDER BY s.updated_at_ms LIMIT ?",
            waddle_db::db_params![i64::from(limit)],
        )
        .await?;
    let mut sessions = Vec::new();
    while let Some(row) = rows.next_row() {
        sessions.push(SmSessionKey::from_uuid(uuid(
            &row.get::<String>(0)?,
            "session_id",
        )?));
    }
    Ok(sessions)
}

/// The stream id of every session the authority holds a row for.
pub(super) async fn all_stream_ids(db: &Database) -> Result<Vec<SmSessionId>, DurableSmError> {
    let mut rows = db
        .guard()
        .await?
        .query("SELECT session_id FROM sm_durable_sessions", ())
        .await?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next_row() {
        ids.push(SmSessionId::new(row.get::<String>(0)?));
    }
    Ok(ids)
}

pub(super) fn delete_operations_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    session: SmSessionKey,
) -> Result<(), DurableSmError> {
    tx.execute(
        "DELETE FROM sm_durable_operations WHERE session_id = ?",
        waddle_db::db_params![session.as_uuid().to_string()],
    )?;
    Ok(())
}

/// Delete terminal rows that retain no frames and were last updated before
/// `before`.
/// Released terminal tombstones last updated before `before`, oldest first.
pub(super) async fn released_terminal_before(
    db: &Database,
    before: DateTime<Utc>,
    limit: u32,
) -> Result<Vec<SmSessionKey>, DurableSmError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT session_id FROM sm_durable_sessions \
             WHERE state = 4 AND outbound_acked = outbound_appended AND updated_at_ms < ? \
             ORDER BY updated_at_ms LIMIT ?",
            waddle_db::db_params![before.timestamp_millis(), i64::from(limit)],
        )
        .await?;
    let mut sessions = Vec::new();
    while let Some(row) = rows.next_row() {
        sessions.push(SmSessionKey::from_uuid(uuid(
            &row.get::<String>(0)?,
            "session_id",
        )?));
    }
    Ok(sessions)
}

/// Delete one released terminal tombstone last updated before `before`.
pub(super) fn purge_released_terminal_session_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    session: SmSessionKey,
    before: DateTime<Utc>,
) -> Result<u64, DurableSmError> {
    Ok(tx.execute(
        "DELETE FROM sm_durable_sessions \
             WHERE session_id = ? AND state = 4 AND outbound_acked = outbound_appended \
               AND updated_at_ms < ?",
        waddle_db::db_params![session.as_uuid().to_string(), before.timestamp_millis()],
    )?)
}

/// The stream id of every session that has not reached a terminal state.
pub(super) async fn live_stream_ids(db: &Database) -> Result<Vec<SmSessionId>, DurableSmError> {
    let mut rows = db
        .guard()
        .await?
        .query(
            "SELECT session_id FROM sm_durable_sessions WHERE state <> 4",
            (),
        )
        .await?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next_row() {
        ids.push(SmSessionId::new(row.get::<String>(0)?));
    }
    Ok(ids)
}

pub(super) fn purge_released_terminal_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    before: DateTime<Utc>,
) -> Result<u64, DurableSmError> {
    Ok(tx.execute(
        "DELETE FROM sm_durable_sessions \
             WHERE state = 4 AND outbound_acked = outbound_appended AND updated_at_ms < ?",
        waddle_db::db_params![before.timestamp_millis()],
    )?)
}
