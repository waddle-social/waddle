use super::effects::delivery::PreparedOfflineNotification;
use super::{
    debug, info, warn, BareJid, Deps, FullJidDeliveryOutcome, IngressEffectIntent, Jid,
    MamArchivedMessage, Message, WebSocketState,
};
use crate::ingress::RecoveryPolicyDecision;
use crate::ingress::RecoverySweepOutcome;
use crate::ingress_uow::IngressUowError;
use crate::notification_activity::NoopActivityReader;
use crate::notification_activity::NotificationActivity;
use crate::notification_outbox::DndState;
use crate::notification_outbox::NoopDndReader;
use crate::notification_outbox::NoopRoomPolicy;
use crate::notification_outbox::NotificationCandidateInsertOutcome;
use crate::notification_outbox::NotificationClass;
use crate::notification_outbox::PushEvalCaches;
use crate::notification_outbox::PushEvalDeps;
use crate::notification_outbox::PushEvalStage;
use crate::notification_outbox::RoomPolicyCacheEntry;
use crate::notification_outbox::T1PushDispatchOutcome;
use crate::notification_outbox::DEFAULT_ACTIVE_MENTION_TTL_SECONDS;
use std::collections::BTreeMap;
use waddle_xmpp::telemetry::attributes::PushSuppressReason;

pub(super) async fn queue_offline_delivery(
    deps: &Deps<'_>,
    recipient: BareJid,
    payload: waddle_xmpp::pending_delivery::PendingPayload,
    original_receipt_at: chrono::DateTime<chrono::Utc>,
    original_message: Box<Message>,
) {
    let row = waddle_xmpp::pending_delivery::PendingRow {
        id: waddle_xmpp::pending_delivery::PendingRowId::fresh(),
        recipient,
        original_receipt_at,
        payload,
        flushed_in_session: None,
        outbound_sequence: None,
    };
    apply_offline_delivery_row(deps, row, original_message).await;
}

/// The selected recipient pass owns one call or missed-call candidate for all resources.
pub(super) async fn prepare_live_call_notification(
    deps: &Deps<'_>,
    recipient: &BareJid,
    message: &Message,
) {
    if !matches!(
        crate::notification_outbox::direct_message_intrinsics(message, recipient).0,
        crate::notification_outbox::NotificationClass::Call
            | crate::notification_outbox::NotificationClass::MissedCall
    ) {
        return;
    }
    let by = Jid::from(recipient.clone());
    let Some(id) = waddle_xmpp::xep::extract_stanza_id_by(message, &by) else {
        return;
    };
    let archive_stanza_id = waddle_xmpp_core::xep0359::StanzaId::new(id, by);
    // Canonicalization stamps even transient messages. Require the recipient's
    // captured archive write, not just a stamp that may name no MAM row.
    let archived_at = deps.ingress_effect_capture.as_ref().and_then(|capture| {
        capture
            .snapshot()
            .intents
            .iter()
            .find_map(|intent| match intent {
                IngressEffectIntent::ArchiveAuthoritative {
                    archive,
                    stanza_id,
                    archived_at,
                    ..
                } if archive == recipient && stanza_id == &archive_stanza_id => Some(*archived_at),
                _ => None,
            })
    });
    let Some(archived_at) = archived_at else {
        return;
    };
    let received_at = deps
        .ingress_append_context
        .as_ref()
        .and_then(|context| context.received_at)
        .unwrap_or(archived_at);
    match prepare_offline_notification(
        deps,
        recipient,
        Some(&archive_stanza_id),
        message,
        received_at,
    )
    .await
    {
        PreparedOfflineNotification::Prepared(candidate) => {
            deps.capture_intent(IngressEffectIntent::NotificationActivityPreview {
                owner: recipient.clone(),
                mutation:
                    waddle_xmpp::ingress::NotificationActivityMutation::NotificationCandidate {
                        conversation: recipient.clone(),
                        archive_stanza_id,
                        outcome: waddle_xmpp::ingress::NotificationCandidateOutcome::Inserted,
                    },
            });
            super::effects::delivery::record(
                deps,
                super::effects::delivery::ExternalDeliveryEffect::NotificationCandidate {
                    candidate,
                },
            );
        }
        PreparedOfflineNotification::Suppressed => {}
        PreparedOfflineNotification::RetryLater => {
            warn!(%recipient, "live call notification preparation failed; no pending row anchors a retry");
            waddle_xmpp::telemetry::reliability::increment_push_live_call_preparation_failed();
        }
    }
}

