#[cfg(feature = "clustering")]
use super::resource_constraint_error;
#[cfg(feature = "clustering")]
use super::DemoteRoomIfExactActor;
#[cfg(any(feature = "clustering", test))]
use super::FullJid;
#[cfg(feature = "clustering")]
use super::OrderedRelayRouteOrigin;
use super::{
    bad_request_error, build_message_error_reply, debug, default_room_pipeline_dispatcher,
    extract_correction_from_message, extract_forum_action, extract_retraction_from_message,
    info_span, interpret_with_depth, item_not_found_error, message_has_framework_envelope,
    parse_managed_room_jid, remove_framework_envelopes, remove_stanza_ids_by, set_thread_id,
    validate_groupchat_rich_targets_of, waddle_id_for_room_jid, warn, BareJid, CheckPermission,
    Deps, ForumAction, GetRoom, GetRoomSnapshot, Instrument, InterpretOutcome, Jid,
    MamArchivedMessage, Message, Object, ObjectType, OccupantSnapshot, OutboundEvent, Permission,
    RetractionKind, RichTargetSender, RoomContext, Stanza, Subject, ToElementString,
    UuidV4Generator, WebSocketState, Xep0359StanzaId, XmppMessageType, DEPLOYMENT_SERVER_ID,
};

#[cfg(feature = "clustering")]
use super::room_routing::{ImmediateRoomRoute, PlannedRoomRoute, RoomMessageRoute};
#[cfg(feature = "clustering")]
use crate::clustering::ordered_relay::MucProxyOrigin;
#[cfg(feature = "clustering")]
use crate::clustering::ordered_relay::OrderedRelayMucProxyKind;
#[cfg(feature = "clustering")]
use crate::ingress::IngressEffectCapture;
use crate::ingress::RoomManifestSnapshot;
use crate::server::routes::websocket::ResolvedPrincipal;
#[cfg(feature = "clustering")]
use waddle_xmpp::ingress::RelayTargetIdentity;
use waddle_xmpp::ingress::{EntityGeneration, IngressEffectIntent};

/// Bind the subject mutation emitted from one frozen room snapshot to
/// that actor incarnation's immutable ownership proof. This is mandatory
/// post-processing before interpretation: the pure protocol chain cannot carry
/// actor state in `RoomContext`, so it emits an unbound event. Bypassing this
/// boundary leaves a durable actor without its exact snapshot fence (or with a
/// different one), which it rejects before applying the mutation.
pub(super) fn bind_room_claim_fence(
    events: &mut [OutboundEvent],
    claim_fence: Option<&waddle_xmpp::muc::RoomClaimFenceContext>,
) {
    for event in events {
        if let OutboundEvent::PersistRoomSubject {
            claim_fence: event_fence @ None,
            ..
        } = event
        {
            *event_fence = claim_fence.cloned();
        }
    }
}

/// Move the one subject-persistence effect emitted by the room chain directly
/// after its archive effect while preserving every other event's order.
///
/// The handler chain itself remains subject-before-archive so an unauthorized
/// XEP-0045 subject change still halts before archival. Reordering only the
/// admitted event batch lets `ArchiveGroupchat` arm ownership-loss,
/// tombstone-hit, or deduplication suppression before the room mutation, while
/// `PersistRoomSubject` still completes before the reflector's
/// `RouteToConnection` effects as required by the ordering contract on that
/// event. The chain emits at most one of each effect for a message.
pub(super) fn order_subject_persistence_after_archive(
    mut events: Vec<OutboundEvent>,
) -> Vec<OutboundEvent> {
    let Some(subject_index) = events
        .iter()
        .position(|event| matches!(event, OutboundEvent::PersistRoomSubject { .. }))
    else {
        return events;
    };
    let Some(archive_index) = events
        .iter()
        .position(|event| matches!(event, OutboundEvent::ArchiveGroupchat { .. }))
    else {
        return events;
    };
    let insertion_index = if subject_index < archive_index {
        archive_index
    } else {
        archive_index + 1
    };
    let subject = events.remove(subject_index);
    events.insert(insertion_index, subject);
    events
}

/// Maximum `check_fenced_fanout` calls per groupchat dispatch (#2046 W1.4):
/// one attempt plus two retries.
#[cfg(feature = "clustering")]
pub(super) const FENCED_FANOUT_CHECK_ATTEMPTS: usize = 3;

/// Pause before each retry of a failed fenced fan-out check, indexed by the
/// attempt that just failed.
#[cfg(feature = "clustering")]
const FENCED_FANOUT_RETRY_BACKOFF: [std::time::Duration; FENCED_FANOUT_CHECK_ATTEMPTS - 1] = [
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(100),
];

/// Wall-clock cap on every fenced fan-out attempt and pause together. The
/// check runs inline in the sending connection's turn, so a database whose
/// pool acquire hangs must not hold that turn for the pool's own timeout.
#[cfg(feature = "clustering")]
pub(super) const FENCED_FANOUT_CHECK_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Result of the bounded fenced fan-out backstop.
#[cfg(feature = "clustering")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FencedFanoutVerdict {
    /// The published claim fence is still held: fan out.
    Serving,
    /// Definitive non-serving result: demote the exact actor and bounce.
    NotServing,
    /// Every attempt failed or the budget elapsed: bounce, never demote.
    Unavailable,
}

/// Run the legacy cache-backed fenced fan-out check with bounded retries.
///
/// At most [`FENCED_FANOUT_CHECK_ATTEMPTS`] calls, separated by
/// [`FENCED_FANOUT_RETRY_BACKOFF`], all inside
/// [`FENCED_FANOUT_CHECK_BUDGET`]. A definitive `Ok` answer returns at once
/// and is never retried; only backend uncertainty (`Err`) or the budget
/// elapsing yields [`FencedFanoutVerdict::Unavailable`]. An attempt cut off
/// by the budget is a standalone fenced `SELECT ... FOR SHARE` with no
/// side effect to undo.
#[cfg(feature = "clustering")]
async fn check_fenced_fanout_bounded(
    store: &dyn waddle_xmpp::muc::MucDurableStore,
    room_jid: &jid::BareJid,
) -> FencedFanoutVerdict {
    let deadline = tokio::time::Instant::now() + FENCED_FANOUT_CHECK_BUDGET;
    for attempt in 1..=FENCED_FANOUT_CHECK_ATTEMPTS {
        match tokio::time::timeout_at(deadline, store.check_fenced_fanout(room_jid)).await {
            Ok(Ok(true)) => return FencedFanoutVerdict::Serving,
            Ok(Ok(false)) => return FencedFanoutVerdict::NotServing,
            Ok(Err(error)) => warn!(
                room = %room_jid,
                attempt,
                max_attempts = FENCED_FANOUT_CHECK_ATTEMPTS,
                %error,
                "DispatchToRoom: fenced ownership check failed (backend unavailable)"
            ),
            Err(_elapsed) => {
                warn!(
                    room = %room_jid,
                    attempt,
                    budget_ms = FENCED_FANOUT_CHECK_BUDGET.as_millis(),
                    "DispatchToRoom: fenced ownership check exceeded its retry budget"
                );
                return FencedFanoutVerdict::Unavailable;
            }
        }
        // No pause follows the final attempt.
        let Some(backoff) = FENCED_FANOUT_RETRY_BACKOFF.get(attempt - 1).copied() else {
            break;
        };
        if tokio::time::Instant::now() + backoff >= deadline {
            break;
        }
        tokio::time::sleep(backoff).await;
    }
    FencedFanoutVerdict::Unavailable
}

