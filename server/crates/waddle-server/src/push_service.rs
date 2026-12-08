//! First-party XMPP Push Service storage and provider dispatch (Web Push,
//! APNs and FCM).
//!
//! This module is the Push Service side of XEP-0357. It deliberately does not
//! store user-server `<enable/>` registration state; that remains in
//! [`crate::push_registrations`]. Provider endpoints and tokens live here,
//! behind the `push.<domain>` service boundary.

mod apns_config;
mod apns_dispatch;
pub mod commands;
mod devices;
pub(crate) mod dispatch;
mod fcm_config;
mod fcm_dispatch;
mod nodes;
pub(crate) mod observability;
mod operator_inventory;
mod publish;
mod publish_jobs;
mod pubsub_backing;
mod registration;
#[cfg(test)]
mod retirement_scope_tests;
mod secrets;
mod settlement;
mod store;
mod tenancy;
mod tenant_providers;
#[cfg(test)]
pub(crate) mod test_support;
mod types;
pub mod vapid_storage;
mod worker;

pub use apns_config::{ApnsConfig, ApnsConfigError, ApnsConfigVar, ApnsSignerLoadError};
pub use fcm_config::{FcmConfig, FcmConfigError, FcmConfigVar, FcmTokenSourceLoadError};
pub use observability::{PushLocalRegistrationObservation, PushProviderQueueObservation};
pub use operator_inventory::{PushOperatorInventory, PushOperatorNode, PushOperatorNodeStatus};
pub(crate) use publish_jobs::{
    acknowledge_completed_outbox_in_write, acknowledge_completed_outbox_tx,
};
pub use pubsub_backing::ensure_xep0060_push_node;
pub(crate) use secrets::PushSecretCipher;
pub use store::DatabasePushServiceStore;
pub use tenancy::{
    FirstPartyPushServices, PushCredentials, PushServiceDirectory, PushServices,
    PushTenantIdentities, PushTenantIdentity,
};
pub use tenant_providers::{
    FilePushCredentialLoader, PushCredentialLoader, TenantPushConfigError, TenantPushDelivery,
};
pub(crate) use types::{CanonicalNotificationTerminalProof, PushQueueAcceptanceError};
pub use types::{
    PushDeliveryAttempt, PushDevicePlatform, PushDeviceRegistration, PushFanoutResult,
    PushPublishJob, PushPublishJobEnqueue, PushServiceDevice, PushServiceNode,
};
