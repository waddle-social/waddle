use super::effects::{EffectSink, IngressPlan, PlanFailure, PlanSink, RoomExecutionPath};
use super::groupchat_archive::room_scoped_reply_to_attr;
#[cfg(feature = "clustering")]
use super::OrderedRelayRouteOrigin;
use super::{
    build_plan_deps, default_room_pipeline_dispatcher, interpret_with_depth, set_reply_payload,
    set_thread_id, validate_groupchat_rich_targets, warn, ActorRef, BareJid, Deps, DisplayText,
    Element, ExtensionEnvelope, FullJid, GetAffiliation, GetRoom, GetRoomSnapshot,
    HostOwnedResources, Jid, JoinAffiliationGrant, JoinWithAffiliation, Message, MessageMarkupKind,
    MessageMarkupSpan, OccupantSnapshot, OutboundEvent, ReplyReference, ReplyTarget, RoomActor,
    RoomContext, RoomJid, Stanza, StanzaId, ThreadId, UuidV4Generator, XmppMessageType,
};
use crate::ingress::IngressEffectCapture;
use crate::ingress::RoomManifestSnapshot;
use crate::server::routes::websocket::WebSocketState;
use waddle_xmpp::ingress::{
    DigestContext, DigestInput, DigestInputError, EntityGeneration, IngressEffectIntent,
    NormalizedTarget,
};

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_BOT_SNAPSHOT_GATE: std::sync::Arc<BotSnapshotGate>;
    pub(crate) static TEST_SIGNING_TIME: chrono::DateTime<chrono::Utc>;
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct BotSnapshotGate {
    pub arrivals: std::sync::atomic::AtomicUsize,
    pub reached: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

fn signing_time() -> chrono::DateTime<chrono::Utc> {
    #[cfg(test)]
    if let Ok(now) = TEST_SIGNING_TIME.try_with(|now| *now) {
        return now;
    }
    chrono::Utc::now()
}

pub(super) struct BotGroupchatDispatch<'a> {
    pub(super) room_jid: &'a BareJid,
    pub(super) occupants: &'a [OccupantSnapshot],
    pub(super) durable_recipient_bare_jids: &'a [BareJid],
    pub(super) sender_full: &'a FullJid,
    pub(super) room_actor: Option<&'a ActorRef<RoomActor>>,
    pub(super) room_moderated: bool,
    pub(super) room_occupants_may_change_subject: bool,
    pub(super) room_members_only: bool,
    pub(super) pin_permission: waddle_xmpp::muc::PinPermission,
    pub(super) dispatch_timestamp: i64,
    pub(super) sender_nickname_generation: u64,
    pub(super) claim_fence: Option<&'a waddle_xmpp::muc::RoomClaimFenceContext>,
    pub(super) snapshot_generation: u64,
    pub(super) manifest_snapshot: Option<RoomManifestSnapshot>,
    pub(super) occupant_id_secret: &'a waddle_xmpp::xep::xep0421::OccupantIdSecret,
}

