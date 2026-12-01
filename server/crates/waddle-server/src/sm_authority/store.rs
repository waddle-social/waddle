//! Construction of the durable session store and its transaction entry.

use std::time::Duration;

use waddle_xmpp::ownership::{Entity, EntityType, SmSessionKey};
use waddle_xmpp::stream_management::durable::ExposureBounds;
use waddle_xmpp::stream_management::persistence::SmClaimFence;

use super::error::DurableSmError;
use super::record::{self, DurableSessionRecord};
use super::schema::bootstrap_schema_owner;
use crate::db::{Database, Transaction};
use crate::ingress_substrate::EnteredTransaction;

/// Longest a store transaction waits for a row or relation lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest any one statement of a store transaction runs.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// The durable XEP-0198 session authority over one database.
///
/// Every mutation is one transaction that locks the session's authority row
/// first and compares the caller's fence under that lock. The store holds no
/// session state in memory, so any node attached to the database can serve
/// any session it holds the claim for.
#[derive(Clone)]
pub struct DurableSmStore {
    pub(super) db: Database,
    pub(super) bounds: ExposureBounds,
}

impl DurableSmStore {
    /// Open the store on a database this process may run DDL on: SQLite, or
    /// PostgreSQL without a restricted runtime role. The authority relations
    /// are created if absent.
    ///
    /// The store also creates the portable `sm_sessions` and `sm_unacked`
    /// relations it writes, so it is usable on a database no portable store
    /// has opened.
    pub async fn open(db: Database, bounds: ExposureBounds) -> Result<Self, DurableSmError> {
        if db.uses_attested_postgres_pool() {
            return Err(DurableSmError::AttestedPoolRequiresAttach);
        }
        crate::sm_persistence::bootstrap_portable_sm_owner_schema(&db).await?;
        bootstrap_schema_owner(&db).await?;
        Ok(Self { db, bounds })
    }

    /// Attach to the owner-prepared relations on the attested runtime pool.
    /// The schema and the runtime role's exact privileges are verified in one
    /// read-only snapshot; nothing is created.
    pub(crate) async fn attach_runtime(
        db: Database,
        bounds: ExposureBounds,
    ) -> Result<Self, DurableSmError> {
        crate::sm_persistence::verify_durable_runtime_postgres_schema(&db).await?;
        Ok(Self { db, bounds })
    }

    pub fn bounds(&self) -> ExposureBounds {
        self.bounds
    }

    /// Begin a write transaction. SQLite takes its write lock immediately,
    /// which serializes every store transaction. PostgreSQL runs READ
    /// COMMITTED with bounded lock and statement waits, so a transaction that
    /// meets a held row lock fails as a known rejection instead of waiting
    /// without limit.
    ///
    /// The session relations are under the ingress epoch guard, so the
    /// transaction proves the live protocol epoch before its first
    /// statement: a write this binary's epoch does not cover is refused
    /// here, and the epoch row lock precedes every session row lock.
    pub(super) async fn begin_write(&self) -> Result<EnteredTransaction<'_>, DurableSmError> {
        Ok(crate::ingress_substrate::begin_guarded_store_writer(
            &self.db,
            LOCK_TIMEOUT,
            STATEMENT_TIMEOUT,
        )
        .await?)
    }

    /// The claim a write must assert: none, because a single node holds no
    /// claim rows.
    pub(super) fn write_claim<'c>(
        &self,
        claim: Option<&'c SmClaimFence>,
    ) -> Result<Option<&'c SmClaimFence>, DurableSmError> {
        let _ = claim;
        Ok(None)
    }

    /// Whether the exact claim row `(sm_session:<session>, node, node epoch,
    /// claim epoch)` exists. The row is share-locked for the rest of the
    /// transaction, so the claim cannot be stolen or released before the
    /// write it authorizes commits. It is taken before the session row lock.
    pub(super) async fn claim_is_held(
        &self,
        tx: &mut Transaction<'_>,
        session: SmSessionKey,
        claim: &SmClaimFence,
    ) -> Result<bool, DurableSmError> {
        let mut rows = tx
            .query(
                "SELECT 1 FROM clustering_claims WHERE entity = ? AND node_id = ? \
                 AND node_epoch = ? AND claim_epoch = ? FOR SHARE",
                crate::db_params![
                    Entity::new(EntityType::SmSession, record::stream_id(session).as_str())
                        .to_string(),
                    claim.owner().node_id.clone(),
                    claim.owner().node_epoch.clone(),
                    claim.epoch().0,
                ],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Read a session's stored record without locking it.
    pub async fn session(
        &self,
        session: SmSessionKey,
    ) -> Result<Option<DurableSessionRecord>, DurableSmError> {
        let mut tx = self.db.begin().await?;
        let record = record::load(&mut tx, session).await?;
        tx.rollback().await?;
        Ok(record)
    }
}