pub(super) async fn dispatch_to_room(
    deps: &Deps<'_>,
    room_jid: jid::BareJid,
    incoming: Message,
    recursion_depth: u8,
) -> InterpretOutcome {
    let mut outcome = InterpretOutcome::default();
    let Some(state) = deps.web_socket_state else {
        warn!(
            variant = "DispatchToRoom",
            room = %room_jid,
            "DispatchToRoom: no web_socket_state in Deps; dropping. \
             Production must populate web_socket_state."
        );
        return outcome;
    };
    let Some(room_registry) = deps.room_registry else {
        warn!(
            variant = "DispatchToRoom",
            room = %room_jid,
            "DispatchToRoom: no room_registry in Deps; dropping"
        );
        return outcome;
    };
    let Some(sender_full) = incoming
        .from
        .as_ref()
        .and_then(|jid| jid.clone().try_into_full().ok())
    else {
        warn!(
            room = %room_jid,
            "DispatchToRoom: message.from is missing or not a full JID; dropping"
        );
        return outcome;
    };

    deps.effects.observe_sender(&sender_full);

    #[cfg(feature = "clustering")]
    if deps.effects.is_planning()
        && plan_remote_room(deps, &room_jid, &incoming, &sender_full, &mut outcome).await
    {
        return outcome;
    }

    #[cfg(feature = "clustering")]
    if !deps.effects.is_planning() {
        let route = RoomMessageRoute {
            room: &room_jid,
            message: &incoming,
        };
        if let ImmediateRoomRoute::Decision(decision) = route.execute(deps).await {
            use crate::clustering::route_bridge::{
                MucProxyRouteDecision, OrderedRelayMucProxyOutcome,
            };
            match decision {
                MucProxyRouteDecision::Attempted(attempt) => match attempt.outcome {
                    OrderedRelayMucProxyOutcome::Delivered(replies) => {
                        debug!(room_claim_epoch = ?attempt.room_fence.as_ref().map(|fence| fence.epoch), "remote room delivery settled");
                        if let (Some(capture), Some(relay_target)) =
                            (deps.ingress_effect_capture.as_ref(), attempt.relay_target)
                        {
                            capture_delivered_remote_room_route(capture, &room_jid, relay_target);
                        }
                        // This legacy string-only output cannot carry a per-frame
                        // association. Re-entry to the SM queue defaults to Unknown.
                        for reply in replies {
                            let reply = reply.stanza;
                            match reply.to_element_string() {
                                Ok(xml) => {
                                    // A remote room's delivered response may be an
                                    // authoritative typed message error.  Freeze it only
                                    // after serialization succeeds, just like local
                                    // `SendStanza` replies, so shadow reflects the reply the
                                    // sender actually received.
                                    super::capture_serialized_error_reply(deps, &reply);
                                    outcome.frames.push(xml);
                                }
                                Err(error) => {
                                    warn!(
                                        room = %room_jid,
                                        %error,
                                        "DispatchToRoom: failed to serialize remote MUC reply"
                                    );
                                }
                            }
                        }
                        return outcome;
                    }
                    // Attempted-but-failed AND retryable routing states
                    // (claim lookup/lease trouble, origin claim held
                    // elsewhere) bounce a wait-class retry error. Falling
                    // through to the local registry here would misreport a
                    // healthy REMOTE room as `<item-not-found/>` (review P2
                    // on PR #1277).
                    OrderedRelayMucProxyOutcome::Unavailable
                    | OrderedRelayMucProxyOutcome::Dropped => {
                        push_sender_error_reply(
                            deps,
                            &mut outcome,
                            &incoming,
                            &room_jid,
                            &sender_full,
                            resource_constraint_error(
                                "This room is temporarily unreachable; please retry.",
                            ),
                        );
                        return outcome;
                    }
                    OrderedRelayMucProxyOutcome::PendingFrames { .. }
                    | OrderedRelayMucProxyOutcome::MaybeCommitted
                    | OrderedRelayMucProxyOutcome::JoinMaybeCommitted => {
                        if let (Some(capture), Some(relay_target)) =
                            (deps.ingress_effect_capture.as_ref(), attempt.relay_target)
                        {
                            capture_delivered_remote_room_route(capture, &room_jid, relay_target);
                        }
                        return outcome;
                    }
                },
                MucProxyRouteDecision::RoomClaimUnavailable
                | MucProxyRouteDecision::OriginUnavailable => {
                    push_sender_error_reply(
                        deps,
                        &mut outcome,
                        &incoming,
                        &room_jid,
                        &sender_full,
                        resource_constraint_error(
                            "This room is temporarily unreachable; please retry.",
                        ),
                    );
                    return outcome;
                }
                // The local registry is authoritative: the room claim is
                // owned here, or no claim row exists anywhere (a truly
                // nonexistent/dormant room — the local path bounces
                // `<item-not-found/>` correctly).
                MucProxyRouteDecision::LocalRoom | MucProxyRouteDecision::RoomUnclaimed => {}
            }
        }
    }

    // 1. Prepare the prototype the room gate sees. Enrichment is delayed
    //    until after occupancy / managed-room validation so unauthorized
    //    senders receive the XEP-0045 room error before any Waddle-specific
    //    extension payload checks or extension runtime calls.
    let mut prototype = incoming.clone();
    if prototype.id.is_none() {
        prototype.id = Some(xmpp_parsers::message::Id(uuid::Uuid::new_v4().to_string()));
    }
    prototype.type_ = XmppMessageType::Groupchat;
    // Strip any client-claimed `<stanza-id by='room'/>` so the chain's
    // canonicalize handler stamps the canonical value. Mirrors the
    // legacy `remove_stanza_ids_by` call.
    remove_stanza_ids_by(&mut prototype, &jid::Jid::from(room_jid.clone()));
    // 2. Look up the room actor + snapshot in one round-trip each.
    let room_actor = match room_registry
        .ask(GetRoom {
            room_jid: room_jid.clone(),
        })
        .reply_timeout(std::time::Duration::from_secs(5))
        .await
    {
        Ok(Some(actor)) => actor,
        // XEP-0045 §7.4 (#1263): a groupchat message to a room that does
        // not exist SHOULD be answered with `<item-not-found/>` — never
        // silently dropped. (A dormant/reaped room also has no live
        // occupancy, so the sender could not be an occupant of it.)
        Ok(None) => {
            debug!(
                room = %room_jid,
                "DispatchToRoom: room not registered; bouncing item-not-found"
            );
            push_sender_error_reply(
                deps,
                &mut outcome,
                &incoming,
                &room_jid,
                &sender_full,
                item_not_found_error("Requested room not found."),
            );
            return outcome;
        }
        // Transient lookup failure (#1263): surface an error to the
        // sender instead of silently losing the message.
        Err(error) => {
            warn!(
                room = %room_jid,
                error = ?error,
                "DispatchToRoom: room registry lookup failed; bouncing internal-server-error"
            );
            deps.effects
                .fail_plan(super::effects::PlanFailure::RoomSnapshotUnavailable);
            push_sender_error_reply(
                deps,
                &mut outcome,
                &incoming,
                &room_jid,
                &sender_full,
                room_lookup_internal_error(),
            );
            return outcome;
        }
    };
    let snapshot = match room_actor
        .ask(GetRoomSnapshot {
            sender_jid: sender_full.clone(),
        })
        .reply_timeout(std::time::Duration::from_secs(5))
        .await
    {
        Ok(snapshot) => snapshot,
        // Snapshot failure (#1263): same rule — the sender must learn
        // their message did not reach the room.
        Err(error) => {
            warn!(
                room = %room_jid,
                error = ?error,
                "DispatchToRoom: GetRoomSnapshot failed; bouncing internal-server-error"
            );
            deps.effects
                .fail_plan(super::effects::PlanFailure::RoomSnapshotUnavailable);
            push_sender_error_reply(
                deps,
                &mut outcome,
                &incoming,
                &room_jid,
                &sender_full,
                room_lookup_internal_error(),
            );
            return outcome;
        }
    };
    // The roster below decides whether the sender occupies the room and who
    // receives the message. An actor that took the room's claim without the
    // mailbox poller holds no recorded occupant until the room's durable
    // occupancy is seated, so that is done before the roster is trusted.
    #[cfg(feature = "clustering")]
    let snapshot = match (snapshot.claim_fence.as_ref(), deps.web_socket_state) {
        (Some(fence), Some(state))
            if !state
                .deps
                .protocol
                .ingress
                .room_occupancy_seated(&room_jid, fence.epoch) =>
        {
            let seated = crate::clustering::route_bridge::ensure_room_occupancy_seated(
                state,
                &room_jid,
                fence.epoch,
            )
            .await;
            let reread = room_actor
                .ask(GetRoomSnapshot {
                    sender_jid: sender_full.clone(),
                })
                .reply_timeout(std::time::Duration::from_secs(5))
                .await;
            match reread {
                Ok(reread) if seated || reread.sender_nick.is_some() => reread,
                // The occupancy could not be loaded and the sender is not
                // in the actor's roster: whether it occupies the room is
                // unknown, which is not a refusal.
                _ => {
                    warn!(
                        room = %room_jid,
                        "DispatchToRoom: durable occupancy not seated; bouncing internal-server-error"
                    );
                    deps.effects
                        .fail_plan(super::effects::PlanFailure::RoomSnapshotUnavailable);
                    push_sender_error_reply(
                        deps,
                        &mut outcome,
                        &incoming,
                        &room_jid,
                        &sender_full,
                        room_lookup_internal_error(),
                    );
                    return outcome;
                }
            }
        }
        _ => snapshot,
    };
    if deps.effects.is_planning() {
        deps.effects
            .set_room_execution(super::effects::RoomExecutionPath::Local {
                room: room_jid.clone(),
                client_origin: None,
                fence: snapshot
                    .claim_fence
                    .clone()
                    .map(super::effects::room::RoomFenceRequirement::Guarded)
                    .unwrap_or(super::effects::room::RoomFenceRequirement::Unfenced),
                snapshot_generation: snapshot.admission_revision,
                manifest_snapshot: Some(Box::new(RoomManifestSnapshot::from(&snapshot))),
            });
    }

    // ADR-0017 Phase 3 Slice 7: the cache-backed pre-fan-out backstop — a
    // fenced `SELECT ... FOR SHARE` against this room's Postgres claim, run
    // before any local fan-out on the IMMEDIATE interpreter path only.
    //
    // Where the room fence is enforced, per path:
    // - Authenticated client groupchat (`dispatch_authoritative_message` ->
    //   `plan_message_dispatch`) and owner-side relayed room submissions
    //   (`plan_muc_for_relay`) are PLANNED (`PlanSink`,
    //   `is_planning() == true`), so this check is skipped. (Extension-bot
    //   groupchat is planned too and never calls `dispatch_to_room`.) The
    //   plan records the snapshot's fence as
    //   `RoomFenceRequirement::Guarded` above, and the ingress transaction
    //   asserts it (`ingress/commit_room.rs`,
    //   `ClaimRepository::assert_room_claim`). A database outage there fails
    //   the commit; this code is not involved.
    // - The only production caller that reaches this check is the
    //   non-ingress `handlers::message::handle_message` fallback in
    //   `frame.rs`, taken when a bound connection has no authenticated
    //   session or its persisted principal JID does not parse. SASL and SM
    //   resume always set the session, so client traffic does not normally
    //   get here. Tests drive it directly.
    //
    // `None` (clustering disabled, non-Postgres, or a build without the
    // `clustering` feature) skips this entirely. Only a definitive
    // non-serving result demotes; that includes a missing exact row and
    // local identity rotation. Backend uncertainty fails closed WITHOUT
    // demotion (#2046 W1.4): after the bounded retry in
    // `check_fenced_fanout_bounded` the sender gets a retryable bounce and
    // nothing fans out, but the actor stays registered, because demoting on
    // uncertainty would retire every room on a database switchover. #1283
    // owns this boundary's replacement.
    #[cfg(feature = "clustering")]
    if let Some(store) = state
        .deps
        .app_state
        .clustering_claims
        .muc_durable_store
        .as_ref()
        .filter(|_| !deps.effects.is_planning())
    {
        match check_fenced_fanout_bounded(store.as_ref(), &room_jid).await {
            FencedFanoutVerdict::Serving => {}
            FencedFanoutVerdict::NotServing => {
                warn!(
                    room = %room_jid,
                    "DispatchToRoom: retained room fence is non-serving; evicting the local \
                     room actor and bouncing the sender"
                );
                match room_registry
                    .ask(DemoteRoomIfExactActor {
                        room_jid: room_jid.clone(),
                        actor_ref: room_actor,
                    })
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => warn!(
                        room = %room_jid,
                        "DispatchToRoom: exact actor demotion found a different room incarnation"
                    ),
                    Err(error) => warn!(
                        room = %room_jid,
                        %error,
                        "DispatchToRoom: failed to ask registry to evict non-serving local actor"
                    ),
                }
                push_sender_error_reply(
                    deps,
                    &mut outcome,
                    &incoming,
                    &room_jid,
                    &sender_full,
                    resource_constraint_error(
                        "This room is temporarily unavailable; please retry.",
                    ),
                );

                return outcome;
            }
            FencedFanoutVerdict::Unavailable => {
                warn!(
                    room = %room_jid,
                    "DispatchToRoom: fenced ownership check stayed unavailable after bounded \
                     retries; bouncing the sender without demoting the room actor"
                );
                push_sender_error_reply(
                    deps,
                    &mut outcome,
                    &incoming,
                    &room_jid,
                    &sender_full,
                    resource_constraint_error(
                        "Room ownership could not be verified; please retry.",
                    ),
                );
                return outcome;
            }
        }
    }

    // 3. Managed-room owner override (announcements room admits
    //    server owners only). Pre-derived synchronously here so the
    //    chain's `OccupancyValidationHandler` can read
    //    `managed_room_forbidden` without an async permission call.
    let managed_room_forbidden =
        if parse_managed_room_jid(&room_jid).as_deref() == Some("announcements") {
            !session_is_server_owner(state, &room_jid, deps.authenticated_principal).await
        } else {
            false
        };

    // 4. Run the chain's occupancy / managed-room gate FIRST, BEFORE
    //    rich-target validation (Copilot review on PR #279). Otherwise
    //    a non-occupant or managed-room-forbidden sender would receive
    //    rich-target errors (potentially leaking archive-derived info
    //    like `<item-not-found/>`) instead of the required XEP-0045
    //    §7.4 `<not-acceptable/>` / managed-room `<forbidden/>` reply.
    //    The gate handler (`OccupancyValidationHandler`) is sync and
    //    pure — calling it directly here is equivalent to running a
    //    one-handler dispatcher, with no extra allocation.
    if let Some(capture) = deps.ingress_effect_capture.as_ref() {
        capture.reserve_room_capacity(
            snapshot.config.max_occupants,
            snapshot.occupants.len(),
            snapshot.durable_recipient_bare_jids.len(),
        );
    }
    let occupants: Vec<OccupantSnapshot> = snapshot
        .occupants
        .iter()
        .map(|o| OccupantSnapshot {
            full_jid: o.full_jid.clone(),
            nick: o.nick.clone(),
            affiliation: o.affiliation,
            role: o.role,
        })
        .collect();
    let durable_recipient_bare_jids = snapshot.durable_recipient_bare_jids.clone();
    let id_gen = UuidV4Generator;
    // Capture a single dispatch timestamp here so every
    // `ProjectGroupchatInbox` event the chain emits carries the same
    // value (Copilot review on PR #279). Avoids per-projection
    // `Utc::now()` drift across a second-boundary.
    let dispatch_timestamp = chrono::Utc::now().timestamp();
    normalize_thread_create_source(&mut prototype);
    let gate_ctx = RoomContext {
        room: &room_jid,
        sender_full: &sender_full,
        occupants: &occupants,
        durable_recipient_bare_jids: &durable_recipient_bare_jids,
        mention_recipients: waddle_xmpp::protocol::room::MentionRecipients::Empty,
        managed_room_forbidden,
        room_moderated: snapshot.config.moderated,
        room_occupants_may_change_subject: snapshot.config.occupants_may_change_subject,
        room_members_only: snapshot.config.members_only,
        pin_permission: snapshot.config.pin_permission,
        id_gen: &id_gen,
        occupant_id_secret: &state.deps.occupant_id_secret,
        sender_nickname_generation: snapshot.sender_nickname_generation.unwrap_or(0),
        project_sender_inbox: true,
        synthetic_sender_authority: None,
        channel_mention_decision: None,
        dispatch_timestamp,
    };
    let mut gate_working = prototype.clone();
    remove_framework_envelopes(&mut gate_working);
    use waddle_xmpp::protocol::room::RoomHandler;
    let gate_outcome =
        waddle_xmpp::protocol::room::occupancy_validation::OccupancyValidationHandler
            .handle(&mut gate_working, &gate_ctx);
    if let waddle_xmpp::protocol::room::RoomHandlerOutcome::Halt(gate_events) = gate_outcome {
        // Fold the nested outcome's full state — frames, close
        // signal, and async-callback feedback — back into the outer
        // outcome (Copilot review on PR #279). Dropping `close` /
        // `feedback` would silently lose stream-close requests or
        // pending callback completions if a future gate handler ever
        // emits them.
        let nested = Box::pin(interpret_with_depth(gate_events, deps, recursion_depth)).await;
        outcome.frames.extend(nested.frames);
        outcome.close = outcome.close || nested.close;
        outcome.feedback.extend(nested.feedback);
        // The gate cannot emit ArchiveGroupchat. Any future batch-local retry
        // marker is deliberately not folded into the enclosing dispatch.
        return outcome;
    }

    if message_has_framework_envelope(&prototype) {
        let mut sanitized = incoming.clone();
        remove_framework_envelopes(&mut sanitized);
        push_sender_error_reply(
            deps,
            &mut outcome,
            &sanitized,
            &room_jid,
            &sender_full,
            bad_request_error("Client-authored Waddle extension envelopes are not allowed."),
        );
        return outcome;
    }

    // Notification activity ingest (slice 2b): a XEP-0085 chat-state on
    // an inbound MUC stanza represents the sender being currently
    // active in the room. Record `(sender_bare, room)` only AFTER the
    // occupancy / managed-room gate AND the client-authored framework
    // envelope rejection have both admitted the sender, otherwise a
    // rejected stanza could still commit activity that shadow later
    // discards as rowless.
    super::notification_activity_ingest::record_chat_state_activity(
        deps,
        &sender_full.to_bare(),
        &room_jid,
        &incoming,
    )
    .await;

    // 5. Enrich the message before the post-gate chain sees it. The legacy
    //    bridge enriched on the prototype before
    //    `BuildGroupchatBroadcast`, so reflected copies carry the
    //    enrichment payloads. Fail-open: extension errors leave the
    //    message unchanged.
    let waddle_id = waddle_id_for_room_jid(&room_jid);
    let sender_room_nick_jid = snapshot
        .sender_nick
        .as_deref()
        .and_then(|nick| room_jid.clone().with_resource_str(nick).ok().map(Jid::from));
    if let Some(sender_room_nick_jid) = sender_room_nick_jid.as_ref() {
        prototype.from = Some(sender_room_nick_jid.clone());
    }
    // The enrichment hooks of this deployment's extensions run for the
    // messages of its own accounts. A message of an occupant at another
    // server reaches the room reduced to the standard payloads a room
    // carries, and no extension is handed it as its requester: an
    // extension decides for the accounts it knows, and its hooks have not
    // been reviewed to act for a principal that holds none here.
    if state.serves(&sender_full.to_bare()) {
        let _extension_outcome = state
            .deps
            .protocol
            .extension_manager
            .process_message_enrichments_for_waddle_with_requester(
                &mut prototype,
                waddle_id,
                Some(sender_full.to_bare()),
            )
            .await;
    }
    // 6. Rich-target validation against the room archive. Runs only
    //    after the gate has admitted the sender, so non-occupants /
    //    managed-room-forbidden senders never see archive-derived
    //    error conditions. Archive rows store `from` in the XEP-0045
    //    §7.2.13 `room/nick` form (the chain stamps it AFTER
    //    validation), so derive that view here for the same-sender
    //    comparison rather than relying on `prototype.from` (alice's
    //    real full JID).
    let correction_target = match validate_groupchat_rich_targets_of(
        deps,
        &room_jid,
        &prototype,
        RichTargetSender {
            room_nick_jid: sender_room_nick_jid.as_ref(),
            real_jid: Some(&sender_full),
            nickname_generation: snapshot.sender_nickname_generation,
        },
        &room_actor,
    )
    .await
    {
        Ok(target) => target,
        Err(stanza_error) => {
            push_sender_error_reply(
                deps,
                &mut outcome,
                &incoming,
                &room_jid,
                &sender_full,
                *stanza_error,
            );
            return outcome;
        }
    };

    // 7. Resolve the personally-mentioned non-members (open rooms only)
    //    once, here, after every gate has admitted the message. A
    //    correction or retraction instead re-derives the audience its
    //    archived target notified, so their rows lose the revised content
    //    too. The inbox projection effects planned from this dispatch
    //    carry the result; recovery replays those recorded effects and
    //    never re-resolves the audience.
    let audience_scope = super::mention_audience::AudienceScope {
        state,
        local_domain: deps.local_domain,
        blocking_storage: deps.blocking_storage,
        room: &room_jid,
        room_actor: &room_actor,
        config: &snapshot.config,
        durable_recipients: &durable_recipient_bare_jids,
    };
    let mention_author = super::mention_audience::MentionAuthor {
        real: Some(Jid::from(sender_full.clone())),
        occupant: sender_room_nick_jid.clone(),
    };
    let revised =
        revised_archive_target(deps, &room_jid, &prototype, correction_target.as_ref()).await;
    let (mention_recipient_bare_jids, mention_is_revision) = match revised.as_deref() {
        Some(revised) => (
            super::mention_audience::resolve_revision_audience(
                &audience_scope,
                &mention_author,
                revised,
            )
            .await,
            true,
        ),
        None => (
            super::mention_audience::resolve_mention_audience(
                &audience_scope,
                &mention_author,
                &prototype,
                correction_target.is_some()
                    || extract_correction_from_message(&prototype).is_some(),
            )
            .await,
            false,
        ),
    };
    let mention_recipients = if mention_is_revision {
        waddle_xmpp::protocol::room::MentionRecipients::RevisionOf(&mention_recipient_bare_jids)
    } else {
        waddle_xmpp::protocol::room::MentionRecipients::Mentioned(&mention_recipient_bare_jids)
    };
    if let Some(capture) = deps.ingress_effect_capture.as_ref() {
        capture.reserve_room_capacity(
            snapshot.config.max_occupants,
            snapshot.occupants.len(),
            durable_recipient_bare_jids.len() + mention_recipient_bare_jids.len(),
        );
    }

    // XEP-0513 channel-wide mentions are a moderator's: in a room an
    // enrolled host-grant scope manages, the sender's canonical grants
    // decide (the `moderate` action), not the role the room actor mirrors.
    // When the grants cannot be read the mention is not broadcast. A message
    // without any channel mention has nothing to decide, and reads nothing.
    let carries_channel_mention = waddle_xmpp::xep::extract_explicit_mentions(&prototype)
        .is_some_and(|mentions| mentions.has_channel());
    let channel_mention_decision = if carries_channel_mention {
        host_grant_channel_mention(state, &room_jid, &sender_full).await
    } else {
        None
    };

    // 8. Build context + run the rest of the chain (canonicalize,
    //    archive, inbox, reflect). Reuse the `gate_ctx` config — same
    //    snapshot, same managed-room flag, same id-gen.
    let ctx = RoomContext {
        room: &room_jid,
        sender_full: &sender_full,
        occupants: &occupants,
        durable_recipient_bare_jids: &durable_recipient_bare_jids,
        mention_recipients,
        managed_room_forbidden,
        // XEP-0045 §7.5 (Copilot review on PR #279): the chain's
        // `OccupancyValidationHandler` enforces visitor-may-not-speak
        // against this flag + the sender's snapshot role, replacing
        // the legacy `RoomActor::BuildGroupchatBroadcast` check that
        // previously emitted `RoomActorError::VisitorMayNotSpeak`.
        room_moderated: snapshot.config.moderated,
        room_occupants_may_change_subject: snapshot.config.occupants_may_change_subject,
        room_members_only: snapshot.config.members_only,
        pin_permission: snapshot.config.pin_permission,
        id_gen: &id_gen,
        occupant_id_secret: &state.deps.occupant_id_secret,
        // Carry the sender's nickname-generation through the chain
        // so `MucArchiveHandler` can stamp it directly on
        // `OutboundEvent::ArchiveGroupchat`. Avoids a second
        // `RoomActor::GetRoomSnapshot` round-trip per groupchat
        // archive write (Copilot review on PR #279).
        sender_nickname_generation: snapshot.sender_nickname_generation.unwrap_or(0),
        project_sender_inbox: true,
        synthetic_sender_authority: None,
        channel_mention_decision,
        dispatch_timestamp,
    };
    let mut working = prototype;
    let fanout_started = std::time::Instant::now();
    let fanout_span = info_span!(
        "xmpp.muc.fanout",
        room = %room_jid,
        // `working` (not `incoming`): id-less client messages get a
        // server-generated UUID stamped on the prototype above, so the
        // fanout trace never collapses them onto an empty id.
        message_id = working.id.as_ref().map_or("", |id| id.0.as_str()),
        recipients = tracing::field::Empty,
    );
    // Run only the post-gate pipeline (canonicalize → archive → inbox
    // → reflector). The occupancy gate already ran above as an
    // explicit stand-alone call (Copilot review on PR #279); using
    // the full `default_room_dispatcher()` here would re-run it.
    let dispatch_outcome =
        fanout_span.in_scope(|| default_room_pipeline_dispatcher().dispatch(&mut working, &ctx));
    deps.effects.observe_message(&working);
    let observer_message = working.clone();
    let mut dispatch_events = dispatch_outcome.events;
    bind_room_claim_fence(&mut dispatch_events, snapshot.claim_fence.as_ref());
    let dispatch_events = order_subject_persistence_after_archive(dispatch_events);
    let recipients = dispatch_events
        .iter()
        .filter(|event| matches!(event, OutboundEvent::RouteToConnection { .. }))
        .count();
    fanout_span.record("recipients", recipients);
    // 6. Recursively interpret the chain's emitted events. Pass the
    //    depth through unchanged: `recursion_depth` is the headless
    //    offline-recipient pass guard, and the room handler chain
    //    legitimately emits one `RouteToConnection` per occupant —
    //    including offline ones, which the `RouteToConnection` arm
    //    promotes to a headless recipient pass (depth bumped there).
    //    Bumping here would break that path for every offline
    //    occupant.
    // Occupant copies originate from the room, so their ordered channel must
    // carry the room claim rather than the sending user's stream claim.
    #[cfg(feature = "clustering")]
    let fanout_deps = if snapshot.claim_fence.is_some() {
        deps.clone()
            .with_ordered_relay_origin(Some(OrderedRelayRouteOrigin::room(&room_jid)))
    } else {
        deps.clone()
    };
    #[cfg(feature = "clustering")]
    let fanout_deps = &fanout_deps;
    #[cfg(not(feature = "clustering"))]
    let fanout_deps = deps;
    let nested = Box::pin(
        interpret_with_depth(dispatch_events, fanout_deps, recursion_depth).instrument(fanout_span),
    )
    .await;
    waddle_xmpp::histogram_record!(
        "xmpp.muc.fanout.latency",
        "ms",
        "MUC fanout latency: accepted groupchat broadcast until all per-recipient sends are enqueued.",
        fanout_started.elapsed().as_secs_f64() * 1000.0,
    );
    if let Some(target) = correction_target.as_ref() {
        if let Some(revision) = waddle_xmpp_core::xep0359::extract_stanza_ids(&working)
            .into_iter()
            .find(|id| id.by == room_jid)
        {
            // Freshness follows the accepted archive even when this replica has no
            // active observer subscription for the room during a configuration roll.
            deps.effects
                .set_room_correction_target(&room_jid, &revision, target);
        }
    }
    let routed_connections = nested.route_to_connection_events;
    outcome.frames.extend(nested.frames);
    if nested.close {
        outcome.close = true;
    }
    outcome.feedback.extend(nested.feedback);

    if routed_connections > 0 {
        if let Some(capture) = deps.ingress_effect_capture.as_ref() {
            let room_generation = snapshot
                .claim_fence
                .as_ref()
                .and_then(|fence| u64::try_from(fence.epoch.0).ok())
                .map(EntityGeneration::from_storage)
                .unwrap_or(EntityGeneration::INITIAL);
            let Some(stanza_id) = waddle_xmpp_core::xep0359::extract_stanza_ids(&working)
                .into_iter()
                .find(|id| id.by == room_jid)
            else {
                deps.effects
                    .set_rejection(super::effects::PlanRejection::MissingRoomStanzaId);
                return outcome;
            };
            capture.record_intent(IngressEffectIntent::RouteMucGroupchat {
                room: room_jid.clone(),
                occupants: occupants
                    .iter()
                    .map(|occupant| occupant.full_jid.clone())
                    .collect(),
                reflection: sender_full.clone(),
                room_generation,
                // The room canonicalizer stamped this identity before creating
                // occupant deliveries; receipts correlate those exact copies.
                route_identity: waddle_xmpp::ingress::EffectMessageIdentity::stanza(stanza_id),
            });
        }
    }

    let observer_subscriptions = state
        .deps
        .protocol
        .extension_manager
        .room_observation_subscriptions(&room_jid);
    if deps.effects.is_planning() && !observer_subscriptions.is_empty() {
        // Observer work is captured by the archive transaction. An accepted
        // chat state, marker, or no-store message has no such source and must
        // not leave a deferred obligation that a wake hint can never complete.
        let revision = waddle_xmpp_core::xep0359::extract_stanza_ids(&observer_message)
            .into_iter()
            .find(|id| id.by == room_jid);
        let archive_planned = deps.effects.snapshot().iter().any(|planned| {
            matches!(
                &planned.effect,
                super::effects::Effect::Durable(super::effects::DurableEffect::Room(
                    super::effects::room::DurableRoomEffect::ArchiveGroupchat { room, message, .. }
                )) if room == &room_jid && revision.as_ref().is_some_and(|id| id.id == message.id)
            )
        });
        if !archive_planned {
            return outcome;
        }
        for subscription in observer_subscriptions {
            let plugin = subscription.plugin;
            deps.capture_intent(IngressEffectIntent::RoomObserver {
                room: room_jid.clone(),
                requester: sender_full.to_bare(),
                sender: sender_full.clone(),
                plugin: plugin.clone(),
                generation: subscription.generation,
                identity: subscription.identity,
                correction_target: correction_target.clone(),
            });
            super::effects::room::external(
                deps,
                super::effects::room::ExternalRoomEffect::ObserveRoomMessage {
                    room: room_jid.clone(),
                    plugin,
                    message: Box::new(observer_message.clone()),
                    requester: sender_full.to_bare(),
                    sender: sender_full.clone(),
                    error_request: Box::new(incoming.clone()),
                },
                super::effects::PlanSuppressionPolicy::Always,
            );
        }
    }

    outcome
}

