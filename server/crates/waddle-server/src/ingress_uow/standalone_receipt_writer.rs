//! Standalone, post-effect receipt writes on one previously selected lane.

use std::sync::Arc;

use waddle_xmpp::ingress::MessageKey;

use crate::db::Database;
use crate::ingress::EffectReceiptKey;
use crate::ingress_uow::{EffectReceiptRepository, IngressUowError};

/// A single-receipt writer bound to the exact existing database handle.
/// Clones share that handle; they do not open or select another pool.
#[derive(Clone)]
pub(crate) struct StandaloneReceiptWriter {
    database: Arc<Database>,
}

impl StandaloneReceiptWriter {
    pub(crate) fn new(database: Database) -> Self {
        Self {
            database: Arc::new(database),
        }
    }

    pub(crate) fn from_shared(database: Arc<Database>) -> Self {
        Self { database }
    }

    pub(crate) async fn record(
        &self,
        message: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<(), IngressUowError> {
        EffectReceiptRepository::record_receipt_pooled(
            &self.database,
            message,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )
        .await
    }

    /// Record the receipt of a written frame, or discharge it when this
    /// database does not hold the intent it settles: nothing is owed here.
    pub(crate) async fn record_written_frame(
        &self,
        message: MessageKey,
        receipt: &EffectReceiptKey,
    ) -> Result<(), IngressUowError> {
        let owed = EffectReceiptRepository::record_owed_receipt_pooled(
            &self.database,
            message,
            receipt.kind,
            &receipt.semantic_identity_hash,
        )
        .await?;
        if !owed {
            tracing::debug!(
                message_key = %message.to_storage(),
                "Discharged a frame receipt with no intent on this database"
            );
        }
        Ok(())
    }
}
