//! The metric-attribute allowlist (the cardinality budget's teeth).
//!
//! Every metric attribute is a closed enum here implementing the
//! sealed [`MetricAttribute`] trait. The macros in
//! [`crate::telemetry`] accept only these types, so an unbounded
//! value — a JID, a room JID, a stream id, a message id, user input —
//! cannot become a metric attribute by construction. Adding a new
//! attribute key or value means editing this file, where review can
//! hold the cardinality line.
//! [`crate::metrics`] is a documented pre-existing exception pending migration under #1330.

use opentelemetry::KeyValue;

use crate::ingress::IngressEffectKind;

mod sealed {
    pub trait Sealed {}
}

/// `condition` — the RFC 6120 §8.3.3 defined stanza-error conditions,
/// reusing the crate's existing typed enum (its `as_str()` already
/// yields the hyphenated wire names). Re-exported here so metric call
/// sites can name it through the allowlist module.
pub use crate::error::StanzaErrorCondition;

#[cfg(test)]
mod tests {
    use super::{
        ClientCallEndReason, ClientCallPlatform, ClientCallSetupOutcome, MessageKind,
        MetricAttribute,
    };
    use crate::ingress::{IngressEffectIntent, IngressEffectKind};
    use waddle_xmpp_core::waddle_call_lifecycle::{
        CallClientPlatform, CallEndReason, CallLifecycleKind, CallSetupOutcome,
    };

    #[test]
    fn client_call_attributes_cover_the_wire_vocabulary() {
        assert_eq!(
            CallClientPlatform::ALL.map(ClientCallPlatform::from),
            ClientCallPlatform::ALL
        );
        assert_eq!(
            CallSetupOutcome::ALL.map(ClientCallSetupOutcome::from),
            ClientCallSetupOutcome::ALL
        );
        assert_eq!(
            CallEndReason::ALL.map(ClientCallEndReason::from),
            ClientCallEndReason::ALL
        );
        assert_eq!(
            CallLifecycleKind::ALL.map(MessageKind::from),
            [MessageKind::Dm, MessageKind::Muc]
        );
        assert_eq!(
            ClientCallEndReason::ALL.map(|reason| reason.value()),
            ["hangup", "peer_left", "error", "reconnect_exhausted"]
        );
    }

    #[test]
    fn ingress_effect_kind_labels_match_storage_kind_names() {
        assert_eq!(
            IngressEffectKind::ALL.len(),
            IngressEffectIntent::storage_kind_names().len()
        );
        for kind in IngressEffectKind::ALL {
            assert_eq!(kind.key(), "kind");
            assert_eq!(
                IngressEffectIntent::storage_kind_names()
                    .iter()
                    .find(|(tag, _)| *tag == kind.storage_tag())
                    .map(|(_, name)| *name),
                Some(kind.value()),
                "{kind:?}",
            );
        }
    }
}

mod actor;
pub use actor::ActorKind;
pub use actor::ActorStopKind;
mod authority;
mod companion;
mod db;
pub use authority::AccountMutationKind;
pub use authority::AccountOperationOutcome;
pub use authority::ActorLane;
pub use authority::ActorRetirementCause;
pub use authority::ActorTurnEvent;
pub use authority::DestroyCompletionOutcome;
pub use authority::IngressEntryAuthorityKind;
pub use authority::IngressEntryOutcome;
pub use authority::IoExitCause;
pub use authority::IoPump;
pub use authority::KeypairLeaseOutcome;
pub use authority::MailboxRejection;
pub use authority::RelayOutcome;
pub use authority::RemoteDispatchOutcome;
pub use authority::RestrictedStartupStage;
pub use authority::RestrictedStore;
pub use authority::SmEnableOutcome;
pub use companion::SfuLabel;
pub use db::DbPrepareResult;
pub use db::DbRole;
pub use db::DbSite;
pub use db::DbTxOutcome;
mod implementation;
mod s2s;
mod tenant;
pub use implementation::AbuseReportReason;
pub use implementation::AdminOp;
pub use implementation::AuthErrorCode;
pub use implementation::AuthStage;
pub use implementation::BrokerCredentialOp;
pub use implementation::BrokerFenceKind;
pub use implementation::BrokerInferenceOutcome;
pub use implementation::CallControlRateLimitedSurface;
pub use implementation::CallSetupFailureReason;
pub use implementation::CallSignalEvent;
pub use implementation::ClaimOp;
pub use implementation::ClaimResult;
pub use implementation::ClientCallEndReason;
pub use implementation::ClientCallPlatform;
pub use implementation::ClientCallSetupOutcome;
pub use implementation::FenceResult;
pub use implementation::HttpRouteTemplate;
pub use implementation::HttpStatusClass;
pub use implementation::IngressAliasOutcome;
pub use implementation::IngressAppendAuthorizationFailure;
pub use implementation::IngressDecisionClass;
pub use implementation::IngressEffectExecutionPhase;
pub use implementation::IngressGcOutcome;
pub use implementation::IngressMaintenanceOutcome;
pub use implementation::IngressMaintenancePhase;
pub use implementation::IngressReachabilityBlockReason;
pub use implementation::IngressUnrecoverableReason;
pub use implementation::IngressUnresolvedEffectKind;
pub use implementation::Janitor;
pub use implementation::MailboxAcceptanceOutcome;
pub use implementation::MailboxDeliveryOutcome;
pub use implementation::MailboxHintOutcome;
pub use implementation::MentionAudienceCheck;
pub use implementation::MessageKind;
pub use implementation::MetricAttribute;
pub use implementation::MucJoinDenyReason;
pub use implementation::ObserverHistoryTable;
pub use implementation::PushDisposition;
pub use implementation::PushFailureClass;
pub use implementation::PushProvider;
pub use implementation::PushQueue;
pub use implementation::PushRetryReason;
pub use implementation::PushStage;
pub use implementation::PushSuppressReason;
pub use implementation::PushTenantStage;
pub use implementation::RemoteOwnerMirrorOutcome;
pub use implementation::RemoteResourceUpdateOutcome;
pub use implementation::RequestOutcome;
pub use implementation::SessionInitFailureReason;
pub use implementation::SfuDenialReason;
pub use implementation::SmAckOutcome;
pub use implementation::SmDetachedAppendRejectionReason;
pub use implementation::SmEvictionPath;
pub use implementation::SmResumeOutcome;
pub use implementation::SweepOutcome;
pub use implementation::TenantExtensionsFault;
pub use implementation::TenantManifestRejection;
pub use implementation::TenantPurgeOutcome;
pub use implementation::WebhookEventType;
pub use implementation::WebhookOutcome;
pub use s2s::S2sDialbackResult;
pub use s2s::S2sDialbackRole;
pub use s2s::S2sDirection;
pub use s2s::S2sDiscovery;
pub use s2s::S2sOutcome;
pub use s2s::S2sResource;
pub use s2s::S2sStrength;
pub use s2s::S2sTransport;
pub use tenant::set_served_tenants;
pub use tenant::TenantLabel;
pub use tenant::MAX_INTERNED_TENANTS;
pub use tenant::MAX_TENANT_LABELS;
pub use tenant::TENANT_KEY;
