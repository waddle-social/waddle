#[cfg(test)]
use super::FullJid;
use super::{
    bad_request_error, build_message_error_reply, debug, default_room_pipeline_dispatcher,
    extract_correction_from_message, extract_forum_action, extract_retraction_from_message,
    info_span, interpret_with_depth, item_not_found_error, message_has_framework_envelope,
    remove_framework_envelopes, remove_stanza_ids_by, set_thread_id,
    validate_groupchat_rich_targets_of, waddle_id_for_room_jid, warn, BareJid, CheckPermission,
    Deps, ForumAction, GetRoom, GetRoomSnapshot, Instrument, InterpretOutcome, Jid,
    MamArchivedMessage, Message, Object, ObjectType, OccupantSnapshot, OutboundEvent, Permission,
    RetractionKind, RichTargetSender, RoomContext, Stanza, Subject, ToElementString,
    UuidV4Generator, WebSocketState, Xep0359StanzaId, XmppMessageType, DEPLOYMENT_SERVER_ID,
};

use crate::ingress::RoomManifestSnapshot;
use crate::permissions::ForTenant;
use crate::server::routes::websocket::ResolvedPrincipal;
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
    let Some(room_registry) = deps.rooms_of(&room_jid) else {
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

    // 3. Managed-room owner override (a room its tenant declares for
    //    owners' posts, such as an announcement room, admits server owners
    //    only). Pre-derived synchronously here so the chain's
    //    `OccupancyValidationHandler` can read `managed_room_forbidden`
    //    without an async permission call.
    let managed_room_forbidden = if state
        .deps
        .app_state
        .declared_room(&room_jid)
        .is_some_and(|room| room.owners_post())
    {
        !session_is_server_owner(state, deps.authenticated_principal, &room_jid).await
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
    // messages of the room's own tenant's accounts. A message of an
    // occupant at another server, or of another tenant of this process,
    // reaches the room reduced to the standard payloads a room carries, and
    // no extension is handed it as its requester: an extension decides for
    // the accounts it knows, and its hooks have not been reviewed to act for
    // a principal that holds none here.
    let room_tenant = state.tenant_of(&room_jid);
    if room_tenant.serves(&sender_full.to_bare()) {
        if let Some(runtime) = state.extension_runtime(&room_tenant) {
            let _extension_outcome = runtime
                .manager()
                .process_message_enrichments_for_waddle_with_requester(
                    &mut prototype,
                    waddle_id,
                    Some(sender_full.to_bare()),
                )
                .await;
        }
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
    // The room's own tenant's accounts are its audience.
    let room_tenant = state.tenant_of(&room_jid);
    let audience_scope = super::mention_audience::AudienceScope {
        state,
        local_domain: room_tenant.domain(),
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

    let observer_subscriptions =
        crate::room_observation::room_observation_subscriptions(state, &room_jid);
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

/// Resolve the managed-room owner override for `room`: whether the session
/// owns the tenant that runs the room's MUC service. A configured
/// administrator of that tenant does, including an account of another tenant
/// of this server that the tenant's `admins` names; so does the holder of the
/// deployment `owner` relation in that tenant's authorization store. The
/// session's authenticated JID decides who asks; a tenant that does not run
/// the room's service has no owner here.
async fn session_is_server_owner(
    state: &WebSocketState,
    principal: Option<ResolvedPrincipal<'_>>,
    room: &BareJid,
) -> bool {
    let Some(principal) = principal else {
        return false;
    };
    let Ok(authenticated) = principal.authenticated_principal_ref() else {
        return false;
    };
    account_owns_room_tenant(
        &state.deps.app_state,
        authenticated.bare_jid(),
        &principal.user_jid,
        room,
    )
    .await
}

/// Whether `account`, the authenticated JID of a session (`subject` is its
/// authorization subject), owns the tenant that runs the MUC service of
/// `room`: it is one of that tenant's configured administrators, an account
/// of another tenant of this server included, or holds the deployment
/// `owner` relation in that tenant's authorization store.
pub(crate) async fn account_owns_room_tenant(
    app_state: &crate::server::AppState,
    account: &BareJid,
    subject: &str,
    room: &BareJid,
) -> bool {
    let Some(tenant) = app_state
        .tenant_resolver
        .tenant_for_muc_domain(room.domain().as_str())
    else {
        return false;
    };
    if app_state.tenant_scope(&tenant).admits_admin(account) {
        return true;
    }
    app_state
        .permission_actor
        .ask(ForTenant::new(
            tenant.tenant_id.clone(),
            CheckPermission {
                object: Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
                subject: Subject::user(subject),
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
    let mam_storage = deps.mam_of(room)?;
    let lookup = if let Some(target) = correction_target {
        mam_storage
            .get_message(&target.id)
            .await
            .map(|row| row.filter(|row| row.to.to_bare() == *room))
    } else if let Some(RetractionKind::Request(retraction)) =
        extract_retraction_from_message(message)
    {
        super::groupchat_validation::lookup_groupchat_retraction_target(
            &mam_storage,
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
    use crate::permissions::host_grant::{HostGrantAction, RoomGate};
    match state
        .deps
        .app_state
        .host_grants
        .allows_as(
            room,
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
