//! Construction of the durable session store and its transaction entry.

use waddle_xmpp::ownership::{Entity, EntityType, SmSessionKey};
use waddle_xmpp::stream_management::durable::ExposureBounds;
use waddle_xmpp::stream_management::persistence::SmClaimFence;

use super::error::DurableSmError;
use super::record::{self, DurableSessionRecord};
use super::schema::bootstrap_schema_owner;
use crate::writer::{write_staged, Settle};
use std::future::Future;
use waddle_db::{Database, DatabaseError, WriteTransaction};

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
    /// Open the store, creating its authority relations if absent.
    ///
    /// The store also creates the portable `sm_sessions` and `sm_unacked`
    /// relations it writes, so it is usable on a database no portable store
    /// has opened.
    pub async fn open(db: Database, bounds: ExposureBounds) -> Result<Self, DurableSmError> {
        crate::sm_persistence::bootstrap_portable_sm_owner_schema(&db).await?;
        bootstrap_schema_owner(&db).await?;
        Ok(Self { db, bounds })
    }

    pub fn bounds(&self) -> ExposureBounds {
        self.bounds
    }

    /// Run `command` as one write transaction on the tenant writer. SQLite
    /// takes its write lock immediately, which serializes every store
    /// transaction, and the command runs between `BEGIN IMMEDIATE` and
    /// `COMMIT` without awaiting: it settles the transaction itself, and an
    /// error rolls it back.
    ///
    /// A transaction the database could not begin is a known failure
    /// ([`WriteFailure::not_begun`]); one that failed after the command ran,
    /// at its commit, has an unknown outcome ([`WriteFailure::unconfirmed`]).
    #[track_caller]
    pub(super) fn write<T, E, F>(&self, command: F) -> impl Future<Output = Result<T, E>> + '_
    where
        T: Send + 'static,
        E: WriteFailure + Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<Settle<T>, E> + Send + 'static,
    {
        write_staged(&self.db, E::not_begun, E::unconfirmed, command)
    }

    /// The claim a write must assert: none, because a single node holds no
    /// claim rows.
    pub(super) fn write_claim(&self, claim: Option<&SmClaimFence>) -> Option<SmClaimFence> {
        let _ = claim;
        None
    }

    /// Read a session's stored record without locking it.
    pub async fn session(
        &self,
        session: SmSessionKey,
    ) -> Result<Option<DurableSessionRecord>, DurableSmError> {
        record::load(&self.db, session).await
    }
}

/// How an operation's error reports a transaction the database failed to
/// run. A store operation is idempotent under its identity, so the caller
/// that sees an unknown outcome repeats or resolves it.
pub(super) trait WriteFailure {
    /// The transaction never began: nothing changed.
    fn not_begun(error: DatabaseError) -> Self;
    /// The command ran and the transaction's end failed: the commit outcome
    /// is unknown.
    fn unconfirmed(error: DatabaseError) -> Self;
}

/// Whether the exact claim row `(sm_session:<session>, node, node epoch,
/// claim epoch)` exists. The row is share-locked for the rest of the
/// transaction, so the claim cannot be stolen or released before the
/// write it authorizes commits. It is taken before the session row lock.
pub(super) fn claim_is_held_in_write(
    tx: &mut WriteTransaction<'_, '_>,
    session: SmSessionKey,
    claim: &SmClaimFence,
) -> Result<bool, DurableSmError> {
    let mut rows = tx.query(
        "SELECT 1 FROM clustering_claims WHERE entity = ? AND node_id = ? \
         AND node_epoch = ? AND claim_epoch = ? FOR SHARE",
        waddle_db::db_params![
            Entity::new(EntityType::SmSession, record::stream_id(session).as_str()).to_string(),
            claim.owner().node_id.clone(),
            claim.owner().node_epoch.clone(),
            claim.epoch().0,
        ],
    )?;
    Ok(rows.next_row().is_some())
}