/// Wait-class internal error for a transient room-registry / snapshot
/// failure (#1263) — context-appropriate human text (the shared
/// `internal_server_error_for_lookup` helper's text talks about archive
/// lookups; review P3 on PR #1277).
fn room_lookup_internal_error() -> xmpp_parsers::stanza_error::StanzaError {
    xmpp_parsers::stanza_error::StanzaError::new(
        xmpp_parsers::stanza_error::ErrorType::Wait,
        xmpp_parsers::stanza_error::DefinedCondition::InternalServerError,
        "en",
        "Room lookup failed; please retry.",
    )
}

#[cfg(feature = "clustering")]
pub(super) fn capture_delivered_remote_room_route(
    capture: &IngressEffectCapture,
    room: &jid::BareJid,
    relay_target: RelayTargetIdentity,
) {
    capture.record_intent(IngressEffectIntent::DispatchToRoomRemote {
        room: room.clone(),
        relay_target,
    });
}

/// Serialize a XEP-0045 message error reply from the room to the sender
/// and push it onto the outcome's wire frames (#1263: every pre-dispatch
/// failure must reach the sender instead of silently dropping the
/// message).
pub(crate) fn push_sender_error_reply(
    deps: &Deps<'_>,
    outcome: &mut InterpretOutcome,
    incoming: &Message,
    room_jid: &jid::BareJid,
    sender_full: &jid::FullJid,
    error: xmpp_parsers::stanza_error::StanzaError,
) {
    let frozen_error = waddle_xmpp::ingress::FrozenStanzaError::from_xmpp(&error)
        .expect("server-built stanza error should freeze");
    let reply = build_message_error_reply(incoming, room_jid, sender_full, error);
    if deps.effects.is_planning() {
        deps.capture_intent(IngressEffectIntent::ErrorReply {
            recipient: sender_full.clone(),
            error: frozen_error,
        });
        super::emit_frame(deps, outcome, Stanza::Message(reply));
        return;
    }
    match Stanza::Message(reply).to_element_string() {
        Ok(xml) => {
            deps.capture_intent(IngressEffectIntent::ErrorReply {
                recipient: sender_full.clone(),
                error: frozen_error,
            });
            outcome.frames.push(xml);
        }
        Err(serialize_error) => {
            warn!(
                room = %room_jid,
                error = %serialize_error,
                "DispatchToRoom: failed to serialize sender error reply"
            );
        }
    }
}

