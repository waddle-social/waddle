//! Facade re-exporting pending-delivery storage and flush orchestration from
//! `waddle-sm`, plus server-coupled recovery scheduling.

mod recovery;

pub(crate) mod database {
    #[cfg(test)]
    pub use waddle_sm::pending_delivery::database::insert_in_transaction;
    pub use waddle_sm::pending_delivery::database::{
        contains_in_write, insert_in_write, mark_notification_outboxed_in_write,
    };

    #[cfg(test)]
    mod recovery_order_tests;
}

pub(crate) use recovery::PendingRecovery;
pub use waddle_sm::pending_delivery::{
    bootstrap_pending_delivery_owner_schema, flush_for_resource, flush_for_resource_with_retry,
    flush_recovery_pass, resume_flush_for_resource_with_retry, ArchiveResolveError,
    ArchiveResolver, DatabasePendingDeliveryStorage, FlushContext, FlushOutcome,
    MamArchiveResolver, NullArchiveResolver, PendingDispatchGate, PendingDispatchReadiness,
};
