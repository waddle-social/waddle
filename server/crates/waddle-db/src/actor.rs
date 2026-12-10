//! Kameo actor wrapping a logical database handle.

use crate::Value;
use std::time::Instant;

use kameo::message::Context;
use kameo::Actor;

use super::{Database, DatabaseError, TxSite};

#[derive(Clone, Copy)]
enum AuthTable {
    Users,
    Sessions,
    RetiredJids,
}

impl AuthTable {
    fn name(self) -> &'static str {
        match self {
            Self::Users => "users",
            Self::Sessions => "sessions",
            Self::RetiredJids => "retired_account_jids",
        }
    }
}

fn mark_actor_result<T>(result: Result<T, DatabaseError>) -> Result<T, DatabaseError> {
    if result.is_err() {
        crate::telemetry::mark_span_error("database actor operation failed");
    }
    result
}

#[derive(Actor)]
pub struct DbActor {
    db: Database,
    last_accessed: Instant,
}

impl DbActor {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            last_accessed: Instant::now(),
        }
    }

    fn touch(&mut self) {
        self.last_accessed = Instant::now();
    }
}

/// Statements run in order inside one write transaction: all commit or none.
/// The result holds the rows each statement changed, in order. For
/// invariants that hold across several writes with no read between them; a
/// transaction with reads has its own typed command.
pub struct DbExecuteAtomic {
    pub statements: Vec<(String, Vec<Value>)>,
}

impl kameo::message::Message<DbExecuteAtomic> for DbActor {
    type Reply = Result<Vec<u64>, DatabaseError>;

    async fn handle(
        &mut self,
        msg: DbExecuteAtomic,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();
        // The handler's own line labels the writer metrics.
        let result = self
            .db
            .write_at(TxSite::caller(), move |tx| {
                msg.statements
                    .into_iter()
                    .map(|(sql, params)| tx.execute(&sql, params))
                    .collect::<Result<Vec<u64>, DatabaseError>>()
            })
            .await;
        mark_actor_result(result)
    }
}

/// Why [`ClaimMucInvite`] did not claim.
#[derive(Debug, thiserror::Error)]
pub enum ClaimMucInviteError {
    /// The message's canonical ingress row does not exist, so no claim can be
    /// retained against it.
    #[error("canonical invitation claim identity is missing")]
    CanonicalMissing,
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

/// Consume a mediated invitation (XEP-0045 §7.8.2) and retain the winning
/// canonical identity atomically. A retry is authorized only by its own
/// journal entry, never by mere absence. Replies whether this message holds
/// the claim.
pub struct ClaimMucInvite {
    pub message_key: waddle_xmpp::ingress::MessageKey,
    pub room: jid::BareJid,
    pub invitee: jid::BareJid,
    pub inviter: jid::BareJid,
    /// Invitations recorded at or before this instant have expired.
    pub created_after: chrono::DateTime<chrono::Utc>,
    /// Only invitations recorded at or before this instant may be claimed.
    pub not_after: Option<chrono::DateTime<chrono::Utc>>,
}

impl kameo::message::Message<ClaimMucInvite> for DbActor {
    type Reply = Result<bool, ClaimMucInviteError>;