pub(super) fn normalize_thread_create_source(message: &mut Message) -> Option<String> {
    let Some(ForumAction::CreateThread(_)) = extract_forum_action(message) else {
        return None;
    };
    let thread_id = message
        .thread
        .as_ref()
        .map(|thread| thread.id.clone())
        .or_else(|| message.id.as_ref().map(|id| id.0.clone()))
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if message.id.is_none() {
        message.id = Some(xmpp_parsers::message::Id(thread_id.clone()));
    }
    if message.thread.is_none() {
        set_thread_id(message, &thread_id);
    }
    Some(thread_id)
}

/// Resolve the managed-room owner override against the deployment
/// permission actor: whether the session owns the deployment of the room's
/// tenant, read from that tenant's store. Mirrors the legacy
/// `session_is_server_owner` helper that lived on the legacy MUC
/// bridge — kept here so the room handler chain can stay synchronous
/// and the async permission-actor call lands in the interpreter.
async fn session_is_server_owner(
    state: &WebSocketState,
    room_jid: &jid::BareJid,
    principal: Option<ResolvedPrincipal<'_>>,
) -> bool {
    let Some(principal) = principal else {
        return false;
    };
    let Ok(tenant) = state.deps.app_state.authz_tenant_for(room_jid) else {
        return false;
    };
    state
        .deps
        .app_state
        .permission_actor
        .ask(crate::permissions::ForTenant::new(
            tenant,
            CheckPermission {
                object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
                subject: Subject::user(&principal.user_jid),
                permission: Permission::Owner,
            },
        ))
        .await
        .is_ok_and(|response| response.allowed)
}

