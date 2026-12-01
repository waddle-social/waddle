//! XEP-0198 §4–§5 local UserActor queue identity and durable replay allocation.
//! The full registered-socket detach and failed-receipt recovery sequence is in
//! websocket::tests::keyed_detach_drain::user_actor_keyed_append.
use std::time::Duration;

use kameo::actor::Spawn;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::effects::delivery::{ExternalDeliveryEffect, PeerDeliveryKind};
use waddle_server::ingress::effects::Effect;
use waddle_server::ingress::execute::execute_effects;
use waddle_server::ingress::{
    Deps, ExternalEffect, ExternalOutcome, ImmediateSink, PlanSuppressionPolicy, PlannedEffect,
};
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::registry::{
    ConnectionRegistry, DeliveryKind, RegisterUserResource, UserRegistryActor,
};
use waddle_xmpp::stream_management::{SmKeyedAppendOutcome, StreamManagementState};
use waddle_xmpp::Stanza;

use crate::xep0198_ingress_authority::detached_progress_support;
use crate::xep0198_ingress_authority::ingress_support::IngressFixture;
