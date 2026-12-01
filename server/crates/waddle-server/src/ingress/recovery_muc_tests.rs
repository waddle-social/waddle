//! Real room planning followed by maintenance, without client retransmission.
use super::{
    append_count, build_interpret_deps, commit_submission, execute_effects,
    immediate_recovery_budget, pass, retarget, run_maintenance_pass_with_cursor, state_for,
    store_detached, Arc, CanonicalMessageRepository, Duration, Effect, EffectMessageIdentity,
    EffectReceiptRepository, ExternalDeliveryEffect, ExternalEffect, ImmediateSink,
    IngressEffectIntent, IngressFixture, IngressSubmission, MaintenanceBudget, MaintenanceCursor,
    MaintenanceOutcome, NormalizedTarget, PlanSink, RecoveryEnvironment, SmSessionRegistry,
    StateEnvironment, WebSocketState,
};
use super::{Deps, MessageKey};
use crate::ingress::execute::ExternalOutcome;
use crate::ingress::{receipt_key, IngressEffectCapture};
use crate::ingress_uow::DeliveryProgressRepository;
use waddle_xmpp::muc::room_actor::Join;
use waddle_xmpp::muc::room_registry_actor::CreateRoom;
use waddle_xmpp::protocol::OutboundEvent;

use crate::ingress::muc_occupant_progress_tests::stall as stalled_copy;

#[derive(Clone, Copy)]
enum Case {
    Lost,
    Partial,
    Inbox,
    SenderOnly,
    OldEnvelope,
    SubjectPending,
    SubjectReady,
    Unavailable,
    OccupantPm,
}

async fn planned_room(
    f: &IngressFixture,
    state: &WebSocketState,
    case: Case,
    resources: &[jid::FullJid],
) -> IngressSubmission {
    planned_room_with_origin(f, state, case, resources, "muc-recovery").await
}

/// The same planning pass under a caller-chosen XEP-0359 origin id, so one
/// test can commit SEVERAL distinct canonical rows for the same room and the
/// same occupants — the shape one ghost pinning several rows takes (#1803).
async fn planned_room_with_origin(
    f: &IngressFixture,
    state: &WebSocketState,
    case: Case,
    resources: &[jid::FullJid],
    origin: &str,
) -> IngressSubmission {
    let room: jid::BareJid = "recovery@muc.example.com".parse().expect("room");
    let mut submission = f.submission(Some(origin), "frozen original content");
    // Get-or-create: a second obligation for the SAME room reuses the live
    // incarnation, exactly as a second client message would.
    let existing = state
        .deps
        .protocol
        .room_registry
        .ask(waddle_xmpp::muc::room_registry_actor::GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("registry lookup");
    let actor = match existing {
        Some(actor) => actor,
        None => state
            .deps
            .protocol
            .room_registry
            .ask(CreateRoom {
                room_jid: room.clone(),
                waddle_id: "recovery".into(),
                channel_id: "recovery".into(),
                config: Default::default(),
            })
            .await
            .expect("room"),
    };
    for (resource, nick) in resources
        .iter()
        .map(|r| (r, r.node().expect("node").as_str()))
        .chain(std::iter::once((&submission.sender, "romeo")))
    {
        // A reused room already seats these occupants; re-joining them would
        // only collide on the nick.
        if actor
            .ask(waddle_xmpp::muc::room_actor::GetOccupantByJid {
                jid: resource.clone(),
            })
            .await
            .expect("occupancy probe")
            .is_some()
        {
            continue;
        }
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: nick.into(),
                real_jid: resource.clone(),
                role: if matches!(case, Case::SubjectPending | Case::SubjectReady)
                    && resource == &submission.sender
                {
                    waddle_xmpp::Role::Moderator
                } else {
                    waddle_xmpp::Role::Participant
                },
                affiliation: if matches!(case, Case::SubjectPending | Case::SubjectReady)
                    && resource == &submission.sender
                {
                    waddle_xmpp::Affiliation::Owner
                } else {
                    waddle_xmpp::Affiliation::Member
                },
            })
            .await
            .expect("join");
    }
    retarget(
        &mut submission,
        NormalizedTarget::Bare(room.clone()),
        xmpp_parsers::message::MessageType::Groupchat,
    );
    // Archive-free keeps P3's kind-2-only half free of supported siblings.
    let message = &mut submission.plan.sanitized_message;
    if !matches!(case, Case::Partial | Case::Inbox) {
        message.bodies.clear();
    }
    message
        .payloads
        .push(waddle_xmpp::xep::xep0085::build_chat_state_element(
            waddle_xmpp::xep::xep0085::ChatState::Composing,
        ));
    if matches!(case, Case::SubjectPending | Case::SubjectReady) {
        message
            .subjects
            .insert(Default::default(), "frozen subject".into());
    }
    let sink = PlanSink::new();
    let capture = IngressEffectCapture::new();
    let mut deps = build_interpret_deps(state, None);
    deps.inbox_storage = None;
    deps.effects = &sink;
    deps.ingress_effect_capture = Some(capture.clone());
    crate::server::routes::interpret::interpret(
        vec![OutboundEvent::DispatchToRoom {
            room,
            message: Box::new(message.clone()),
        }],
        &deps,
    )
    .await;
    submission.plan.room_canonical_message = sink.room_canonical_message();
    let (effects, execution) = sink.take();
    submission.plan.plan = effects;
    submission.plan.room_execution = execution;
    submission.plan.intents = capture.snapshot().intents;
    if matches!(case, Case::OldEnvelope | Case::SenderOnly) {
        if let crate::ingress::effects::RoomExecutionPath::Local {
            manifest_snapshot, ..
        } = &mut submission.plan.room_execution
        {
            // These cases model pre-fix rows, before original sender delivery
            // authority and immutable canonical room payloads were sealed.
            *manifest_snapshot = None;
        }
    }
    submission
}

/// A maintenance pass whose per-row deadline is `recovery_row` rather than the
/// generous one the rest of these tests run under: the #1803 probe loops are
/// bounded by exactly that deadline, so a test that measures them has to use
/// the production value.
async fn pass_with_row_deadline(
    f: &IngressFixture,
    env: &Arc<dyn RecoveryEnvironment>,
    cursor: &MaintenanceCursor,
    recovery_row: Duration,
) -> MaintenanceOutcome {
    run_maintenance_pass_with_cursor(
        &f.db,
        &f.uow,
        MaintenanceBudget {
            recovery_row,
            ..immediate_recovery_budget()
        },
        cursor,
        Some(env.clone()),
    )
    .await
}

#[path = "recovery_muc_pin_tests.rs"]
mod pin;

#[path = "recovery_departed_tests.rs"]
mod departed;
#[path = "recovery_room_child_contract_tests.rs"]
mod room_child_contract;

#[path = "recovery_ghosts_tests.rs"]
mod ghosts;