#[cfg(test)]
mod room_claim_fence_tests {
    use super::*;
    use chrono::Utc;
    use waddle_xmpp::muc::{RoomClaimFenceContext, RoomSubjectTexts};
    use waddle_xmpp::ownership::{ClaimEpoch, Entity, EntityType, NodeIdentity};

    fn fence(owner: &str) -> RoomClaimFenceContext {
        RoomClaimFenceContext::new(
            Entity::new(EntityType::RoomActor, "room@muc.example.com"),
            NodeIdentity::new(owner, "epoch-a"),
            ClaimEpoch(7),
        )
    }

    fn persist_subject_event(claim_fence: Option<RoomClaimFenceContext>) -> OutboundEvent {
        let room: jid::BareJid = "room@muc.example.com".parse().expect("room bare jid");
        OutboundEvent::PersistRoomSubject {
            room: room.clone(),
            claim_fence,
            texts: RoomSubjectTexts::from_iter([(String::new(), "subject".to_string())]),
            setter: "alice@example.com".parse().expect("setter bare jid"),
            sender: "alice@example.com/web".parse().expect("sender full jid"),
            message: Box::new(Message::new(Some(jid::Jid::from(room)))),
            setter_nick: "alice".to_string(),
            set_at: Utc::now(),
        }
    }