pub(super) fn prepare_extension_room_message(
    deps: &Deps<'_>,
    room: &BareJid,
    sender: &FullJid,
    mut response: ExtensionRoomMessage,
) -> Result<(Message, DigestInput), ExtensionBotDispatchError> {
    if response.room.as_str() != room.as_str() {
        return Err(ExtensionBotDispatchError::RoomMismatch);
    }
    let mut working = Message::new(Some(Jid::from(room.clone())));
    working.id = Some(xmpp_parsers::message::Id(
        response
            .stanza_id
            .as_ref()
            .map(|id| id.as_str().to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    ));
    if let Some(id) = working.id.clone() {
        waddle_xmpp_core::xep0359::add_origin_id(
            &mut working,
            waddle_xmpp_core::xep0359::OriginId::new(id.0).as_str(),
        );
    }
    working.from = Some(Jid::from(sender.clone()));
    working.type_ = XmppMessageType::Groupchat;
    working.bodies.insert(
        xmpp_parsers::message::Lang::new(),
        response.body.as_str().to_string(),
    );

    if let Some(thread_id) = response.thread_id.as_ref() {
        set_thread_id(&mut working, thread_id.as_str());
    }
    if let Some(reply_to) = response.reply_to.as_ref() {
        let mut reply = ReplyReference::new(reply_to.id.as_str());
        if let Some(to) = reply_to
            .to
            .as_ref()
            .and_then(|to| room_scoped_reply_to_attr(to.as_str(), room))
        {
            reply = reply.with_to(to);
        }
        set_reply_payload(&mut working, &reply);
    }
    if let Some(markup) = build_extension_message_markup(&response.markup) {
        working.payloads.push(markup);
    }
    if let Some(extensions) = response.extensions.as_ref() {
        working.payloads.push(extensions.to_minidom());
        working
            .payloads
            .push(waddle_xmpp::xep::build_fallback_element(
                &waddle_xmpp::xep::FallbackIndication::whole_body(
                    waddle_extensions::FRAMEWORK_NAMESPACE,
                ),
            ));
    }

    let digest_input = DigestInput::from_parsed(
        &working,
        &DigestContext {
            target: NormalizedTarget::Bare(room.clone()),
            server_authorities: vec![sender.to_bare(), room.clone()],
            stanza_lang: None,
        },
    )?;
    if let Some(envelope) = response.extensions.as_mut() {
        // The envelope is validated and signed by the runtime of the invoking
        // tenant (the account domain the dispatch acts for), with that
        // tenant's launch-signing key, and only for a room of its own MUC
        // service.
        let runtime = deps
            .web_socket_state
            .zip(deps.extensions)
            .and_then(|(state, extensions)| {
                let tenant = state
                    .tenant_for_domain(deps.local_domain)
                    .filter(|tenant| tenant.domain() == deps.local_domain)?;
                extensions.runtime(tenant.tenant_id())
            })
            .filter(|runtime| runtime.serves_room(room))
            .ok_or(ExtensionBotDispatchError::InvalidEnvelope)?;
        let manager = runtime.manager();
        if !manager.validate_envelope_for_plugin(&response.plugin, envelope) {
            return Err(ExtensionBotDispatchError::InvalidEnvelope);
        }
        manager.sign_envelope_at(envelope, signing_time());
        for payload in &mut working.payloads {
            if payload.is("extensions", waddle_extensions::FRAMEWORK_NAMESPACE) {
                *payload = envelope.to_minidom();
            }
        }
    }
    Ok((working, digest_input))
}

/// The trusted bot pipeline always captures effects; lifecycle actions run before it.
pub(super) async fn plan_bot_groupchat_message(
    deps: &Deps<'_>,
    bot_ctx: BotGroupchatDispatch<'_>,
    mut working: Message,
    digest_input: DigestInput,
) -> Result<PlannedExtensionBotGroupchat, ExtensionBotDispatchError> {
    let sink = PlanSink::new();
    let capture = IngressEffectCapture::new();
    capture.reserve_room_capacity(
        0,
        bot_ctx.occupants.len(),
        bot_ctx.durable_recipient_bare_jids.len(),
    );
    sink.observe_sender(bot_ctx.sender_full);
    sink.observe_message(&working);
    sink.set_room_execution(RoomExecutionPath::Local {
        room: bot_ctx.room_jid.clone(),
        client_origin: None,
        fence: bot_ctx
            .claim_fence
            .cloned()
            .map(super::effects::room::RoomFenceRequirement::Guarded)
            .unwrap_or(super::effects::room::RoomFenceRequirement::Unfenced),
        snapshot_generation: bot_ctx.snapshot_generation,
        manifest_snapshot: bot_ctx.manifest_snapshot.clone().map(Box::new),
    });
    let mut planned =
        build_plan_deps(deps, &sink).with_ingress_effect_capture(Some(capture.clone()));
    planned.host_sender = Some(HostOwnedResources::ExtensionBots(
        bot_ctx.sender_full.clone(),
    ));
    #[cfg(feature = "clustering")]
    if bot_ctx.claim_fence.is_some() {
        planned.ordered_relay_origin = Some(OrderedRelayRouteOrigin::room(bot_ctx.room_jid));
    }
    let deps = &planned;
    if let Some(room_actor) = bot_ctx.room_actor {
        if let Err(stanza_error) = validate_groupchat_rich_targets(
            deps,
            bot_ctx.room_jid,
            &working,
            None,
            room_actor,
            Some(bot_ctx.sender_nickname_generation),
        )
        .await
        {
            warn!(
                room = %bot_ctx.room_jid,
                error = ?stanza_error,
                "Extension room message failed rich-target validation; dropping"
            );
            return Err(ExtensionBotDispatchError::RichTargetInvalid);
        }
    }

    let id_gen = UuidV4Generator;
    let ctx = RoomContext {
        room: bot_ctx.room_jid,
        sender_full: bot_ctx.sender_full,
        occupants: bot_ctx.occupants,
        durable_recipient_bare_jids: bot_ctx.durable_recipient_bare_jids,
        // Extension bot messages reach only the durable audience; the
        // mention audience is resolved for occupant sends only.
        mention_recipients: waddle_xmpp::protocol::room::MentionRecipients::Empty,
        managed_room_forbidden: false,
        room_moderated: bot_ctx.room_moderated,
        room_occupants_may_change_subject: bot_ctx.room_occupants_may_change_subject,
        room_members_only: bot_ctx.room_members_only,
        pin_permission: bot_ctx.pin_permission,
        id_gen: &id_gen,
        occupant_id_secret: bot_ctx.occupant_id_secret,
        sender_nickname_generation: bot_ctx.sender_nickname_generation,
        project_sender_inbox: false,
        // XEP-0513 §"Multi-User Chats Permissions" §304 +
        // adversarial review on PR #738: the extension-bot dispatcher
        // is the only production caller that needs to broadcast as a
        // synthetic sender. Trust is established upstream by the
        // bot-registration path (`bot_ctx` is built only after the
        // sender's bot identity has been validated). Carrying the
        // authority as an explicit typed marker — separate from
        // `project_sender_inbox` — keeps the inbox-projection flag
        // from doubling as an implicit permission bypass.
        synthetic_sender_authority: Some(
            waddle_xmpp::protocol::room::SyntheticSenderAuthority::ServerAuthored,
        ),
        channel_mention_decision: None,
        dispatch_timestamp: bot_ctx.dispatch_timestamp,
    };

    let dispatch_outcome = default_room_pipeline_dispatcher().dispatch(&mut working, &ctx);
    let stanza_id = waddle_xmpp_core::xep0359::extract_stanza_ids(&working)
        .into_iter()
        .find(|id| id.by == *bot_ctx.room_jid)
        .ok_or(ExtensionBotDispatchError::MissingCanonicalStanzaId)?;
    sink.observe_message(&working);
    let mut events = dispatch_outcome.events;
    super::room_dispatch::bind_room_claim_fence(&mut events, bot_ctx.claim_fence);
    let mut reflection = working.clone();
    reflection.to = Some(bot_ctx.sender_full.clone().into());
    events.push(OutboundEvent::RouteToConnection {
        jid: bot_ctx.sender_full.clone().into(),
        stanza: Box::new(Stanza::Message(reflection)),
        call_setup: None,
    });
    let events = super::room_dispatch::order_subject_persistence_after_archive(events);
    let nested = Box::pin(interpret_with_depth(events, deps, 0)).await;
    if nested.route_to_connection_events > 0 {
        let room_generation = bot_ctx
            .claim_fence
            .and_then(|fence| u64::try_from(fence.epoch.0).ok())
            .map(EntityGeneration::from_storage)
            .unwrap_or(EntityGeneration::INITIAL);
        capture.record_intent(IngressEffectIntent::RouteMucGroupchat {
            room: bot_ctx.room_jid.clone(),
            occupants: bot_ctx
                .occupants
                .iter()
                .filter(|occupant| &occupant.full_jid != bot_ctx.sender_full)
                .map(|occupant| occupant.full_jid.clone())
                .collect(),
            reflection: bot_ctx.sender_full.clone(),
            room_generation,
            route_identity: waddle_xmpp::ingress::EffectMessageIdentity::stanza(stanza_id),
        });
    }
    Ok(PlannedExtensionBotGroupchat {
        plan: super::message_plan::finish_plan(
            &sink,
            &capture,
            working,
            Some(bot_ctx.sender_full.clone()),
        ),
        digest_input,
    })
}

pub(crate) struct ExtensionRoomMessage {
    pub plugin: waddle_extensions::PluginId,
    pub body: DisplayText,
    pub room: RoomJid,
    pub preferred_nick: Option<String>,
    pub stanza_id: Option<StanzaId>,
    pub thread_id: Option<ThreadId>,
    pub reply_to: Option<ReplyTarget>,
    pub markup: Vec<MessageMarkupSpan>,
    pub extensions: Option<ExtensionEnvelope>,
}

pub(crate) struct PlannedExtensionBotGroupchat {
    pub plan: IngressPlan,
    pub digest_input: DigestInput,
}

/// The room occupancy a bot's dispatches use, joined for one or found
/// present, which the caller leaves once no send of the same bot into the
/// same room has used it for a while, whether or not they committed.
#[derive(Default)]
pub(crate) struct BotOccupancy {
    pub held: Option<(
        waddle_xmpp::muc::MucOccupantNick,
        waddle_xmpp_core::OccupancySessionGeneration,
    )>,
    /// Join presence routes to other nodes, registered as they start. The
    /// leave awaits them so its unavailable cannot overtake the join.
    pub join_stragglers: Vec<tokio::task::JoinHandle<()>>,
}

pub(crate) fn build_extension_message_markup(spans: &[MessageMarkupSpan]) -> Option<Element> {
    let xep_spans = spans
        .iter()
        .filter_map(|span| {
            Some(waddle_xmpp::xep::Xep0394MarkupSpan {
                kind: match span.kind {
                    MessageMarkupKind::Blockquote => {
                        waddle_xmpp::xep::Xep0394MarkupKind::Blockquote
                    }
                    _ => return None,
                },
                start: span.start,
                end: span.end,
            })
        })
        .collect::<Vec<_>>();
    waddle_xmpp::xep::build_message_markup_element(&xep_spans)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExtensionBotDispatchError {
    #[error("extension envelope is not authorized for the plugin")]
    InvalidEnvelope,
    #[error(transparent)]
    Digest(#[from] DigestInputError),
    #[error(transparent)]
    Plan(#[from] PlanFailure),
    #[error("extension bot dispatch has no WebSocket state")]
    MissingWebSocketState,
    #[error("extension bot dispatch has no room registry")]
    MissingRoomRegistry,
    #[error("extension bot dispatch room is not registered")]
    RoomNotRegistered,
    #[error("extension bot dispatch room lookup failed")]
    RoomLookupFailed,
    #[error("extension bot dispatch room snapshot failed")]
    SnapshotFailed,
    #[error("extension bot is outcast from the room")]
    BotOutcast,
    #[error("extension bots never take part in group DMs")]
    GroupDm,
    /// A room an enrolled host-grant scope manages admits accounts by their
    /// grants, and no grant is an extension bot's.
    #[error("extension bots hold no grant in a managed room")]
    ManagedRoom,
    #[error("extension bot could not join the room")]
    BotJoinFailed,
    #[error("extension room message target did not match dispatch room")]
    RoomMismatch,
    #[error("extension room message failed rich-target validation")]
    RichTargetInvalid,
    #[error("extension room message did not receive a canonical room stanza id")]
    MissingCanonicalStanzaId,
}

/// `host_state` owns cross-node join presence routes that outlive planning.
/// A forwarded send's `commit_deadline` also bounds the wait for them.
/// `occupancy` receives the bot occupancy this dispatch used on every exit,
/// success or error, so the caller can always leave it.
pub(crate) async fn plan_extension_bot_groupchat(
    deps: &Deps<'_>,
    room_jid: BareJid,
    bot_full: FullJid,
    response: ExtensionRoomMessage,
    host_state: &std::sync::Arc<WebSocketState>,
    commit_deadline: Option<tokio::time::Instant>,
    occupancy: &mut BotOccupancy,
) -> Result<PlannedExtensionBotGroupchat, ExtensionBotDispatchError> {
    #[cfg(feature = "clustering")]
    require_local_room(deps, &room_jid).await?;
    let preferred_nick = response.preferred_nick.clone();
    let plugin = response.plugin.clone();
    let (working, digest_input) =
        prepare_extension_room_message(deps, &room_jid, &bot_full, response)?;
    let Some(state) = deps.web_socket_state else {
        warn!(
            room = %room_jid,
            "Extension bot groupchat dispatch has no WebSocket state; dropping"
        );
        return Err(ExtensionBotDispatchError::MissingWebSocketState);
    };
    let Some(room_registry) = deps.room_registry else {
        warn!(
            room = %room_jid,
            "Extension bot groupchat dispatch has no room registry; dropping"
        );
        return Err(ExtensionBotDispatchError::MissingRoomRegistry);
    };
    // A room an enrolled host-grant scope manages is never joined by a bot:
    // seating one would make it an occupant the canonical grants never
    // admitted. A room whose management cannot be told is refused as well.
    {
        use crate::permissions::host_grant::Enrollment;
        match state
            .deps
            .app_state
            .host_grants
            .room_enrollment(&room_jid)
            .await
        {
            Enrollment::Unmanaged => {}
            Enrollment::Enrolled => return Err(ExtensionBotDispatchError::ManagedRoom),
            Enrollment::Undecided => return Err(ExtensionBotDispatchError::RoomLookupFailed),
        }
    }
    // #1108: the dormancy sweep can seal and stop the room actor between the
    // registry lookup and the join. One retry looks the room up again, which
    // loads a fresh one; the send is never dropped for it.
    let mut retried_dead_room = false;
    let (room_actor, join) = loop {
        let room_actor = match room_registry
            .ask(GetRoom {
                room_jid: room_jid.clone(),
            })
            .await
        {
            Ok(Some(actor)) => actor,
            Ok(None) => load_managed_room(state, &room_jid).await?,
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Extension bot groupchat room lookup failed; dropping"
                );
                return Err(ExtensionBotDispatchError::RoomLookupFailed);
            }
        };
        match room_actor
            .ask(GetAffiliation {
                jid: bot_full.to_bare(),
            })
            .await
        {
            Ok(waddle_xmpp::Affiliation::Outcast) => {
                warn!(
                    room = %room_jid,
                    bot = %bot_full,
                    "Extension bot is outcast from room; dropping room message"
                );
                return Err(ExtensionBotDispatchError::BotOutcast);
            }
            Ok(_) => {}
            // The handler cannot fail: the actor is gone.
            Err(_) if !retried_dead_room => {
                retried_dead_room = true;
                continue;
            }
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Extension bot affiliation lookup failed; dropping"
                );
                return Err(ExtensionBotDispatchError::RoomLookupFailed);
            }
        }
        let initial_snapshot = match room_actor
            .ask(GetRoomSnapshot {
                sender_jid: bot_full.clone(),
            })
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) if !retried_dead_room && room_gone(state, &room_jid, &error).await => {
                retried_dead_room = true;
                continue;
            }
            Err(error) => {
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Extension bot groupchat snapshot failed; dropping"
                );
                return Err(ExtensionBotDispatchError::SnapshotFailed);
            }
        };
        // A group DM is a conversation between people; a bot never joins one,
        // even when someone runs an extension command inside it. The type is
        // fixed at creation, so this snapshot check cannot race a change.
        if initial_snapshot.config.group_dm {
            return Err(ExtensionBotDispatchError::GroupDm);
        }
        #[cfg(test)]
        if let Ok(gate) = TEST_BOT_SNAPSHOT_GATE.try_with(std::sync::Arc::clone) {
            gate.arrivals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            gate.reached.notify_one();
            gate.release.notified().await;
        }
        // Room joins commit only for the full JID's current generation (#1869).
        // A bot has no bind, so it keeps one stable published generation.
        let session = crate::occupancy_authority::ensure(
            state.deps.app_state.db_pool.global(),
            &bot_full,
            waddle_xmpp_core::OccupancySessionGeneration::mint(),
        )
        .await
        .map_err(|error| {
            warn!(room = %room_jid, %error, "Extension bot occupancy authority failed");
            ExtensionBotDispatchError::BotJoinFailed
        })?;
        if let Some(present) = initial_snapshot
            .occupants
            .iter()
            .find(|occupant| occupant.full_jid == bot_full)
        {
            // An occupancy an earlier send left lingering, or an interrupted
            // one left behind, is this send's to reuse and leave.
            occupancy.held = waddle_xmpp::muc::MucOccupantNick::try_new(present.nick.clone())
                .map(|nick| (nick, session));
            break (room_actor, None);
        }
        let initial_occupants: Vec<OccupantSnapshot> = initial_snapshot
            .occupants
            .iter()
            .map(|o| OccupantSnapshot {
                full_jid: o.full_jid.clone(),
                nick: o.nick.clone(),
                affiliation: o.affiliation,
                role: o.role,
            })
            .collect();
        let bot_nick = available_bot_nick_with_base(
            &initial_occupants,
            preferred_nick.as_deref().unwrap_or("waddle"),
        );
        let joined_nick = waddle_xmpp::muc::MucOccupantNick::try_new(bot_nick.clone())
            .ok_or(ExtensionBotDispatchError::BotJoinFailed)?;
        // Held before the ask: a send cancelled while it runs still leaves.
        occupancy.held = Some((joined_nick, session));
        // A host-owned occupancy lasts while the bot posts: no affiliation,
        // so the bot is never a durable recipient and the room can still go
        // dormant once it leaves.
        match room_actor
            .ask(JoinWithAffiliation {
                joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                sender_jid: bot_full.clone(),
                nick: bot_nick.clone(),
                affiliation_grant: JoinAffiliationGrant::HostOwned,
                local_domain: state.tenant_of(&room_jid).domain().to_owned(),
                admission_revision: initial_snapshot.admission_revision,
                session,
            })
            .await
        {
            Ok(join) => break (room_actor, Some((join, bot_nick))),
            Err(error) => {
                occupancy.held = None;
                if !retried_dead_room && room_gone(state, &room_jid, &error).await {
                    retried_dead_room = true;
                    continue;
                }
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "Extension bot could not join room; dropping room message"
                );
                return Err(ExtensionBotDispatchError::BotJoinFailed);
            }
        }
    };
    if let Some((join, bot_nick)) = join {
        // Before anyone sees the join: a client that refetches the room's bot
        // listing on the hatted join must find this bot.
        if let Err(error) = crate::server::extension_bot_rooms::record(
            state.deps.app_state.db_pool.global(),
            state.tenant_of(&room_jid).domain(),
            &room_jid,
            &plugin,
        )
        .await
        {
            warn!(room = %room_jid, %error, "Failed to record extension bot room");
        }
        if !join.is_same_bare_multi_session_join {
            let mut join_presences = Vec::new();
            for existing in join.existing_occupants {
                let from = match room_jid.clone().with_resource_str(&bot_nick) {
                    Ok(from) => from,
                    Err(error) => {
                        warn!(
                            room = %room_jid,
                            %error,
                            "Extension bot presence could not build room occupant JID"
                        );
                        continue;
                    }
                };
                let bot_bare = bot_full.to_bare();
                let presence = waddle_xmpp::muc::build_occupant_presence(
                    &from,
                    &existing.jid,
                    join.new_occupant_affiliation,
                    join.new_occupant_role,
                    waddle_xmpp::muc::MucPresenceStatus::new(false, false),
                    &waddle_xmpp::xep::xep0421::OccupantIdentity {
                        bare_jid: &bot_bare,
                        real_jid: Some(&bot_full),
                        secret: &state.deps.occupant_id_secret,
                        hats: &state.deps.app_state.server_hats,
                    },
                );
                join_presences.push((existing.jid, Stanza::Presence(presence)));
            }
            route_join_presences(
                state,
                host_state,
                &room_jid,
                join_presences,
                commit_deadline,
                &mut occupancy.join_stragglers,
            )
            .await;
        }
    }
    let snapshot = match room_actor
        .ask(GetRoomSnapshot {
            sender_jid: bot_full.clone(),
        })
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => {
            warn!(
                room = %room_jid,
                error = ?error,
                "Extension bot groupchat snapshot after join failed; dropping"
            );
            return Err(ExtensionBotDispatchError::SnapshotFailed);
        }
    };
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
    plan_bot_groupchat_message(
        deps,
        BotGroupchatDispatch {
            room_jid: &room_jid,
            occupants: &occupants,
            durable_recipient_bare_jids: &durable_recipient_bare_jids,
            sender_full: &bot_full,
            room_actor: Some(&room_actor),
            room_moderated: snapshot.config.moderated,
            room_occupants_may_change_subject: snapshot.config.occupants_may_change_subject,
            room_members_only: snapshot.config.members_only,
            pin_permission: snapshot.config.pin_permission,
            dispatch_timestamp: chrono::Utc::now().timestamp(),
            sender_nickname_generation: snapshot.sender_nickname_generation.unwrap_or(0),
            claim_fence: snapshot.claim_fence.as_ref(),
            snapshot_generation: snapshot.admission_revision,
            manifest_snapshot: Some(RoomManifestSnapshot::from(&snapshot)),
            occupant_id_secret: &state.deps.occupant_id_secret,
        },
        working,
        digest_input,
    )
    .await
}

