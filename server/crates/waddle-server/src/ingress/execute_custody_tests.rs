//! #1760: settled route progress never owns the last recoverable delivery payload.
use super::{
    execute_effects, terminalize_if_complete, Deps, Duration, EffectReceiptRepository,
    ExternalDeliveryEffect, ExternalOutcome, ImmediateSink, Stanza,
};
use crate::ingress::commit::commit_submission;
use crate::ingress::execute_uow::FAIL_DELIVERY_PROGRESS_TX;
use crate::ingress::test_support::IngressFixture;
use crate::ingress_uow::DeliveryProgressRepository;
use crate::server::routes::interpret::DeliveryExecutionContext;
use std::sync::Arc;
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::{
    IngressCustodyDisposition, SmClaimFence, SmPersistenceStorage,
};
use waddle_xmpp::stream_management::{
    DetachedSession, InMemorySmSessionRegistry, SmSessionRegistry,
};

#[derive(Clone, Copy)]
enum CustodyTransition {
    LiveResume,
    ResumePublicationCrash,
    ConcurrentRetirementQuarantine,
    SettledReplayEviction,
}

async fn retirement_authority(fixture: &IngressFixture) -> crate::ingress::IngressAuthority {
    fixture.authority().await
}