    fn archive_event() -> OutboundEvent {
        let room: jid::BareJid = "room@muc.example.com".parse().expect("room bare jid");
        OutboundEvent::ArchiveGroupchat {
            room: room.clone(),
            sender: "alice@example.com/web".parse().expect("sender full jid"),
            message: Box::new(Message::new(Some(jid::Jid::from(room)))),
            sender_nickname_generation: 7,
            sender_item: None,
        }
    }

    #[test]
    fn bind_room_claim_fence_binds_missing_fence_without_overwriting_or_touching_other_events() {
        let snapshot_fence = fence("snapshot-owner");
        let other_actor_fence = fence("other-owner");
        let mut events = vec![
            persist_subject_event(None),
            OutboundEvent::CloseTransport,
            persist_subject_event(Some(other_actor_fence.clone())),
        ];

        bind_room_claim_fence(&mut events, Some(&snapshot_fence));

        let OutboundEvent::PersistRoomSubject { claim_fence, .. } = &events[0] else {
            panic!("first event must be PersistRoomSubject");
        };
        assert_eq!(claim_fence.as_ref(), Some(&snapshot_fence));
        assert!(matches!(events[1], OutboundEvent::CloseTransport));
        let OutboundEvent::PersistRoomSubject { claim_fence, .. } = &events[2] else {
            panic!("third event must be PersistRoomSubject");
        };
        assert_eq!(claim_fence.as_ref(), Some(&other_actor_fence));
    }

