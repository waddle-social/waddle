use super::{
    append_count, build_interpret_deps, commit_submission, execute_effects, pass, planned_room,
    receipt_key, state_for, store_detached, Arc, CanonicalMessageRepository, Case, Duration,
    EffectMessageIdentity, EffectReceiptRepository, ExternalEffect, ImmediateSink,
    IngressEffectCapture, IngressEffectIntent, IngressFixture, MaintenanceCursor,
    MaintenanceOutcome, OutboundEvent, PlanSink, RecoveryEnvironment, SmSessionRegistry,
    StateEnvironment,
};
use crate::ingress_uow::EffectIntentRepository;
use waddle_xmpp::mam::{MamStorage, SqlxMamStorage};
use waddle_xmpp::muc::pin::PinChangeRequest;
use waddle_xmpp_core::xep0359::StanzaId;

#[derive(Clone, Copy)]
enum PinCase {
    Pending,
    ArchivePending,
    ArchiveFailure,
    Complete,
    MissingPayload,
}
