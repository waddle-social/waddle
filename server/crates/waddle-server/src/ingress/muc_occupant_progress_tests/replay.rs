use super::{
    build_interpret_deps, commit_submission, execute_effects, plan_broadcast, receipt_key,
    terminalize_if_complete, CreateRoom, DeliveryProgressRepository, DigestContext, DigestInput,
    Duration, EffectReceiptRepository, ExternalDeliveryEffect, ExternalEffect, ImmediateSink,
    IngressEffectIntent, IngressFixture, Join, NormalizedTarget,
};
use crate::ingress::effects;
use crate::ingress_substrate::MessageEnvelope;
use crate::ingress_uow::CanonicalMessageRepository;
use crate::server::routes::interpret::effects::{Effect, PlanEffectDependency};
use crate::server::routes::interpret::DeliveryExecutionContext;
use crate::server::routes::websocket::tests as socket_tests;
use crate::sm_persistence::DatabaseSmPersistence;
use std::sync::Arc;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
use waddle_xmpp::Stanza;
use xmpp_parsers::message::{Lang, MessageType};

#[derive(Clone, Copy)]
enum ReplayCase {
    LiveSubject,
    DetachedSubject,
    RelayBody,
    MissingProvenanceSubject,
}

impl ReplayCase {
    fn subject(self) -> bool {
        !matches!(self, Self::RelayBody)
    }
}