    #[test]
    fn subject_persistence_moves_immediately_after_archive_and_other_events_stay_stable() {
        let events = vec![
            OutboundEvent::SendKeepaliveProbe,
            persist_subject_event(None),
            OutboundEvent::CloseTransport,
            archive_event(),
            OutboundEvent::SendKeepaliveProbe,
        ];

        let reordered = order_subject_persistence_after_archive(events);

        assert!(matches!(reordered[0], OutboundEvent::SendKeepaliveProbe));
        assert!(matches!(reordered[1], OutboundEvent::CloseTransport));
        assert!(matches!(
            reordered[2],
            OutboundEvent::ArchiveGroupchat { .. }
        ));
        assert!(matches!(
            reordered[3],
            OutboundEvent::PersistRoomSubject { .. }
        ));
        assert!(matches!(reordered[4], OutboundEvent::SendKeepaliveProbe));
    }

    #[test]
    fn subject_persistence_order_is_unchanged_without_archive() {
        let events = vec![persist_subject_event(None), OutboundEvent::CloseTransport];

        let reordered = order_subject_persistence_after_archive(events);

        assert!(matches!(
            reordered[0],
            OutboundEvent::PersistRoomSubject { .. }
        ));
        assert!(matches!(reordered[1], OutboundEvent::CloseTransport));
    }