/// Whether `error` says the room actor is sealed or stopped (#1108). A
/// sealed actor is purged too: the registry may still hand it out when the
/// sweep's destroy timed out, and a retry would meet it again.
async fn room_gone<M>(
    state: &WebSocketState,
    room: &BareJid,
    error: &kameo::error::SendError<M, waddle_xmpp::muc::room_actor::RoomActorError>,
) -> bool {
    match error {
        kameo::error::SendError::HandlerError(
            waddle_xmpp::muc::room_actor::RoomActorError::RoomSealed,
        ) => {
            let _ = waddle_xmpp::muc::RoomRegistry::wrap(state.deps.protocol.room_registry.clone())
                .reap_sealed_room(room.clone())
                .await;
            true
        }
        kameo::error::SendError::HandlerError(_) => false,
        _ => true,
    }
}

/// A managed room with no live actor went dormant and was evicted: load it
/// the way a member join does, from its channel and durable state. A room
/// another node claimed meanwhile is that node's to post in.
async fn load_managed_room(
    state: &WebSocketState,
    room_jid: &BareJid,
) -> Result<ActorRef<RoomActor>, ExtensionBotDispatchError> {
    use crate::server::routes::websocket::handlers::presence::get_managed_channel_for_room;
    use waddle_xmpp::muc::room_registry_actor::RoomRegistryError;
    let channel = match get_managed_channel_for_room(state, room_jid).await {
        Ok(Some(channel)) => channel,
        Ok(None) => {
            warn!(room = %room_jid, "Extension bot groupchat room is no channel; dropping");
            return Err(ExtensionBotDispatchError::RoomNotRegistered);
        }
        Err(error) => {
            warn!(room = %room_jid, %error, "Extension bot channel lookup failed; dropping");
            return Err(ExtensionBotDispatchError::RoomLookupFailed);
        }
    };
    // Refused before the room is loaded and claimed for nothing.
    if channel.channel_type == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM {
        return Err(ExtensionBotDispatchError::GroupDm);
    }
    match crate::server::routes::websocket::get_or_create_room_actor(
        state,
        room_jid,
        channel.room_config(),
        crate::server::routes::websocket::handlers::presence::parse_room_jid_context(room_jid).0,
        channel.id,
    )
    .await
    {
        Ok(acquisition) => Ok(acquisition.actor_ref),
        Err(RoomRegistryError::ClaimHeldByAnotherNode(_)) => {
            Err(PlanFailure::RoomOwnedRemotely.into())
        }
        Err(_) => Err(ExtensionBotDispatchError::RoomLookupFailed),
    }
}