/// Capture the frozen row and notification obligations for the ingress arm.
pub(super) async fn apply_offline_delivery_row(
    deps: &Deps<'_>,
    row: waddle_xmpp::pending_delivery::PendingRow,
    original_message: Box<Message>,
) {
    let recipient = row.recipient.clone();
    let payload = &row.payload;
    // XEP-0160 §3 step 2/4 — persist for later delivery.
    // The classifier and OfflineDeliveryHandler have already
    // applied XEP-0160 §4 type rules and the XEP-0334 hint
    // matrix; here we capture the row for transactional execution.
    let Some(_) = deps.pending_of(&recipient) else {
        warn!(
            recipient = %recipient,
            "QueueOfflineDelivery emitted but pending_delivery_storage is not wired; \
             dropping (test fixture or unwired deployment)"
        );
        return;
    };
    let notification_archive_stanza_id = match payload {
        waddle_xmpp::pending_delivery::PendingPayload::Archived(stanza_id) => {
            Some(stanza_id.clone())
        }
        waddle_xmpp::pending_delivery::PendingPayload::Transient(_) => None,
    };
    let row_id = row.id.clone();
    let pending_delivery_mutation = match payload {
        waddle_xmpp::pending_delivery::PendingPayload::Archived(archive_stanza_id) => {
            waddle_xmpp::ingress::PendingDeliveryMutation::Archived {
                recipient: recipient.clone(),
                row_id: row_id.clone(),
                archive_stanza_id: archive_stanza_id.clone(),
            }
        }
        waddle_xmpp::pending_delivery::PendingPayload::Transient(_) => {
            waddle_xmpp::ingress::PendingDeliveryMutation::Transient {
                recipient: recipient.clone(),
                row_id: row_id.clone(),
            }
        }
    };
    let prepared_notification = prepare_offline_notification(
        deps,
        &recipient,
        notification_archive_stanza_id.as_ref(),
        &original_message,
        row.original_receipt_at,
    )
    .await;
    if matches!(
        &prepared_notification,
        PreparedOfflineNotification::Prepared(_)
    ) {
        if let Some(archive_stanza_id) = notification_archive_stanza_id.as_ref() {
            deps.capture_intent(IngressEffectIntent::NotificationActivityPreview {
                owner: recipient.clone(),
                mutation:
                    waddle_xmpp::ingress::NotificationActivityMutation::NotificationCandidate {
                        conversation: recipient.clone(),
                        archive_stanza_id: archive_stanza_id.clone(),
                        outcome: waddle_xmpp::ingress::NotificationCandidateOutcome::Inserted,
                    },
            });
        }
    }
    deps.capture_intent(IngressEffectIntent::PendingDelivery {
        mutation: pending_delivery_mutation,
    });
    if let Some(archive_stanza_id) = notification_archive_stanza_id.filter(|_| {
        !matches!(
            prepared_notification,
            PreparedOfflineNotification::RetryLater
        )
    }) {
        deps.capture_intent(IngressEffectIntent::NotificationActivityPreview {
            owner: recipient.clone(),
            mutation: waddle_xmpp::ingress::NotificationActivityMutation::OfflineDelivery {
                conversation: recipient,
                archive_stanza_id,
            },
        });
    }
    super::effects::delivery::record(
        deps,
        super::effects::delivery::ExternalDeliveryEffect::QueueOfflineDelivery {
            prepared_notification,
            row,
            original_message,
        },
    );
}

