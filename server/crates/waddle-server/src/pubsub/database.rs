use std::future::Future;

use crate::db::{DatabaseError, IntoParams, Rows, WriteTransaction};
use waddle_db::TxSite;
use waddle_xmpp::XmppError;

use super::DatabasePubSubStorage;

/// Why a pubsub writer command failed. A database failure while the
/// transaction begins, runs or commits surfaces as an internal error, as the
/// awaited transaction's did.
pub(super) struct PubSubWriteError(pub(super) XmppError);

impl From<DatabaseError> for PubSubWriteError {
    fn from(error: DatabaseError) -> Self {
        Self(XmppError::internal(error.to_string()))
    }
}

impl From<XmppError> for PubSubWriteError {
    fn from(error: XmppError) -> Self {
        Self(error)
    }
}

impl DatabasePubSubStorage {
    /// Run `command` as one write transaction on the tenant writer. Not an
    /// `async fn`: the transaction is attributed to the caller's site.
    #[track_caller]
    pub(super) fn write<T, F>(&self, command: F) -> impl Future<Output = Result<T, XmppError>> + '_
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteTransaction<'_, '_>) -> Result<T, PubSubWriteError> + Send + 'static,
    {
        let site = TxSite::caller();
        async move {
            self.db
                .write_at(site, command)
                .await
                .map_err(|PubSubWriteError(error)| error)
        }
    }

    pub(super) async fn query(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<Rows, XmppError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?;
        conn.query(sql, params)
            .await
            .map_err(|error| XmppError::internal(error.to_string()))
    }

    pub(super) async fn execute(
        &self,
        sql: &str,
        params: impl IntoParams,
    ) -> Result<u64, XmppError> {
        let conn = self
            .db
            .guard()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?;
        conn.execute(sql, params)
            .await
            .map_err(|error| XmppError::internal(error.to_string()))
    }

    /// Count rows in a table. Returns `Err` when the table doesn't
    /// exist (used by the version-bump path to size the "we're about
    /// to drop your data" warning).
    ///
    /// The `&'static str` bound enforces at the type system level
    /// that `table` cannot come from user input — only string
    /// literals or `const` items resolve. Without this, the
    /// `format!`-into-SQL pattern would be a latent injection
    /// surface; with it, the compiler refuses any call that didn't
    /// originate from a hard-coded identifier.
    #[cfg(test)]
    pub(super) async fn row_count(&self, table: &'static str) -> Result<i64, XmppError> {
        let mut rows = self
            .query(&format!("SELECT COUNT(*) FROM {table}"), ())
            .await?;
        let row = rows
            .next()
            .await
            .map_err(|error| XmppError::internal(error.to_string()))?
            .ok_or_else(|| XmppError::internal("COUNT(*) returned no row".to_string()))?;
        row.get(0)
            .map_err(|error| XmppError::internal(error.to_string()))
    }
}