/// The longest planning waits for cross-node join presences. A healthy peer
/// acks a frame in milliseconds; this leaves most of a forwarded send's 1.5 s
/// commit budget and keeps a local command far inside the 15 s backstop.
const JOIN_PRESENCE_CAP: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(test)]
pub(crate) type TestJoinPresenceRoute = std::sync::Arc<
    dyn Fn(FullJid, Stanza) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
>;

#[cfg(test)]
tokio::task_local! {
    /// Replaces the cross-node route of a bot join presence.
    pub(crate) static TEST_JOIN_PRESENCE_ROUTE: TestJoinPresenceRoute;
}

/// XEP-0045 §7.2.3. Local sockets get the join first and in order, ahead of
/// the message. Occupants on other nodes are routed concurrently and waited
/// for up to [`JOIN_PRESENCE_CAP`]; a route still running then is detached
/// and finishes on its own, so a slow peer may see the message first. Each
/// route joins `routes` as it is spawned, and those still running stay.
async fn route_join_presences(
    state: &WebSocketState,
    host_state: &std::sync::Arc<WebSocketState>,
    room: &BareJid,
    presences: Vec<(FullJid, Stanza)>,
    commit_deadline: Option<tokio::time::Instant>,
    routes: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    use crate::server::routes::websocket::handlers::presence::{
        deliver_room_presence_locally, route_room_presence_to_occupant,
    };
    for (occupant, presence) in presences {
        let local = state
            .deps
            .protocol
            .connection_registry
            .entry(&occupant)
            .is_some_and(|entry| entry.is_locally_hosted());
        if local && deliver_room_presence_locally(state, room, &occupant, &presence) {
            continue;
        }
        #[cfg(test)]
        if let Ok(route) = TEST_JOIN_PRESENCE_ROUTE.try_with(std::sync::Arc::clone) {
            routes.push(tokio::spawn(route(occupant, presence)));
            continue;
        }
        let state = std::sync::Arc::clone(host_state);
        let room = room.clone();
        routes.push(tokio::spawn(async move {
            route_room_presence_to_occupant(&state, &room, &occupant, presence).await;
        }));
    }
    let cap = tokio::time::Instant::now() + JOIN_PRESENCE_CAP;
    let bound = commit_deadline.map_or(cap, |deadline| deadline.min(cap));
    // An earlier cancelled wait may have consumed some; polling one again panics.
    routes.retain(|route| !route.is_finished());
    if tokio::time::timeout_at(bound, futures::future::join_all(routes.iter_mut()))
        .await
        .is_err()
    {
        warn!(
            room = %room,
            "Extension bot join presence is still routing to another node; continuing"
        );
    }
    routes.retain(|route| !route.is_finished());
}

