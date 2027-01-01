use super::IngressAuthority;
use crate::ingress_uow::display_chain;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;
use waddle_xmpp::ingress::MessageKey;
use waddle_xmpp::stream_management::SmIngressFrameReceipt;

/// The pause after a failed attempt, doubled by each further failure in a row
/// up to [`RETRY_DELAY_MAX`].
const RETRY_DELAY: Duration = Duration::from_millis(250);
/// Also the longest a failing receipt delays the ones retained after it.
const RETRY_DELAY_MAX: Duration = Duration::from_secs(5);

/// Proofs outlive socket state. The queue lock never covers database work.
#[derive(Default)]
pub(super) struct FrameReceiptRetries {
    messages: HashMap<MessageKey, Vec<SmIngressFrameReceipt>>,
    order: VecDeque<MessageKey>,
    pub(super) task: Option<tokio::task::JoinHandle<()>>,
}

impl IngressAuthority {
    /// Return once proofs are retained; storage completion runs independently.
    pub(crate) async fn retry_frame_receipts(
        self: &Arc<Self>,
        receipts: &[SmIngressFrameReceipt],
    ) -> bool {
        let mut queue = self
            .frame_receipt_retries
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        for receipt in receipts {
            if !queue.messages.contains_key(&receipt.message_key) {
                queue.order.push_back(receipt.message_key);
            }
            let pending = queue.messages.entry(receipt.message_key).or_default();
            if !pending.contains(receipt) {
                pending.push(receipt.clone());
            }
        }
        if !queue.order.is_empty() && queue.task.as_ref().is_none_or(|task| task.is_finished()) {
            queue.task = Some(tokio::spawn(retry(Arc::downgrade(self))));
        }
        true
    }

    /// The messages whose frame receipts are retained and not yet stored.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn retained_frame_receipts(&self) -> usize {
        self.frame_receipt_retries
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .messages
            .len()
    }
}