    #[test]
    fn archive_order_is_unchanged_without_subject_persistence() {
        let events = vec![OutboundEvent::CloseTransport, archive_event()];

        let reordered = order_subject_persistence_after_archive(events);

        assert!(matches!(reordered[0], OutboundEvent::CloseTransport));
        assert!(matches!(
            reordered[1],
            OutboundEvent::ArchiveGroupchat { .. }
        ));
    }
}

#[cfg(feature = "clustering")]
async fn plan_remote_room(
    deps: &Deps<'_>,
    room: &BareJid,
    message: &Message,
    sender: &FullJid,
    outcome: &mut InterpretOutcome,
) -> bool {
    let Some(origin) = deps.ordered_relay_origin.as_ref() else {
        return false;
    };
    let route = RoomMessageRoute { room, message };
    let relay_target = match route.plan(deps).await {
        PlannedRoomRoute::Local => return false,
        PlannedRoomRoute::Remote(relay_target) => relay_target,
        PlannedRoomRoute::Unavailable(failure) => {
            deps.effects.fail_plan(failure);
            push_sender_error_reply(
                deps,
                outcome,
                message,
                room,
                sender,
                resource_constraint_error("This room is temporarily unreachable; please retry."),
            );
            return true;
        }
    };
    deps.effects
        .set_room_execution(super::effects::RoomExecutionPath::Remote {
            room: room.clone(),
            relay_target: relay_target.clone(),
        });
    deps.capture_intent(IngressEffectIntent::DispatchToRoomRemote {
        room: room.clone(),
        relay_target,
    });
    super::effects::room::external(
        deps,
        super::effects::room::ExternalRoomEffect::RelayMucProxy {
            admission: None,
            room: room.clone(),
            stanza: Box::new(Stanza::Message(message.clone())),
            kind: OrderedRelayMucProxyKind::GroupchatMessage,
            muc_origin: MucProxyOrigin::Server,
            origin: origin.clone(),
            reflect_replies_to_sender: true,
        },
        // The owner reconciles duplicates and returns the recorded sender reflection.
        super::effects::PlanSuppressionPolicy::Always,
    );
    true
}

#[cfg(test)]
#[path = "room_plan_tests.rs"]
mod plan_tests;

#[cfg(test)]
#[path = "room_dispatch_failure_tests.rs"]
mod failure_tests;

/// The archived message a groupchat correction (XEP-0308) or retraction
/// (XEP-0424) revises, already authorized by rich-target validation.
/// `None` for any other message, or when the archive cannot be read (the
/// revision then reaches only the durable audience).
async fn revised_archive_target(
    deps: &Deps<'_>,
    room: &BareJid,
    message: &Message,
    correction_target: Option<&Xep0359StanzaId>,
) -> Option<Box<MamArchivedMessage>> {
    let mam_storage = deps.mam_storage?;
    let lookup = if let Some(target) = correction_target {
        mam_storage
            .get_message(&target.id)
            .await
            .map(|row| row.filter(|row| row.to.to_bare() == *room))
    } else if let Some(RetractionKind::Request(retraction)) =
        extract_retraction_from_message(message)
    {
        super::groupchat_validation::lookup_groupchat_retraction_target(
            mam_storage,
            room,
            &retraction.retracts_id,
        )
        .await
    } else {
        return None;
    };
    match lookup {
        Ok(row) => row.map(Box::new),
        Err(error) => {
            warn!(
                room = %room,
                %error,
                "Mention audience: revised archive target lookup failed; revision reaches durable members only"
            );
            None
        }
    }
}

/// Whether `sender` may broadcast a channel-wide mention in `room`, when an
/// enrolled host-grant scope manages the room: its canonical grants allow
/// `moderate`. `None` for a room no scope manages, whose role check applies.
async fn host_grant_channel_mention(
    state: &WebSocketState,
    room: &BareJid,
    sender: &jid::FullJid,
) -> Option<bool> {
    use crate::permissions::host_grant::{HostGrantAction, RoomBinding, RoomGate};
    match state
        .deps
        .app_state
        .host_grants
        .allows_as(
            RoomBinding::Room(room),
            &sender.to_bare(),
            &crate::permissions::host_grant::PrincipalEvidence::NoStream,
            HostGrantAction::Moderate,
        )
        .await
    {
        RoomGate::Unmanaged => None,
        RoomGate::Managed(allowed) => Some(allowed),
        RoomGate::Unavailable => Some(false),
    }
}