/// The remote node owning `room`'s actor claim, or `None` when this node runs it.
#[cfg(feature = "clustering")]
pub(crate) async fn extension_room_owner(
    state: &WebSocketState,
    room: &BareJid,
) -> Result<Option<waddle_xmpp::ownership::NodeIdentity>, PlanFailure> {
    use crate::clustering::addressing::Ownership;
    match state
        .deps
        .app_state
        .clustering_claims
        .room_owner(room)
        .await
        .map_err(|_| PlanFailure::OwnershipLookup)?
    {
        Ownership::NotClustered | Ownership::Unclaimed | Ownership::Local => Ok(None),
        Ownership::Stale => Err(PlanFailure::RoomClaimStale),
        Ownership::Remote(owner) => Ok(Some(owner)),
    }
}

/// The host forwards remote-owned rooms before planning; a claim that moved
/// since then must not run here.
#[cfg(feature = "clustering")]
async fn require_local_room(deps: &Deps<'_>, room: &BareJid) -> Result<(), PlanFailure> {
    let Some(state) = deps.web_socket_state else {
        return Ok(());
    };
    match extension_room_owner(state, room).await? {
        None => Ok(()),
        Some(_) => Err(PlanFailure::RoomOwnedRemotely),
    }
}

#[cfg(test)]
pub(super) fn available_bot_nick(occupants: &[OccupantSnapshot]) -> String {
    available_bot_nick_with_base(occupants, "waddle")
}

