//! Durable rediscovery distinguishes an interrupted claim from offered custody.

use super::{
    bare, transient_row, DatabasePendingDeliveryStorage, PendingClaimToken, PendingDeliveryStorage,
    QuotaPolicy, SmSessionId,
};
use waddle_xmpp::pending_delivery::storage::PendingClaim;
