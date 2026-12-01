//! Unwired, same-process ordered-claim observation over one admitted pool.
//!
//! This lab does not release, offer, send, or acknowledge rows. Its opaque
//! attempt is not durable across process loss; a visible row does not recover
//! the original batch or establish what an absent row means.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use jid::BareJid;
use waddle_xmpp::pending_delivery::storage::PendingClaimToken;
use waddle_xmpp::pending_delivery::{PendingRowId, SmSessionId, SM_SESSION_ID_MAX_LEN};

use crate::db::{Database, DatabaseDriver, DatabaseError, DatabasePool, Row, Transaction};

const MAX_BATCH: usize = 64;
const MAX_ROW_ID_BYTES: usize = 128;
const POSTGRES_DEADLINE: Duration = Duration::from_secs(15);

tokio::task_local! {
    static LOSE_COMMIT_ACK: bool;
    static TEST_SEARCH_PATH: String;
}

/// Refusal or uncertainty from the dark ordered-claim lab.
#[derive(Debug, thiserror::Error)]
pub enum OrderedClaimError {
    #[error("the pool does not supply the required bound lanes")]
    InvalidPool,
    #[error("SQLite requires exactly one pool connection")]
    InvalidSqliteCapacity,
    #[error("claim batch must contain between 1 and 64 rows")]
    InvalidLimit,
    #[error("the attempt has an invalid session or recipient identity")]
    InvalidIdentity,
    #[error("the attempt belongs to another authority")]
    WrongAuthority,
    #[error("the attempt has already started")]
    AttemptAlreadyStarted,
    #[error("the attempt has not started")]
    AttemptNotStarted,
    #[error("an earlier claim for this recipient is still unsequenced")]
    Contended,
    #[error("the database is a PostgreSQL standby")]
    Standby,
    #[error("SQLite TEMP triggers are not permitted by this lab")]
    TemporaryTrigger,
    #[error("invalid or oversized pending row identity or claim state")]
    CorruptRow,
    #[error("pending relation lacks the required ordinary-table unique row identity")]
    UnsafePendingRelation,
    #[error("more matching rows exist than the attempt was permitted to claim")]
    ObservationOverflow,
    #[error("the transaction outcome is indeterminate")]
    Indeterminate,
    #[error("the observation could not complete")]
    ObservationUnavailable,
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

/// A visible phase is a point-in-time observation, not proof of delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderedClaimPhase {
    Unoffered,
    Offered,
    Sequenced { offered: bool },
}

struct AttemptInner {
    authority: Arc<()>,
    recipient: BareJid,
    session: SmSessionId,
    token: PendingClaimToken,
    limit: usize,
    started: AtomicBool,
}

/// Opaque same-process identity, minted before a claim is dispatched.
#[derive(Clone)]
pub(crate) struct OrderedClaimAttempt(Arc<AttemptInner>);

/// A row positively observed for one exact attempt.
#[derive(Debug)]
pub(crate) struct OrderedClaimObservation {
    row_id: PendingRowId,
    phase: OrderedClaimPhase,
}

impl OrderedClaimObservation {
    pub(crate) fn row_id(&self) -> &PendingRowId {
        &self.row_id
    }

    pub(crate) fn phase(&self) -> OrderedClaimPhase {
        self.phase
    }
}

/// Closed dark capability. It intentionally has no database accessor.
pub(crate) struct OrderedClaimAuthority {
    main: Database,
    pending: String,
    mam: String,
    binding: Arc<()>,
}

impl OrderedClaimAuthority {
    pub(crate) fn attempt(
        &self,
        recipient: BareJid,
        session: SmSessionId,
        limit: usize,
    ) -> Result<OrderedClaimAttempt, OrderedClaimError> {
        if !(1..=MAX_BATCH).contains(&limit) {
            return Err(OrderedClaimError::InvalidLimit);
        }
        if session.as_str().is_empty()
            || session.as_str().len() > SM_SESSION_ID_MAX_LEN
            || recipient.to_string().len() > 3071
        {
            return Err(OrderedClaimError::InvalidIdentity);
        }
        Ok(OrderedClaimAttempt(Arc::new(AttemptInner {
            authority: Arc::clone(&self.binding),
            recipient,
            session,
            token: PendingClaimToken::fresh(),
            limit,
            started: AtomicBool::new(false),
        })))
    }

    fn check_attempt(&self, attempt: &OrderedClaimAttempt) -> Result<(), OrderedClaimError> {
        if Arc::ptr_eq(&self.binding, &attempt.0.authority) {
            Ok(())
        } else {
            Err(OrderedClaimError::WrongAuthority)
        }
    }