pub(super) fn available_bot_nick_with_base(
    occupants: &[OccupantSnapshot],
    preferred_base: &str,
) -> String {
    let base = valid_bot_nick_base(preferred_base);
    if !occupants.iter().any(|occupant| occupant.nick == base) {
        return base;
    }
    for suffix in 2.. {
        let candidate = format!("{base}-{suffix}");
        if jid::ResourcePart::new(candidate.as_str()).is_ok()
            && !occupants.iter().any(|occupant| occupant.nick == candidate)
        {
            return candidate;
        }
    }
    unreachable!("unbounded suffix search always returns")
}

fn valid_bot_nick_base(preferred_base: &str) -> String {
    let trimmed = preferred_base.trim();
    if !trimmed.is_empty() && jid::ResourcePart::new(trimmed).is_ok() {
        return trimmed.to_string();
    }

    let mut sanitized = String::new();
    let mut previous_dash = false;
    for ch in trimmed.chars() {
        let replacement = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            Some(ch)
        } else if ch.is_whitespace() || matches!(ch, '/' | '\\' | ':' | '@') {
            Some('-')
        } else {
            None
        };
        let Some(ch) = replacement else {
            continue;
        };
        if ch == '-' {
            if previous_dash {
                continue;
            }
            previous_dash = true;
        } else {
            previous_dash = false;
        }
        sanitized.push(ch);
    }

    let sanitized = sanitized.trim_matches('-');
    if !sanitized.is_empty() && jid::ResourcePart::new(sanitized).is_ok() {
        sanitized.to_string()
    } else {
        "waddle".to_string()
    }
}