async fn retry(authority: Weak<IngressAuthority>) {
    let mut delay = RETRY_DELAY;
    loop {
        let Some(current) = authority.upgrade() else {
            return;
        };
        let receipts = {
            let mut queue = current
                .frame_receipt_retries
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
            let Some(key) = queue.order.front() else {
                // Clear under the retention lock, so a concurrent enqueue starts
                // a worker even before this task has returned.
                queue.task.take();
                return;
            };
            queue.messages[key].clone()
        };
        let mut reports = super::ExecutionReport::replay_frame_completions(&receipts);
        let report = &mut reports[0];
        let result = tokio::select! {
            biased;
            _ = current.cancellation.cancelled() => return,
            result = current.complete_frame_obligations(report) => result,
        };
        if let Err(error) = result {
            let error = display_chain(&error);
            tracing::warn!(
                %error,
                message_key = %receipts[0].message_key.to_storage(),
                "Failed to receipt retained ingress frames"
            );
            // The other messages go first, so one that keeps failing does not
            // hold back their receipts.
            current
                .frame_receipt_retries
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
                .order
                .rotate_left(1);
            let cancellation = current.cancellation.clone();
            drop(current);
            tokio::select! {
                _ = cancellation.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(RETRY_DELAY_MAX);
            continue;
        }
        delay = RETRY_DELAY;
        let mut queue = current
            .frame_receipt_retries
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        let key = receipts[0].message_key;
        if let Some(pending) = queue.messages.get_mut(&key) {
            pending.retain(|receipt| !receipts.contains(receipt));
            if pending.is_empty() {
                queue.messages.remove(&key);
                queue.order.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress_uow::CanonicalMessageRepository;
    use waddle_xmpp::ingress::SemanticDigest;
    use waddle_xmpp::stream_management::SmIngressReceiptKind;

    fn receipt(message_key: MessageKey, hash: [u8; 32]) -> SmIngressFrameReceipt {
        SmIngressFrameReceipt {
            message_key,
            kind: SmIngressReceiptKind::from_storage(1),
            semantic_identity_hash: hash,
        }
    }

    /// A receipt of a canonical message that `authority` journalled.
    async fn owed_receipt(authority: &IngressAuthority, hash: [u8; 32]) -> SmIngressFrameReceipt {
        let receipt = receipt(MessageKey::new(), hash);
        let mut transaction = authority.uow.begin().await.expect("begin");
        CanonicalMessageRepository::record_message(
            &mut transaction,
            receipt.message_key,
            &SemanticDigest::from_storage(1, hash).expect("digest"),
            None,
        )
        .await
        .expect("record canonical message");
        transaction.commit().await.expect("commit");
        execute(
            authority,
            "INSERT INTO ingress_effect_intents \
             (message_key, effect_ordinal, kind, semantic_identity_hash, payload_version, payload) \
             VALUES (?, '0', ?, ?, 1, X'')",
            crate::db_params![
                receipt.message_key.to_storage().to_string(),
                receipt.kind.to_storage(),
                hash.to_vec()
            ],
        )
        .await;
        receipt
    }

    async fn execute(authority: &IngressAuthority, sql: &str, params: Vec<crate::db::Value>) {
        authority
            .database
            .guard()
            .await
            .expect("database")
            .execute(sql, params)
            .await
            .expect("execute");
    }

    /// Wait until the receipts of `message` are no longer retained.
    async fn settles(authority: &IngressAuthority, message: MessageKey) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            while authority
                .frame_receipt_retries
                .lock()
                .expect("queue")
                .messages
                .contains_key(&message)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    /// #3792: a receipt whose intent this database does not hold (another
    /// tenant journalled the message, or it was deleted) can never be
    /// stored, and nothing waits for it.
    #[tokio::test]
    async fn a_receipt_without_an_intent_is_discharged() {
        let database = crate::db::Database::in_memory("receipt-retry-foreign")
            .await
            .expect("database");
        let authority = Arc::new(IngressAuthority::for_test(database).await);
        let foreign = receipt(MessageKey::new(), [3; 32]);

        authority
            .retry_frame_receipts(std::slice::from_ref(&foreign))
            .await;

        assert!(settles(&authority, foreign.message_key).await);
        assert!(authority.drain_and_join(Duration::from_secs(1)).await);
    }

    /// #3792: a receipt that keeps failing is kept, and does not hold back
    /// the receipts retained after it.
    #[tokio::test]
    async fn a_failing_receipt_does_not_hold_back_later_ones() {
        let database = crate::db::Database::in_memory("receipt-retry-progress")
            .await
            .expect("database");
        let authority = Arc::new(IngressAuthority::for_test(database).await);
        let failing = owed_receipt(&authority, [1; 32]).await;
        let later = owed_receipt(&authority, [2; 32]).await;
        execute(
            &authority,
            &format!(
                "CREATE TRIGGER refuse_receipt BEFORE INSERT ON ingress_effect_receipts \
                 WHEN NEW.semantic_identity_hash = X'{}' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
                hex::encode([1; 32])
            ),
            Vec::new(),
        )
        .await;

        authority
            .retry_frame_receipts(&[failing.clone(), later.clone()])
            .await;

        assert!(
            settles(&authority, later.message_key).await,
            "the later receipt is stored while the first keeps failing"
        );
        assert_eq!(
            authority.retained_frame_receipts(),
            1,
            "the failing receipt is still retained"
        );
        execute(&authority, "DROP TRIGGER refuse_receipt", Vec::new()).await;
        assert!(
            settles(&authority, failing.message_key).await,
            "the failing receipt is stored once it can be"
        );
        assert!(authority.drain_and_join(Duration::from_secs(1)).await);
    }

    #[tokio::test]
    async fn ingress_receipt_timeouts_do_not_serialize_proof_retention() {
        let database = crate::db::Database::in_memory("receipt-retry-isolation")
            .await
            .expect("database");
        let authority = Arc::new(IngressAuthority::for_test(database).await);
        tokio::time::pause();
        // The persistence operation waits for admission until its full five
        // second budget expires. Socket-facing retention must never await it.
        let admission = authority.admission.write().await;
        let receipt = SmIngressFrameReceipt {
            message_key: MessageKey::new(),
            kind: waddle_xmpp::stream_management::SmIngressReceiptKind::from_storage(1),
            semantic_identity_hash: [1; 32],
        };
        assert!(
            authority
                .retry_frame_receipts(std::slice::from_ref(&receipt))
                .await
        );
        tokio::task::yield_now().await;
        let worker = authority
            .frame_receipt_retries
            .lock()
            .expect("queue")
            .task
            .as_ref()
            .expect("worker")
            .id();
        for _ in 0..2 {
            tokio::time::advance(Duration::from_secs(6)).await;
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
            let start = tokio::time::Instant::now();
            assert!(tokio::time::timeout(
                Duration::from_millis(10),
                authority.retry_frame_receipts(std::slice::from_ref(&receipt))
            )
            .await
            .expect("unrelated socket proof retention is nonblocking"));
            assert!(tokio::time::timeout(
                Duration::from_millis(10),
                authority.retry_frame_receipts(&[])
            )
            .await
            .expect("empty batch tick is nonblocking"));
            assert_eq!(start.elapsed(), Duration::ZERO);
            let queue = authority.frame_receipt_retries.lock().expect("queue");
            assert_eq!(queue.task.as_ref().expect("same worker").id(), worker);
            assert_eq!(queue.messages[&receipt.message_key], vec![receipt.clone()]);
        }
        drop(admission);
        assert!(authority.drain_and_join(Duration::from_secs(1)).await);
    }
}