    fn check_started(&self, attempt: &OrderedClaimAttempt) -> Result<(), OrderedClaimError> {
        self.check_attempt(attempt)?;
        if attempt.0.started.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(OrderedClaimError::AttemptNotStarted)
        }
    }

    async fn with_read_deadline<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T, OrderedClaimError>>,
    ) -> Result<T, OrderedClaimError> {
        // An in-flight timeout can destroy the only private-memory DB.
        operation.await
    }

    // LIMIT bounds changed rows only if a candidate row ID can name at most
    // one row. Owner and privileged schema changes remain an external
    // quiescence prerequisite; this check is not an owner attestation.
    async fn verify_pending_row_key(
        &self,
        tx: &mut Transaction<'_>,
    ) -> Result<(), OrderedClaimError> {
        let (sql, params) = {
            (
                "SELECT EXISTS (SELECT 1 FROM pragma_table_list('pending_delivery') t WHERE t.schema='main' AND t.name='pending_delivery' AND t.type='table' AND t.wr=0) AND EXISTS (SELECT 1 FROM pragma_index_list('pending_delivery','main') i WHERE i.\"unique\"=1 AND i.partial=0 AND (SELECT count(*) FROM pragma_index_info(i.name,'main'))=1 AND (SELECT name FROM pragma_index_info(i.name,'main') WHERE seqno=0)='row_id' COLLATE BINARY AND EXISTS (SELECT 1 FROM pragma_index_xinfo(i.name,'main') k WHERE k.seqno=0 AND k.\"key\"=1 AND k.name='row_id' COLLATE BINARY AND upper(k.coll) IN ('BINARY','NOCASE','RTRIM')))",
                crate::db_params![],
            )
        };
        let mut rows = tx.query(sql, params).await?;
        let valid: bool = rows
            .next()
            .await?
            .ok_or(OrderedClaimError::UnsafePendingRelation)?
            .get(0)?;
        drop(rows);
        if valid {
            Ok(())
        } else {
            Err(OrderedClaimError::UnsafePendingRelation)
        }
    }

    // SQLite's collation does not disable numeric affinity. Require the
    // owner schema's TEXT declarations before comparing protocol identities.
    async fn verify_sqlite_identity_types(
        &self,
        tx: &mut Transaction<'_>,
    ) -> Result<(), OrderedClaimError> {
        let mut rows = tx.query(
            "SELECT (SELECT count(*) FROM pragma_table_info('pending_delivery','main') WHERE name IN ('row_id','recipient_jid','flushed_in_session','claim_token','payload_kind','archive_stanza_by','archive_stanza_id') AND upper(type)='TEXT') + (SELECT count(*) FROM pragma_table_info('mam_messages','main') WHERE name IN ('id','stanza_id','room_jid') AND upper(type)='TEXT') = 10",
            (),
        ).await?;
        let valid: bool = rows
            .next()
            .await?
            .ok_or(OrderedClaimError::UnsafePendingRelation)?
            .get(0)?;
        drop(rows);
        if valid {
            Ok(())
        } else {
            Err(OrderedClaimError::UnsafePendingRelation)
        }
    }

    fn bounded_text_expression(&self, value: &str, max_bytes: usize) -> String {
        let length = format!("length(CAST({value} AS BLOB))");
        let text_check = format!("typeof({value}) = 'text' AND ");
        format!(
            "CASE WHEN {text_check}{length} BETWEEN 1 AND {max_bytes} THEN {value} ELSE NULL END"
        )
    }

    fn identity_collation(&self) -> &'static str {
        "BINARY"
    }

    fn zero_offer_expression(&self, field: &str) -> String {
        format!("typeof({field}) = 'integer' AND {field} = 0")
    }
}

fn bounded_id_from_row(row: &Row, column: usize) -> Result<PendingRowId, OrderedClaimError> {
    let value: Option<String> = row.get(column)?;
    let value = value.ok_or(OrderedClaimError::CorruptRow)?;
    if value.is_empty() || value.len() > MAX_ROW_ID_BYTES {
        return Err(OrderedClaimError::CorruptRow);
    }
    Ok(PendingRowId::new(value))
}

pub(crate) async fn with_lost_commit_ack<T>(future: impl std::future::Future<Output = T>) -> T {
    LOSE_COMMIT_ACK.scope(true, future).await
}

pub(crate) async fn with_search_path<T>(
    path: String,
    future: impl std::future::Future<Output = T>,
) -> T {
    TEST_SEARCH_PATH.scope(path, future).await
}
