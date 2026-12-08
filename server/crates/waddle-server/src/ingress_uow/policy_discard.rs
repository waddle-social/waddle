//! Durable policy resolution of remaining work, without claiming socket delivery.
use super::{EffectReceiptRepository, IngressUowError, IngressUowTransaction};
use crate::db::WriteTransaction;
use crate::ingress::EffectReceiptKey;
use waddle_xmpp::ingress::MessageKey;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PolicyDiscardReason {
    RecipientBlocked,
    StorageHintForbidsHandoff,
}

impl PolicyDiscardReason {
    fn as_storage(self) -> &'static str {
        match self {
            Self::RecipientBlocked => "recipient_blocked",
            Self::StorageHintForbidsHandoff => "storage_hint_forbids_handoff",
        }
    }
}

impl EffectReceiptRepository {
    /// Policy disposition is distinct from proven delivery. A successful receipt
    /// with no matching reason cannot authorize a transient initial reflection.
    pub(crate) async fn contains_policy_discard(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
        reason: PolicyDiscardReason,
    ) -> Result<bool, IngressUowError> {
        let sql = "SELECT 1 FROM ingress_effect_receipts WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? AND policy_discard_reason = ?";
        let mut rows = tx
            .transaction_mut()
            .query(
                sql,
                crate::db_params![
                    key.to_storage().to_string(),
                    receipt.kind.to_storage(),
                    receipt.semantic_identity_hash.to_vec(),
                    reason.as_storage(),
                ],
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Caller holds canonical authority. An existing receipt always wins:
    /// later policy cannot relabel an earlier completed/custodied obligation.
    pub(crate) async fn record_policy_discard(
        tx: &mut IngressUowTransaction<'_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
        reason: PolicyDiscardReason,
    ) -> Result<(), IngressUowError> {
        tx.transaction_mut()
            .execute(
                POLICY_DISCARD_SQL,
                policy_discard_params(key, receipt, reason),
            )
            .await?;
        Ok(())
    }

    /// [`Self::record_policy_discard`] inside a synchronous write closure.
    ///
    /// Called only by the equivalence suite until the commit transaction
    /// runs as one closure.
    #[cfg(feature = "test-support")]
    pub(crate) fn record_policy_discard_in_write(
        tx: &mut WriteTransaction<'_, '_>,
        key: MessageKey,
        receipt: &EffectReceiptKey,
        reason: PolicyDiscardReason,
    ) -> Result<(), IngressUowError> {
        tx.execute(
            POLICY_DISCARD_SQL,
            policy_discard_params(key, receipt, reason),
        )?;
        Ok(())
    }
}

const POLICY_DISCARD_SQL: &str = "INSERT INTO ingress_effect_receipts (message_key, kind, semantic_identity_hash, policy_discard_reason) SELECT message_key, kind, semantic_identity_hash, ? FROM ingress_effect_intents WHERE message_key = ? AND kind = ? AND semantic_identity_hash = ? ON CONFLICT (message_key, kind, semantic_identity_hash) DO NOTHING";

fn policy_discard_params(
    key: MessageKey,
    receipt: &EffectReceiptKey,
    reason: PolicyDiscardReason,
) -> Vec<crate::db::Value> {
    crate::db_params![
        reason.as_storage(),
        key.to_storage().to_string(),
        receipt.kind.to_storage(),
        receipt.semantic_identity_hash.to_vec(),
    ]
}