/// Emit the XEP-0160 queue-full error after the settlement transaction ends.
pub(crate) async fn bounce_offline_quota(
    deps: &Deps<'_>,
    recipient: &BareJid,
    original_message: &Message,
) {
    // A message from a remote sender is never answered, so that its sender
    // cannot tell an offline account from any other (gate G18).
    if deps.is_remote_sender(original_message) {
        debug!(recipient = %recipient, "offline quota exceeded for a remote sender's message; dropped unanswered");
        return;
    }
    waddle_xmpp::telemetry::reliability::increment_pending_delivery_quota_exceeded();
    // XEP-0160 §3 step 3 + RFC 6120 §8.3 — return a
    // typed `<service-unavailable/>` bounce that
    // echoes the original payload (RFC 6120 §8.3.4
    // convention).
    //
    // **Known partial inconsistency**: ArchiveHandler
    // runs earlier in the chain than
    // OfflineDeliveryHandler, so by the time we get
    // here the message is already in MAM. Sender
    // sees `<service-unavailable/>` while the
    // recipient can still pull the message from MAM
    // catch-up on next reconnect — i.e. the bounce
    // is for the *live-delivery* obligation, not
    // for archival visibility.
    //
    // This matches every existing reference XMPP
    // server (Prosody, ejabberd) and is consistent
    // with XEP-0160 §3 step 3's narrow scope
    // ("offline message queue is full"). The
    // alternative — un-archiving on quota — would
    // race with concurrent MAM queries and break
    // XEP-0313's monotonic-archive invariant.
    let error = offline_quota_error();
    let bounce =
        waddle_xmpp::protocol::handlers::errors::message_error_reply(original_message, error);
    let sender_jid = match bounce.to.clone() {
        Some(j) => j,
        None => {
            warn!(
                recipient = %recipient,
                "bounce target JID missing; dropping bounce"
            );
            return;
        }
    };
    let bounce_stanza = waddle_xmpp::Stanza::Message(bounce);
    // Route through the owner-aware direct-frame path: under clustering the
    // sender's socket may live on another replica (the recovery pass runs on
    // whichever node holds the canonical lock), and a registered remote
    // resource is reached through its owner rather than dropped.
    let mut delivered = false;
    let resources = match sender_jid.clone().try_into_full() {
        Ok(full) => vec![full],
        Err(bare) => {
            crate::server::routes::interpret::recipient_selection::live_resources(deps, &bare).await
        }
    };
    for full in resources {
        match super::deliver_direct_to_full_with_registered_remote(deps, &full, &bounce_stanza)
            .await
        {
            FullJidDeliveryOutcome::Delivered | FullJidDeliveryOutcome::QueuedDetached => {
                delivered = true;
            }
            // Confirmed that no actor or detached session attempted a send:
            // sockets registered only in the connection registry (no user actor
            // mirror) keep receiving the bounce exactly as before.
            FullJidDeliveryOutcome::Unavailable => {
                if matches!(
                    deps.connection_registry
                        .send_to(&full, bounce_stanza.clone())
                        .await,
                    waddle_xmpp::registry::SendResult::Sent
                ) {
                    delivered = true;
                }
            }
            // An ambiguous drop may already have enqueued the frame on the very
            // connection the registry would reach; never send it twice.
            _ => {}
        }
    }
    if delivered {
        warn!(
            recipient = %recipient,
            sender = %sender_jid,
            "pending_delivery quota exceeded — bounced \
             <service-unavailable/> to sender per XEP-0160 §3 step 3"
        );
    } else {
        // Sender is remote (cross-domain) or has no
        // resources currently bound. S2S routing of
        // the bounce is out of scope today; surface
        // the conformance gap loudly so it shows up
        // in deployment logs.
        warn!(
            recipient = %recipient,
            sender = %sender_jid,
            "pending_delivery quota exceeded but \
             <service-unavailable/> bounce was not \
             deliverable (remote sender or no bound \
             resource) — XEP-0160 §3 step 3 \
             conformance gap until s2s lands"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationCandidateQueueOutcome {
    Completed,
    CanonicalCompleted,
    Inserted,
    Duplicate,
    RetryLater,
}

async fn enqueue_xep0357_notification_candidate_from_committed_archive(
    state: &WebSocketState,
    recipient: &BareJid,
    archive_stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
    received_at: chrono::DateTime<chrono::Utc>,
) -> NotificationCandidateQueueOutcome {
    let archive_bare = archive_stanza_id.by.to_bare();
    let archived = match state
        .mam_storage_of(&archive_bare)
        .get_message_by_archive_or_stanza_id(&archive_bare, archive_stanza_id.as_str())
        .await
    {
        Ok(Some(archived)) => archived,
        Ok(None) => {
            warn!(
                recipient = %recipient,
                stanza_id = %archive_stanza_id,
                "XEP-0357 notification candidate skipped because committed MAM row is missing"
            );
            return NotificationCandidateQueueOutcome::Completed;
        }
        Err(error) => {
            warn!(
                recipient = %recipient,
                stanza_id = %archive_stanza_id,
                error = %error,
                "XEP-0357 notification candidate could not load committed MAM row"
            );
            return NotificationCandidateQueueOutcome::RetryLater;
        }
    };
    let parsed_original_message =
        super::archive_lookup::parse_archived_message_xml(archived.stanza_xml.as_deref());
    let Some(sender_jid) = notification_sender_jid(&archived, parsed_original_message.as_ref())
    else {
        warn!(
            recipient = %recipient,
            stanza_id = %archive_stanza_id,
            archive_sender = %archived.from,
            "XEP-0357 notification candidate skipped because exact sender resource provenance is unavailable"
        );
        return NotificationCandidateQueueOutcome::Completed;
    };
    let sender = sender_jid.to_bare();
    let original_message = parsed_original_message
        .unwrap_or_else(|| super::archive_lookup::fallback_archived_message(&archived));
    enqueue_xep0357_notification_candidate_for_message(
        state,
        recipient,
        &sender,
        &sender_jid,
        archive_stanza_id,
        &original_message,
        received_at,
    )
    .await
}

async fn recover_canonical_pending_notification(
    state: &WebSocketState,
    ingress: &crate::ingress::IngressAuthority,
    row: &waddle_xmpp::pending_delivery::PendingRow,
) -> NotificationCandidateQueueOutcome {
    let recovered = async {
        let preparation = ingress.prepare_pending_notification_recovery(row).await?;
        let crate::ingress_uow::PendingNotificationPreparation::Ready(preparation) = preparation
        else {
            return Ok(RecoverySweepOutcome::CanonicalGone);
        };
        let waddle_xmpp::pending_delivery::PendingPayload::Archived(stamp) = &row.payload else {
            return Err(IngressUowError::EffectIntentConflict);
        };
        let message = preparation.envelope().message();
        let sender = message
            .from
            .as_ref()
            .ok_or(IngressUowError::EffectIntentConflict)?;
        let prepared = prepare_notification_candidate_for_message(
            state,
            &row.recipient,
            &sender.to_bare(),
            sender,
            stamp,
            message,
            row.original_receipt_at,
        )
        .await;
        let policy = match prepared {
            PreparedOfflineNotification::Prepared(candidate) => {
                RecoveryPolicyDecision::Deliver(candidate)
            }
            PreparedOfflineNotification::Suppressed => RecoveryPolicyDecision::Suppressed,
            PreparedOfflineNotification::RetryLater => RecoveryPolicyDecision::RetryLater,
        };
        ingress
            .settle_pending_notification_recovery(&preparation, policy)
            .await
    }
    .await;
    match recovered {
        Ok(
            RecoverySweepOutcome::Completed
            | RecoverySweepOutcome::CanonicalGone
            | RecoverySweepOutcome::Missing,
        ) => NotificationCandidateQueueOutcome::CanonicalCompleted,
        Ok(RecoverySweepOutcome::Pending) => NotificationCandidateQueueOutcome::RetryLater,
        Err(error) => {
            warn!(recipient = %row.recipient, %error, "canonical pending notification recovery deferred");
            NotificationCandidateQueueOutcome::RetryLater
        }
    }
}

fn notification_sender_jid(
    archived: &MamArchivedMessage,
    original_message: Option<&Message>,
) -> Option<Jid> {
    if let Some(from) = original_message.and_then(|message| message.from.clone()) {
        if let Some(_resource) = from.resource() {
            if archived.from.resource().is_some() {
                if from == archived.from {
                    return Some(from);
                }
            } else if from.to_bare() == archived.from.to_bare() {
                return Some(from);
            }
        }
        warn!(
            archive_sender = %archived.from,
            stanza_sender = %from,
            "Archived stanza XML sender conflicted with MAM row sender; skipping push candidate"
        );
        return None;
    }

    if archived.from.resource().is_some() {
        Some(archived.from.clone())
    } else {
        None
    }
}

async fn enqueue_xep0357_notification_candidate_for_message(
    state: &WebSocketState,
    recipient: &BareJid,
    sender: &BareJid,
    sender_jid: &Jid,
    archive_stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
    original_message: &Message,
    received_at: chrono::DateTime<chrono::Utc>,
) -> NotificationCandidateQueueOutcome {
    let prepared = prepare_notification_candidate_for_message(
        state,
        recipient,
        sender,
        sender_jid,
        archive_stanza_id,
        original_message,
        received_at,
    )
    .await;
    insert_prepared_notification(Some(state), prepared).await
}

async fn prepare_notification_candidate_for_message(
    state: &WebSocketState,
    recipient: &BareJid,
    sender: &BareJid,
    sender_jid: &Jid,
    archive_stanza_id: &waddle_xmpp_core::xep0359::StanzaId,
    original_message: &Message,
    received_at: chrono::DateTime<chrono::Utc>,
) -> PreparedOfflineNotification {
    let retract = original_message
        .bodies
        .is_empty()
        .then(|| waddle_xmpp::xep::xep0353::jmi_retract(original_message))
        .flatten();
    if let Some(sid) = retract {
        match state
            .deps
            .protocol
            .notification_outbox
            .has_recent_call_candidate(recipient, sender, &sid, received_at)
            .await
        {
            Ok(true) => {}
            Ok(false) => return PreparedOfflineNotification::Suppressed,
            Err(error) => {
                warn!(%recipient, %sender, %error, "missed-call evidence lookup failed; deferring candidate");
                return PreparedOfflineNotification::RetryLater;
            }
        }
        match crate::notification_outbox::call_outcome_recorded(
            state.mam_storage_of(recipient).as_ref(),
            recipient,
            sender,
            &sid,
            // The eligible invitation can predate this retract by the full
            // missed-call window; include its preceding 60 seconds of
            // evidence, and a minute after for archive clock skew.
            (received_at
                - chrono::Duration::seconds(
                    crate::notification_outbox::MISSED_CALL_WINDOW_SECONDS + 60,
                ))..(received_at + chrono::Duration::seconds(60)),
            crate::notification_outbox::OutcomeAuthor::Callee,
        )
        .await
        {
            Ok(false) => {}
            Ok(true) => return PreparedOfflineNotification::Suppressed,
            Err(error) => {
                warn!(%recipient, %sender, %error, "callee call-outcome lookup failed; deferring candidate");
                return PreparedOfflineNotification::RetryLater;
            }
        }
    } else if waddle_xmpp::xep::xep0353::is_bodyless_jmi_signal(original_message) {
        return PreparedOfflineNotification::Suppressed;
    }
    let candidate = match crate::notification_outbox::direct_candidate_from_envelope(
        original_message,
        recipient,
        sender_jid,
        archive_stanza_id,
    ) {
        Ok(candidate) => candidate,
        Err(error) if error.is_not_notifiable() => {
            debug!(
                recipient = %recipient,
                sender = %sender,
                error = %error,
                "XEP-0357 notification candidate skipped"
            );
            return PreparedOfflineNotification::Suppressed;
        }
        Err(error) => {
            warn!(
                recipient = %recipient,
                sender = %sender,
                error = %error,
                "XEP-0357 notification candidate rejected"
            );
            return PreparedOfflineNotification::Suppressed;
        }
    };
    // T0 push-gate evaluation — compliance: suppressed
    // outcomes leave no row in `notification_candidates`. The same
    // typed evaluator runs again at T1 inside
    // `drain_pending_candidates_into_outbox` as a race-window guard.
    // DM evaluation never consults `room_policy`, so the no-op
    // adapter is sufficient here; the per-call cache is a fresh empty
    // map (one-shot eval).
    let room_policy = NoopRoomPolicy;
    let mut room_policy_cache = BTreeMap::<BareJid, RoomPolicyCacheEntry>::new();
    let dnd_reader = NoopDndReader;
    let mut dnd_cache = BTreeMap::<BareJid, DndState>::new();
    // T0 emission does NOT consult the activity reader — XEP-0513
    // `<active/>` is a T1-only gate (current activity is a T1 read
    // per the recipient-state contract). The `NoopActivityReader` is
    // wired only to satisfy the typed signature; it would never be
    // dispatched into at T0Emit even if the candidate class were
    // `ActiveChannelMention`.
    let activity_reader = NoopActivityReader;
    let mut activity_cache = BTreeMap::<(BareJid, BareJid), Option<NotificationActivity>>::new();
    let eval_deps = PushEvalDeps {
        settings_projection: state
            .deps
            .protocol
            .notification_settings_projection
            .as_ref(),
        room_policy: &room_policy,
        dnd_reader: &dnd_reader,
        activity_reader: &activity_reader,
        // T0 emission deliberately skips the XEP-0513 `<active/>`
        // filter (current activity is a T1 read), so the TTL is never
        // consulted here. Avoid the per-call env-var read by passing
        // the default-in-ms as a typed placeholder; T1 (which DOES
        // consult the TTL) reads the env-driven value at the drain
        // site (Copilot review on PR #731).
        active_mention_ttl_ms: (DEFAULT_ACTIVE_MENTION_TTL_SECONDS as i64) * 1_000,
    };
    let mut eval_caches = PushEvalCaches {
        room_policy: &mut room_policy_cache,
        dnd: &mut dnd_cache,
        activity: &mut activity_cache,
    };
    let outcome = match crate::notification_outbox::evaluate_push_gate_at_dispatch(
        PushEvalStage::T0Emit,
        eval_deps,
        &candidate,
        &mut eval_caches,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            warn!(
                recipient = %recipient,
                sender = %sender,
                error = ?error,
                "push gate evaluation failed at T0; deferring offline-delivery DM candidate"
            );
            return PreparedOfflineNotification::RetryLater;
        }
    };
    match outcome {
        crate::notification_outbox::T1PushDispatchOutcome::Deliver { .. } => {}
        crate::notification_outbox::T1PushDispatchOutcome::Suppressed { reason } => {
            info!(
                recipient = %candidate.recipient_bare_jid(),
                conversation = %candidate.conversation_jid(),
                sender = %sender,
                notification_class = candidate.class().as_db_value(),
                push_stage = "suppressed",
                suppression_reason = reason.as_db_value(),
                "T0 push gate suppressed XEP-0357 DM candidate; no candidate row persisted"
            );
            waddle_xmpp::telemetry::reliability::increment_push_suppressed(
                reason.telemetry_reason(),
            );
            return PreparedOfflineNotification::Suppressed;
        }
        T1PushDispatchOutcome::DeferUnknownRoomPolicy => {
            // DM evaluation does not consult room_policy, so this is
            // a structural invariant violation. Fail-loud and retry.
            warn!(
                recipient = %recipient,
                sender = %sender,
                "XEP-0492 evaluator returned DeferUnknownRoomPolicy for a DM candidate; \
                 this is structurally impossible — retrying"
            );
            return PreparedOfflineNotification::RetryLater;
        }
    }
    if candidate.class() == NotificationClass::Call {
        match state
            .deps
            .protocol
            .notification_outbox
            .call_push_rate_limited(recipient, sender, archive_stanza_id, received_at)
            .await
        {
            Ok(false) => {}
            Ok(true) => {
                let reason = PushSuppressReason::WaddleCallRateLimit;
                info!(
                    recipient = %candidate.recipient_bare_jid(),
                    conversation = %candidate.conversation_jid(),
                    sender = %sender,
                    notification_class = candidate.class().as_db_value(),
                    push_stage = "suppressed",
                    suppression_reason = reason.as_str(),
                    "call push rate limit suppressed XEP-0357 candidate; no candidate row persisted"
                );
                waddle_xmpp::telemetry::reliability::increment_push_suppressed(reason);
                return PreparedOfflineNotification::Suppressed;
            }
            Err(error) => {
                warn!(
                    recipient = %recipient,
                    sender = %sender,
                    error = ?error,
                    "call push rate limit lookup failed; deferring candidate"
                );
                return PreparedOfflineNotification::RetryLater;
            }
        }
    }
    PreparedOfflineNotification::Prepared(Box::new(candidate))
}

async fn insert_prepared_notification(
    state: Option<&WebSocketState>,
    prepared: PreparedOfflineNotification,
) -> NotificationCandidateQueueOutcome {
    let candidate = match prepared {
        PreparedOfflineNotification::Prepared(candidate) => candidate,
        PreparedOfflineNotification::Suppressed => {
            return NotificationCandidateQueueOutcome::Completed;
        }
        PreparedOfflineNotification::RetryLater => {
            return NotificationCandidateQueueOutcome::RetryLater;
        }
    };
    let Some(state) = state else {
        return NotificationCandidateQueueOutcome::RetryLater;
    };
    match state
        .deps
        .protocol
        .notification_outbox
        .insert_candidate(&candidate)
        .await
    {
        Ok(NotificationCandidateInsertOutcome::Inserted) => {
            info!(
                stanza_id = candidate.archive_stanza_id().id.as_str(),
                notification_class = candidate.class().as_db_value(),
                "notification candidate recorded"
            );
            NotificationCandidateQueueOutcome::Inserted
        }
        Ok(NotificationCandidateInsertOutcome::Duplicate) => {
            NotificationCandidateQueueOutcome::Duplicate
        }
        Err(error) => {
            warn!(recipient = %candidate.recipient_bare_jid(), %error,
                "XEP-0357 notification candidate insert failed");
            NotificationCandidateQueueOutcome::RetryLater
        }
    }
}

async fn prepare_offline_notification(
    deps: &Deps<'_>,
    recipient: &BareJid,
    archive_stanza_id: Option<&waddle_xmpp_core::xep0359::StanzaId>,
    message: &Message,
    received_at: chrono::DateTime<chrono::Utc>,
) -> PreparedOfflineNotification {
    let Some(archive_stanza_id) = archive_stanza_id else {
        return PreparedOfflineNotification::Suppressed;
    };
    let Some(state) = deps.web_socket_state else {
        return PreparedOfflineNotification::RetryLater;
    };
    let Some(sender_jid) = message
        .from
        .as_ref()
        .filter(|sender| sender.resource().is_some())
    else {
        return PreparedOfflineNotification::Suppressed;
    };
    prepare_notification_candidate_for_message(
        state,
        recipient,
        &sender_jid.to_bare(),
        sender_jid,
        archive_stanza_id,
        message,
        received_at,
    )
    .await
}

async fn mark_pending_notification_outboxed(
    storage: &dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage,
    row_id: &waddle_xmpp::pending_delivery::PendingRowId,
    recipient: &BareJid,
) -> bool {
    match storage.mark_notification_outboxed(row_id).await {
        Ok(_) => true,
        Err(error) => {
            warn!(
                recipient = %recipient,
                row_id = %row_id,
                error = %error,
                "pending_delivery notification outbox marker write failed; janitor will retry"
            );
            false
        }
    }
}

#[cfg(test)]
pub(crate) async fn reconcile_xep0357_notification_candidates(
    state: &WebSocketState,
    batch_size: usize,
) -> usize {
    reconcile_xep0357_notification_candidates_for_sweep(
        state,
        batch_size,
        &mut PendingNotificationRecoveryCursor::default(),
    )
    .await
    .completed
}

/// Progress through one finite inventory lap of one tenant's pending rows.
/// Failures retain custody and are retried on the next lap; new arrivals
/// cannot extend the current ceiling.
#[derive(Debug, Default)]
struct StoragePendingCursor {
    after: Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
    through: Option<waddle_xmpp::pending_delivery::storage::PendingNotificationRecoveryOrdinal>,
}

/// One lap cursor per served tenant: ordinals belong to a storage, so each
/// tenant's pending rows keep their own.
#[derive(Debug, Default)]
pub(crate) struct PendingNotificationRecoveryCursor {
    tenants:
        std::collections::HashMap<waddle_broker_core::identity::TenantId, StoragePendingCursor>,
}

pub(crate) async fn reconcile_xep0357_notification_candidates_for_sweep(
    state: &WebSocketState,
    batch_size: usize,
    cursor: &mut PendingNotificationRecoveryCursor,
) -> super::NotificationRecoverySweepOutcome {
    let mut total = super::NotificationRecoverySweepOutcome::default();
    for (tenant_id, storage) in crate::server::tenant_sweeps::served_pending_storages(state) {
        let mut tenant_cursor = cursor.tenants.remove(&tenant_id).unwrap_or_default();
        // The tenant's own authority recovers its canonical rows (ADR-0022).
        let ingress = state.ingress_for(
            &state
                .tenant_by_id(&tenant_id)
                .unwrap_or_else(|| state.default_tenant()),
        );
        let outcome = reconcile_xep0357_pending_storage(
            state,
            &ingress,
            storage.as_ref(),
            batch_size,
            &mut tenant_cursor,
        )
        .await;
        cursor.tenants.insert(tenant_id, tenant_cursor);
        total.completed += outcome.completed;
        total.had_failure |= outcome.had_failure;
    }
    total
}

async fn reconcile_xep0357_pending_storage(
    state: &WebSocketState,
    ingress: &crate::ingress::IngressAuthority,
    pending_storage: &dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage,
    batch_size: usize,
    cursor: &mut StoragePendingCursor,
) -> super::NotificationRecoverySweepOutcome {
    let batch_size = batch_size.clamp(1, 1_000);
    if cursor.through.is_none() {
        match pending_storage.notification_recovery_high_water().await {
            Ok(Some(through)) => cursor.through = Some(through),
            Ok(None) => return super::NotificationRecoverySweepOutcome::default(),
            Err(error) => {
                warn!(%error, "XEP-0357 notification recovery could not capture pending inventory ceiling");
                return super::NotificationRecoverySweepOutcome {
                    completed: 0,
                    had_failure: true,
                };
            }
        }
    }
    let rows = match pending_storage
        .list_unoutboxed_archived_after(cursor.after, cursor.through, batch_size)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            warn!(
                error = %error,
                "XEP-0357 notification candidate recovery could not read pending_delivery rows"
            );
            return super::NotificationRecoverySweepOutcome {
                completed: 0,
                had_failure: true,
            };
        }
    };
    let at_end = rows.len() < batch_size
        || rows
            .last()
            .is_some_and(|entry| cursor.through == Some(entry.ordinal));
    let mut completed = 0usize;
    let mut had_failure = false;
    for entry in rows {
        // Advance before awaited recovery, including failed rows. Cancellation
        // retains progress; the next finite lap revisits unresolved custody.
        cursor.after = Some(entry.ordinal);
        let row = entry.row;
        let waddle_xmpp::pending_delivery::PendingPayload::Archived(archive_stanza_id) =
            &row.payload
        else {
            continue;
        };
        let outcome = match pending_storage.notification_custody_mode() {
            waddle_xmpp::pending_delivery::storage::PendingNotificationCustodyMode::CanonicalRequired => recover_canonical_pending_notification(state, ingress, &row).await,
            waddle_xmpp::pending_delivery::storage::PendingNotificationCustodyMode::NoncanonicalMemory => enqueue_xep0357_notification_candidate_from_committed_archive(state, &row.recipient, archive_stanza_id, row.original_receipt_at).await,
        };
        match outcome {
            NotificationCandidateQueueOutcome::CanonicalCompleted => completed += 1,
            NotificationCandidateQueueOutcome::Completed
            | NotificationCandidateQueueOutcome::Inserted
            | NotificationCandidateQueueOutcome::Duplicate => {
                if !mark_pending_notification_outboxed(pending_storage, &row.id, &row.recipient)
                    .await
                {
                    had_failure = true;
                }
                completed += 1;
            }
            NotificationCandidateQueueOutcome::RetryLater => had_failure = true,
        }
    }
    if at_end {
        *cursor = StoragePendingCursor::default();
    }
    super::NotificationRecoverySweepOutcome {
        completed,
        had_failure,
    }
}

/// XEP-0160 refusal shared by the registry bounce and host transport.
pub(crate) fn offline_quota_error() -> xmpp_parsers::stanza_error::StanzaError {
    xmpp_parsers::stanza_error::StanzaError::new(
        xmpp_parsers::stanza_error::ErrorType::Cancel,
        xmpp_parsers::stanza_error::DefinedCondition::ServiceUnavailable,
        "en",
        "Recipient's offline message queue is full",
    )
}

#[cfg(test)]
#[path = "offline_delivery_recovery_tests.rs"]
mod recovery_tests;