    async fn handle(
        &mut self,
        msg: ClaimMucInvite,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();
        let result = self
            .db
            .write_at(TxSite::caller(), move |tx| claim_muc_invite(tx, msg))
            .await;
        if result.is_err() {
            crate::telemetry::mark_span_error("database actor operation failed");
        }
        result
    }
}

fn claim_muc_invite(
    tx: &mut crate::WriteTransaction<'_, '_>,
    claim: ClaimMucInvite,
) -> Result<bool, ClaimMucInviteError> {
    let ClaimMucInvite {
        message_key,
        room,
        invitee,
        inviter,
        created_after,
        not_after,
    } = claim;
    let key = message_key.to_storage().to_string();
    let canonical = tx.query_one(
        "SELECT message_key FROM ingress_messages WHERE message_key = ?",
        vec![Value::from(key.clone())],
    )?;
    if canonical.is_none() {
        return Err(ClaimMucInviteError::CanonicalMissing);
    }
    let identity = || -> Vec<Value> {
        vec![
            key.clone().into(),
            room.to_string().into(),
            invitee.to_string().into(),
            inviter.to_string().into(),
        ]
    };
    let select = "SELECT claimed FROM muc_invite_claims WHERE message_key = ? AND room_jid = ? AND invitee_jid = ? AND inviter_jid = ?";
    if let Some(row) = tx.query_one(select, identity())? {
        return Ok(row.get::<i64>(0)? != 0);
    }
    let mut params = vec![
        room.to_string().into(),
        invitee.to_string().into(),
        inviter.to_string().into(),
        created_after.to_rfc3339().into(),
    ];
    let delete = if let Some(not_after) = not_after {
        params.push(not_after.to_rfc3339().into());
        "DELETE FROM muc_pending_invites WHERE room_jid = ? AND invitee_jid = ? AND inviter_jid = ? AND created_at > ? AND created_at <= ?"
    } else {
        "DELETE FROM muc_pending_invites WHERE room_jid = ? AND invitee_jid = ? AND inviter_jid = ? AND created_at > ?"
    };
    let claimed = tx.execute(delete, params)? > 0;
    let insert = "INSERT INTO muc_invite_claims (message_key, room_jid, invitee_jid, inviter_jid, claimed) VALUES (?, ?, ?, ?, ?)";
    let mut params = identity();
    params.push(claimed.into());
    tx.execute(insert, params)?;
    Ok(claimed)
}

pub struct DbExecute {
    pub sql: String,
    pub params: Vec<Value>,
}

impl kameo::message::Message<DbExecute> for DbActor {
    type Reply = Result<u64, DatabaseError>;

    async fn handle(
        &mut self,
        msg: DbExecute,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();
        let result = async {
            let conn = self.db.guard().await?;
            conn.execute(&msg.sql, msg.params).await
        }
        .await;
        mark_actor_result(result)
    }
}

/// Why [`CreateAuthSession`] refused: another account row of the tenant
/// holds the session account's name or lookup key.
pub const ACCOUNT_ROW_CONFLICT_REFUSAL: &str =
    "another account of the tenant holds the session account's name";

pub struct CreateAuthSession {
    pub session_id: String,
    pub user_jid: String,
    pub username: String,
    pub xmpp_localpart: String,
    /// Canonical form of `xmpp_localpart` (`users.localpart_key`).
    pub localpart_key: Option<jid::NodePart>,
    /// The account's tenant (`users.tenant_id`): the canonical domain of
    /// `user_jid`.
    pub tenant_id: String,
    pub token_hash: String,
    pub auth_context_id: uuid::Uuid,
    pub auth_context_version: u64,
    pub principal_auth_epoch: u64,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub last_used_at: String,
}

impl kameo::message::Message<CreateAuthSession> for DbActor {
    type Reply = Result<(), DatabaseError>;

