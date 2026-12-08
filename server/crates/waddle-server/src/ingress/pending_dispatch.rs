//! Offline replay uses the same durable predecessor authority as live delivery.

use std::time::Duration;

use jid::FullJid;
use waddle_xmpp::pending_delivery::storage::PendingStorageError;
use waddle_xmpp::pending_delivery::PendingRow;

use crate::ingress_uow::{ArchiveDispatchRepository, DispatchReadiness, Settle};
use crate::pending_delivery::{PendingDispatchGate, PendingDispatchReadiness};

#[async_trait::async_trait]
impl PendingDispatchGate for super::IngressAuthority {
    async fn check_turn(
        &self,
        row: &PendingRow,
        resource: &FullJid,
        stream: Option<&waddle_xmpp::pending_delivery::SmSessionId>,
    ) -> Result<PendingDispatchReadiness, PendingStorageError> {
        if resource.to_bare() != row.recipient {
            return Err(PendingStorageError::ArchiveOrderingUnavailable);
        }
        let (resource, row_id, stream) = (resource.clone(), row.id.clone(), stream.cloned());
        let probe = self
            .uow
            .write_command(Duration::from_millis(100), move |write| {
                Ok(Settle::Commit(
                    ArchiveDispatchRepository::readiness_pending_in_write(
                        write.transaction_mut(),
                        &resource,
                        &row_id,
                        stream.as_ref(),
                    )?,
                ))
            })
            .await;
        match probe {
            Ok(DispatchReadiness::Ready | DispatchReadiness::Completed) => {
                Ok(PendingDispatchReadiness::Ready)
            }
            Ok(DispatchReadiness::Blocked(_)) => Ok(PendingDispatchReadiness::Deferred),
            Err(error) => {
                tracing::warn!(%error, "pending archive dispatch ordering unavailable");
                Err(PendingStorageError::ArchiveOrderingUnavailable)
            }
        }
    }
}