    async fn handle(
        &mut self,
        msg: CreateAuthSession,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();

        let auth_context_version = i64::try_from(msg.auth_context_version)
            .map_err(|_| DatabaseError::QueryFailed("auth context version overflow".to_string()))?;
        let principal_auth_epoch = i64::try_from(msg.principal_auth_epoch)
            .map_err(|_| DatabaseError::QueryFailed("principal auth epoch overflow".to_string()))?;
        let users = auth_table_reference(&self.db, AuthTable::Users);
        let retired = auth_table_reference(&self.db, AuthTable::RetiredJids);
        let sessions = auth_table_reference(&self.db, AuthTable::Sessions);
        // Every refusal returns its error, which rolls the transaction back.
        self.db
            .write(move |tx| {
                tx.execute(
                    &format!(
                        r#"
            INSERT INTO {users} (jid, username, xmpp_localpart, localpart_key, tenant_id, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT DO NOTHING
            "#
                    ),
                    crate::db_params![
                        &msg.user_jid,
                        &msg.username,
                        &msg.xmpp_localpart,
                        msg.localpart_key.as_ref().map(|key| key.as_str()),
                        &msg.tenant_id,
                        &msg.created_at,
                        &msg.created_at
                    ],
                )?;

                // The insert does nothing for a JID that already has its row, and
                // also where another account of the tenant already holds the name
                // or its key. A session needs its own account's row: without one
                // it would never resolve, so none is created.
                let has_account_row = tx
                    .query_one(
                        &format!("SELECT 1 FROM {users} WHERE jid = ?"),
                        crate::db_params![&msg.user_jid],
                    )?
                    .is_some();
                if !has_account_row {
                    return Err(DatabaseError::QueryFailed(
                        ACCOUNT_ROW_CONFLICT_REFUSAL.to_owned(),
                    ));
                }

                // The insert above creates the account row of a JID that has none.
                // A retired JID gets neither that row nor a session: the ledger is
                // read in this transaction, after the insert, so a retirement that
                // commits meanwhile is seen (`auth::retirement`).
                if let Some(key) = msg
                    .user_jid
                    .parse::<jid::BareJid>()
                    .ok()
                    .and_then(|jid| crate::retirement::retirement_key_of(&jid))
                {
                    let is_retired = tx
                        .query_one(
                            &format!("SELECT 1 FROM {retired} WHERE jid_key = ?"),
                            crate::db_params![key],
                        )?
                        .is_some();
                    if is_retired {
                        return Err(DatabaseError::QueryFailed(
                            crate::retirement::RETIRED_JID_REFUSAL.to_owned(),
                        ));
                    }
                }

                // The column is TEXT on both engines (index-served principal
                // resolution with one shared SQL string); bind the string form.
                tx.execute(
                    &format!(
                        r#"
            INSERT INTO {sessions} (
                id, user_jid, token_hash, auth_context_id, auth_context_version,
                principal_auth_epoch, expires_at, created_at, last_used_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#
                    ),
                    crate::db_params![
                        &msg.session_id,
                        &msg.user_jid,
                        &msg.token_hash,
                        msg.auth_context_id.to_string(),
                        auth_context_version,
                        principal_auth_epoch,
                        msg.expires_at.clone(),
                        &msg.created_at,
                        &msg.last_used_at
                    ],
                )?;
                Ok(())
            })
            .await
    }
}

pub struct DbQuery {
    pub sql: String,
    pub params: Vec<Value>,
}

pub type RowValues = Vec<Value>;

impl kameo::message::Message<DbQuery> for DbActor {
    type Reply = Result<Vec<RowValues>, DatabaseError>;

    async fn handle(&mut self, msg: DbQuery, _ctx: &mut Context<Self, Self::Reply>) -> Self::Reply {
        self.touch();
        let conn = self.db.guard().await?;
        let mut rows = conn.query(&msg.sql, msg.params).await?;
        let col_count = rows.column_count();

        let mut result = Vec::new();
        while let Some(row) = rows.next().await? {
            let mut values = Vec::with_capacity(col_count);
            for i in 0..col_count {
                values.push(row.value(i)?);
            }
            result.push(values);
        }
        Ok(result)
    }
}

pub struct DbQueryOne {
    pub sql: String,
    pub params: Vec<Value>,
}

impl kameo::message::Message<DbQueryOne> for DbActor {
    type Reply = Result<Option<RowValues>, DatabaseError>;

    async fn handle(
        &mut self,
        msg: DbQueryOne,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();
        let result = async {
            let conn = self.db.guard().await?;
            let mut rows = conn.query(&msg.sql, msg.params).await?;
            let col_count = rows.column_count();

            match rows.next().await? {
                Some(row) => {
                    let mut values = Vec::with_capacity(col_count);
                    for i in 0..col_count {
                        values.push(row.value(i)?);
                    }
                    Ok(Some(values))
                }
                None => Ok(None),
            }
        }
        .await;
        mark_actor_result(result)
    }
}

pub struct DbHealthCheck;

impl kameo::message::Message<DbHealthCheck> for DbActor {
    type Reply = Result<bool, DatabaseError>;

    async fn handle(
        &mut self,
        _msg: DbHealthCheck,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.touch();
        let result = mark_actor_result(self.db.health_check().await);
        if matches!(result, Ok(false)) {
            crate::telemetry::mark_span_error("database health check returned unhealthy");
        }
        result
    }
}

pub struct GetIdleMs;

impl kameo::message::Message<GetIdleMs> for DbActor {
    type Reply = u64;

    async fn handle(
        &mut self,
        _msg: GetIdleMs,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.last_accessed.elapsed().as_millis() as u64
    }
}

fn auth_table_reference(_database: &Database, table: AuthTable) -> String {
    table.name().to_owned()
}
