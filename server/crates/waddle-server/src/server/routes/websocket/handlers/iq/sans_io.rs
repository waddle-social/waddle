#[cfg(test)]
use super::iq_to_xml;
use super::{
    bad_request_iq_error, build_iq_error_xml_typed, forbidden_iq_error,
    internal_server_error_iq_error, is_time_query, is_version_query, not_authorized_iq_error,
    service_unavailable_iq_error, stanza_to_xml, warn, ConnectionPhase, FullJid, IqConnState,
    IqHandlerContext, Jid, ProtocolStanzaContext, Session, Stanza, WebSocketState, CARBONS_NS,
};
use crate::call_binding::CallBinding;
use crate::call_teardown_outbox::CallTeardownIntent;
use crate::call_teardown_outbox::CallTeardownOutboxError;
use crate::call_teardown_outbox::TeardownTarget;
use crate::call_waiting_room::{AdmissionGate, AdmissionRequest};
use crate::server::routes::interpret::effects::ImmediateSink;
use crate::server::routes::interpret::DeliveryExecutionContext;
use crate::server::routes::interpret::Deps;
use crate::server::routes::websocket::waiting_room_gate::{admission_error, standing_for_device};
use crate::server::routes::websocket::ResolvedPrincipal;
use waddle_sfu::{
    CallBindingId, CallId, CallsDenial, Identity, MediaCapabilities,
    ParticipantRegistrationExpectation, SfuService,
};
use waddle_xmpp::protocol::handlers::jingle::{MujiPublicationCompletion, PreparedJingle};
use waddle_xmpp::protocol::traits::BindingDispatchOutcome;
use waddle_xmpp::telemetry::attributes::CallSetupFailureReason;
use xmpp_parsers::stanza_error::StanzaError;

struct BoundPublication {
    events: Vec<waddle_xmpp::protocol::OutboundEvent>,
    registration: Option<ParticipantRegistrationExpectation>,
    capabilities: Option<MediaCapabilities>,
    muji_completion: Option<MujiPublicationCompletion>,
    /// The held Muji token's durable incarnation, not a fresh admission
    /// candidate. Post-publication persistence may outlive it.
    muji_binding: Option<(CallId, CallBindingId)>,
}

impl BoundPublication {
    /// The answer to a request the owning tenant's calls policy refused:
    /// nothing was registered and no token was issued.
    fn refused(
        events: Vec<waddle_xmpp::protocol::OutboundEvent>,
        capabilities: Option<MediaCapabilities>,
    ) -> Self {
        Self {
            events,
            registration: None,
            capabilities,
            muji_completion: None,
            muji_binding: None,
        }
    }
}

fn fail_prepared(
    prepared: PreparedJingle,
    reason: CallSetupFailureReason,
    reply: IqHandlerContext<'_>,
    error: StanzaError,
) -> Vec<String> {
    prepared.fail(reason);
    vec![build_iq_error_xml_typed(
        reply.id,
        reply.response_from,
        reply.response_to,
        error,
    )]
}

async fn revalidate_prepared_muji(
    state: &WebSocketState,
    iq: &xmpp_parsers::iq::Iq,
    ctx: &ProtocolStanzaContext<'_>,
    room: &jid::BareJid,
) -> Result<Option<MediaCapabilities>, Box<StanzaError>> {
    let capabilities = match super::jingle_muji_gate::verify_muji_jingle_request(
        state,
        ctx.full_jid,
        iq,
        super::jingle_muji_gate::GateInvocation::PreparedRevalidate,
    )
    .await
    {
        super::jingle_muji_gate::GateOutcome::Allow { media_capabilities } => media_capabilities,
        super::jingle_muji_gate::GateOutcome::Deny(error) => return Err(error),
        super::jingle_muji_gate::GateOutcome::RoomNotLocal { .. } => {
            return Err(Box::new(internal_server_error_iq_error(
                "room ownership changed during call authorization; please retry",
            )));
        }
    };
    let generation = ctx
        .occupant_session
        .ok_or_else(|| Box::new(internal_server_error_iq_error("missing occupant session")))?;
    if let Some(error) = super::jingle_muji_gate::current_muji_generation_error(
        state,
        room,
        ctx.full_jid,
        generation,
    )
    .await
    {
        return Err(Box::new(error));
    }
    Ok(capabilities)
}

/// Whether the requester is a moderator of the room now. `None` when
/// this node no longer holds the room, so the answer is unknown.
async fn room_moderator(
    state: &WebSocketState,
    room: &jid::BareJid,
    requester: &FullJid,
) -> Option<bool> {
    let actor = crate::server::routes::websocket::get_room_actor_result(state, room)
        .await
        .ok()??;
    let snapshot = actor
        .ask(waddle_xmpp::muc::room_actor::GetSnapshot)
        .await
        .ok()?;
    let Some(occupant) = snapshot.room.find_occupant_by_real_jid(requester) else {
        return Some(false);
    };
    Some(
        crate::server::routes::websocket::room_standing::occupant_moderates(
            state,
            room,
            &requester.to_bare(),
            occupant.affiliation,
            occupant.role,
        )
        .await,
    )
}

/// Why a publication rolled back, with what the requester is told.
enum Unpublished {
    Refused(StanzaError),
    /// The negotiation ran but issued no join token.
    NoToken(Vec<waddle_xmpp::protocol::OutboundEvent>),
}

/// Publish a prepared negotiation, and end the call it started if that fails,
/// so that a failed start does not hold one of its tenant's room slots.
async fn publish_prepared_binding(
    state: &WebSocketState,
    reply: IqHandlerContext<'_>,
    iq: &xmpp_parsers::iq::Iq,
    ctx: ProtocolStanzaContext<'_>,
    registry_owner: Option<&waddle_xmpp::registry::LocalConnectionBindingId>,
    prepared: PreparedJingle,
) -> Result<BoundPublication, Vec<String>> {
    let mut unpublished = None;
    let outcome = bind_and_publish(
        state,
        reply,
        iq,
        ctx,
        registry_owner,
        prepared,
        &mut unpublished,
    )
    .await;
    if let (Some(binding), Some(manager)) =
        (unpublished, state.deps.app_state.call_binding_manager())
    {
        if let Err(error) = manager.end_unpublished(&binding).await {
            warn!(binding_id = %binding.id, %error, "could not end a call whose start failed");
        }
    }
    outcome
}

/// Complete the already-validated Jingle negotiation after the durable
/// authority commits its call incarnation. No media preparation or mint
/// occurs for an unauthorized negotiation; the synchronous continuation
/// is guarded by both the exact binding and the connection permit.
/// `unpublished` holds the binding this request created until its
/// publication commits.
async fn bind_and_publish(
    state: &WebSocketState,
    reply: IqHandlerContext<'_>,
    iq: &xmpp_parsers::iq::Iq,
    mut ctx: ProtocolStanzaContext<'_>,
    registry_owner: Option<&waddle_xmpp::registry::LocalConnectionBindingId>,
    mut prepared: PreparedJingle,
    unpublished: &mut Option<CallBinding>,
) -> Result<BoundPublication, Vec<String>> {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Err(fail_prepared(
            prepared,
            CallSetupFailureReason::MediaPreparationFailed,
            reply,
            service_unavailable_iq_error("call binding authority unavailable"),
        ));
    };
    let call_id = prepared.call_id().clone();
    let admission_identities = prepared.admission_identities();
    let room = prepared.muji_room().cloned();
    let allow_new = prepared.allow_new();
    let expected_accept = prepared.expected_accept_binding();
    let existing = match manager.resolve_existing(&call_id).await {
        Ok(existing) => existing,
        Err(error) => {
            warn!(%error, "could not resolve existing call binding");
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::MediaPreparationFailed,
                reply,
                service_unavailable_iq_error("call provider unavailable; please retry"),
            ));
        }
    };
    let existing_id = existing.as_ref().map(|binding| binding.id);
    if !allow_new && (expected_accept.is_none() || expected_accept != existing_id) {
        return Err(fail_prepared(
            prepared,
            CallSetupFailureReason::NotAuthorized,
            reply,
            forbidden_iq_error("Jingle invite belongs to a different call incarnation"),
        ));
    }
    // Recheck the room after the durable lookup, before opening a fresh
    // binding or invoking the provider's expensive preparation path.
    if let Some(room) = room.as_ref() {
        match revalidate_prepared_muji(state, iq, &ctx, room).await {
            Ok(capabilities) => ctx.media_capabilities = capabilities,
            Err(error) => {
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::MembershipCheckFailed,
                    reply,
                    *error,
                ));
            }
        }
    }
    let permit = registry_owner.and_then(|owner| {
        state
            .deps
            .protocol
            .connection_registry
            .local_binding_permit_if_owner(ctx.full_jid, owner)
    });
    let Some(permit) = permit else {
        return Err(fail_prepared(
            prepared,
            CallSetupFailureReason::NotAuthorized,
            reply,
            forbidden_iq_error("resource binding changed before call authorization"),
        ));
    };
    // A connected resource retains its bind-time tenant context, but call
    // policy follows the current declaration of the call's owning tenant.
    // Read it after the asynchronous occupancy check, immediately before
    // admitting a fresh call. A disabled tenant may still use an incumbent.
    let (owner_scope, owner_policy) = match manager.current_owner_policy(&call_id) {
        Ok(policy) => policy,
        Err(error) => {
            warn!(%error, "could not resolve the current owning tenant's call policy");
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::MediaPreparationFailed,
                reply,
                service_unavailable_iq_error("call policy unavailable; please retry"),
            ));
        }
    };
    let mut ctx = ProtocolStanzaContext {
        domain: owner_scope.account_domain(),
        muc_domain: owner_scope.muc_domain(),
        calls: &owner_policy,
        ..ctx
    };
    if let Err(denial) = prepared.admit(&ctx, existing.is_some()) {
        return Ok(BoundPublication::refused(
            prepared.reject_policy(denial),
            ctx.media_capabilities,
        ));
    }
    // Capture the real authenticated starter (not a peer whose token is
    // minted during direct signaling), and all subjects who can redeem a
    // credential. Resolve home tenants independently of the owning room.
    let subjects = match manager.audit_subjects(
        &call_id,
        &admission_identities,
        ctx.occupant_session,
        &state.deps.occupant_id_secret,
    ) {
        Ok(subjects) => subjects,
        Err(error) => {
            warn!(%error, "could not resolve call audit subjects");
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::NotAuthorized,
                reply,
                forbidden_iq_error("call participant tenant unavailable"),
            ));
        }
    };
    let Some(starter) = subjects
        .iter()
        .find(|subject| subject.identity.as_jid() == ctx.full_jid)
    else {
        return Err(fail_prepared(
            prepared,
            CallSetupFailureReason::NotAuthorized,
            reply,
            forbidden_iq_error("call participant identity unavailable"),
        ));
    };
    let gate = if let Some(room) = room.as_ref() {
        let Some(standing) = standing_for_device(state, room, ctx.full_jid, &starter.subject).await
        else {
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::MembershipCheckFailed,
                reply,
                service_unavailable_iq_error("Could not check room standing."),
            ));
        };
        AdmissionGate::Room(standing)
    } else {
        AdmissionGate::Direct
    };
    let request = AdmissionRequest {
        identities: &admission_identities,
        gate,
    };
    let starter = crate::audit_trail::AuditActor::Participant(starter.subject.clone());

    // Once an incumbent was observed, never use fresh admission: if that
    // incarnation ended meanwhile, this request must not create a successor.
    let admission = {
        let _successor_guard = if let Some(room) = room.as_ref().filter(|_| existing_id.is_none()) {
            // A Step 2 refused during old-call cleanup might be followed
            // immediately by Jingle from a fire-and-forget client. After a
            // call that got past its setup, require the exact occupant to have
            // successfully advertised active contents. The completion lock
            // prevents the old sweep from finishing between this check and
            // the binding CAS. Never carry it across provider preparation.
            let guard =
                crate::server::routes::call_thread_end::CallThreadRoomGuard::acquire(state, room)
                    .await;
            let advertised = async {
                let store = manager.binding_outbox(&call_id)?;
                if !store.successor_must_advertise(&call_id).await.ok()? {
                    return Some(true);
                }
                let actor = crate::server::routes::websocket::get_room_actor_result(state, room)
                    .await
                    .ok()??;
                let snapshot = actor
                    .ask(waddle_xmpp::muc::room_actor::GetSnapshot)
                    .await
                    .ok()?;
                let occupant = snapshot.room.find_occupant_by_real_jid(ctx.full_jid)?;
                Some(
                    snapshot.room.session_generation(ctx.full_jid) == ctx.occupant_session
                        && snapshot
                            .room
                            .muji_for_session(&occupant.nick, ctx.full_jid)
                            .is_some_and(|muji| muji.is_active()),
                )
            }
            .await;
            if advertised != Some(true) {
                if let AdmissionGate::Room(standing) = gate {
                    let device = Identity::from_jid(ctx.full_jid.clone());
                    let checked = manager
                        .check_marker(call_id.clone(), room.clone(), device, standing)
                        .await;
                    if let Err(error) = checked {
                        if let Some(refusal) = admission_error(&error) {
                            return Err(fail_prepared(
                                prepared,
                                CallSetupFailureReason::NotAuthorized,
                                reply,
                                refusal,
                            ));
                        }
                        warn!(%error, "could not check the waiting room before Muji preparation");
                    }
                }
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::MembershipCheckFailed,
                    reply,
                    service_unavailable_iq_error(
                        "restart Muji preparation before retrying the call",
                    ),
                ));
            }
            Some(guard)
        } else {
            None
        };
        let admit = || async {
            match existing_id {
                Some(expected) => {
                    manager
                        .admit_exact_for_participants(&call_id, expected, request)
                        .await
                }
                None => {
                    manager
                        .admit_for_participants(&call_id, allow_new, request, &starter)
                        .await
                }
            }
        };
        match (admit().await, room.as_ref()) {
            // A room moderator may join the room's locked call.
            (Err(error), Some(room)) if error.call_locked() => {
                match room_moderator(state, room, ctx.full_jid).await {
                    Some(true) => {
                        let moderator = Identity::from_jid(ctx.full_jid.clone());
                        match manager.admit_moderator(&call_id, &moderator).await {
                            Ok(()) => admit().await,
                            Err(error) => Err(error),
                        }
                    }
                    Some(false) => Err(error),
                    None => {
                        return Err(fail_prepared(
                            prepared,
                            CallSetupFailureReason::MembershipCheckFailed,
                            reply,
                            internal_server_error_iq_error(
                                "room ownership changed during call authorization; please retry",
                            ),
                        ));
                    }
                }
            }
            (admission, _) => admission,
        }
    };
    // Terminal cleanup belongs before the XEP-0272 preparing/active
    // advertisement. Never consume it here: a predecessor which ended
    // between that advertisement and Jingle initiation would otherwise
    // erase the sender's presence and still return a successor token.
    let binding = match admission {
        Ok(binding) => binding,
        Err(error) => {
            // The binding store counted the tenant's calls in the transaction
            // that would have started this one.
            if let Some(limit) = error.room_limit() {
                return Ok(BoundPublication::refused(
                    prepared.reject_policy(CallsDenial::RoomLimit { limit }),
                    ctx.media_capabilities,
                ));
            }
            if let Some(refusal) = admission_error(&error) {
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::NotAuthorized,
                    reply,
                    refusal,
                ));
            }
            warn!(%error, "durable call admission refused");
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::MediaPreparationFailed,
                reply,
                service_unavailable_iq_error("call unavailable; please retry"),
            ));
        }
    };
    if binding.only_started() {
        *unpublished = Some(binding.clone());
    }
    if !permit.is_active() || manager.router().binding_id(&call_id) != Some(binding.id) {
        return Err(fail_prepared(
            prepared,
            CallSetupFailureReason::NotAuthorized,
            reply,
            forbidden_iq_error("call or resource binding changed before publication"),
        ));
    }
    if let Some(room) = room.as_ref() {
        match revalidate_prepared_muji(state, iq, &ctx, room).await {
            Ok(capabilities) => ctx.media_capabilities = capabilities,
            Err(error) => {
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::MembershipCheckFailed,
                    reply,
                    *error,
                ));
            }
        }
        if !permit.is_active() || manager.router().binding_id(&call_id) != Some(binding.id) {
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::NotAuthorized,
                reply,
                forbidden_iq_error("call or resource binding changed before media preparation"),
            ));
        }
        // No policy-refused Muji initiate should perform provider I/O. A
        // declaration may have changed during admission or actor checks;
        // read it again before asking the SFU to prepare media.
        let (current_scope, current_policy) = match manager.current_owner_policy(&call_id) {
            Ok(policy) => policy,
            Err(error) => {
                warn!(%error, "could not recheck call policy before media preparation");
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::MediaPreparationFailed,
                    reply,
                    service_unavailable_iq_error("call policy unavailable; please retry"),
                ));
            }
        };
        let policy_ctx = ProtocolStanzaContext {
            domain: current_scope.account_domain(),
            muc_domain: current_scope.muc_domain(),
            calls: &current_policy,
            ..ctx
        };
        if let Err(denial) = prepared.admit(&policy_ctx, true) {
            return Ok(BoundPublication::refused(
                prepared.reject_policy(denial),
                ctx.media_capabilities,
            ));
        }
        // The router captures the exact durable incarnation in this
        // expectation before any asynchronous provider observations.
        ctx.participant_registration =
            match super::jingle_muji_gate::admitted_participant_registration_expectation(
                state,
                room,
                ctx.full_jid,
            )
            .await
            {
                Ok(expected) => Some(expected),
                Err(error) => {
                    return Err(fail_prepared(
                        prepared,
                        CallSetupFailureReason::MediaPreparationFailed,
                        reply,
                        *error,
                    ));
                }
            };
        match revalidate_prepared_muji(state, iq, &ctx, room).await {
            Ok(capabilities) => ctx.media_capabilities = capabilities,
            Err(error) => {
                return Err(fail_prepared(
                    prepared,
                    CallSetupFailureReason::MembershipCheckFailed,
                    reply,
                    *error,
                ));
            }
        }
    } else {
        if let Some(blocked) =
            peer_jingle_blocklist_reply_inner(state, ctx.full_jid, iq, ctx.domain, false).await
        {
            let (reason, frame) = match blocked {
                PeerJingleBlocklistReply::Bounce(stanza) => {
                    (CallSetupFailureReason::PeerBlocked, stanza_to_xml(&stanza))
                }
                PeerJingleBlocklistReply::Error(error) => (
                    CallSetupFailureReason::MembershipCheckFailed,
                    build_iq_error_xml_typed(
                        reply.id,
                        reply.response_from,
                        reply.response_to,
                        error,
                    ),
                ),
            };
            prepared.fail(reason);
            return Err(vec![frame]);
        }
    }
    // Both paths may have waited since initial admission. Use the latest
    // owning-tenant limits and token lifetime for the final publication.
    // The existing binding exception covers only disabled-new-call policy;
    // the durable publication transaction still checks its drain deadline.
    let (owner_scope, owner_policy) = match manager.current_owner_policy(&call_id) {
        Ok(policy) => policy,
        Err(error) => {
            warn!(%error, "could not recheck call policy before publication");
            return Err(fail_prepared(
                prepared,
                CallSetupFailureReason::MediaPreparationFailed,
                reply,
                service_unavailable_iq_error("call policy unavailable; please retry"),
            ));
        }
    };
    let ctx = ProtocolStanzaContext {
        domain: owner_scope.account_domain(),
        muc_domain: owner_scope.muc_domain(),
        calls: &owner_policy,
        ..ctx
    };
    if let Err(denial) = prepared.admit(&ctx, true) {
        return Ok(BoundPublication::refused(
            prepared.reject_policy(denial),
            ctx.media_capabilities,
        ));
    }
    // Hold the owning tenant's write fence through synchronous publication
    // and commit before any returned token-bearing event is interpreted.
    // The continuation runs on the tenant's writer thread, so it owns its
    // inputs: the context is rebuilt from copies of the borrowed fields.
    let (full_jid, calls) = (ctx.full_jid.clone(), *ctx.calls);
    let publication_scope = owner_scope.clone();
    let (occupant_session, participant_registration, media_capabilities, tenant) = (
        ctx.occupant_session,
        ctx.participant_registration,
        ctx.media_capabilities,
        ctx.tenant,
    );
    // The admission records what this token lets its holder do. The room's
    // voice was last derived just above for the requester, the only subject
    // of a room call; a direct call has no viewers.
    let subjects: Vec<_> = subjects
        .into_iter()
        .map(|subject| {
            let media_access = match media_capabilities {
                Some(capabilities) if subject.identity.as_jid() == &full_jid => {
                    capabilities.media_access()
                }
                _ => waddle_sfu::MediaAccess::Publisher,
            };
            subject.admit(media_access)
        })
        .collect();
    let binding_id = binding.id;
    let notice_context = room.map(|room| {
        let language = crate::call_notices::owner_language(state, &room);
        (room, language, state.deps.occupant_id_secret.clone())
    });
    let tenant_resolver = std::sync::Arc::clone(&state.deps.app_state.tenant_resolver);
    // The writer needs `None` to roll back admission. Carry the answer
    // separately so it survives that rollback.
    let (refusal_tx, mut refusal_rx) = tokio::sync::oneshot::channel();
    let published = manager
        .publish_admission(
            &call_id,
            binding_id,
            request,
            &subjects,
            move |sfu, admitted, notices| {
                if let Err(denial) = admitted {
                    return Some(Err(prepared.reject_policy(denial)));
                }
                permit
                    .start_if_current(move || {
                        // The owner's visitors switch is read here, after the
                        // waits for the call and the writer: one turned off
                        // since the request arrived keeps a visitor out.
                        let closed = notice_context.as_ref().and_then(|(room, _, _)| {
                            super::visitor_calls::closed_to(
                                &tenant_resolver,
                                room,
                                &full_jid.to_bare(),
                            )
                        });
                        if let Some(error) = closed {
                            prepared.fail(CallSetupFailureReason::NotAuthorized);
                            let _ = refusal_tx.send(Unpublished::Refused(error));
                            return None;
                        }
                        let ctx = ProtocolStanzaContext {
                            domain: publication_scope.account_domain(),
                            muc_domain: publication_scope.muc_domain(),
                            full_jid: &full_jid,
                            occupant_session,
                            participant_registration,
                            media_capabilities,
                            calls: &calls,
                            tenant,
                        };
                        // Build the active consent notices under the binding
                        // fence before minting. Use the same response batch as
                        // session-accept, not a mailbox that it could overtake.
                        let notice_events = match (notices.as_slice(), &notice_context) {
                            // An incumbent without active notices can admit
                            // participants while its call settings are refused.
                            ([], _) => Some(Vec::new()),
                            (notices, Some((room, Ok(language), secret))) => {
                                Some(crate::call_notices::join_events(
                                    notices, room, &full_jid, language, secret,
                                ))
                            }
                            (_, Some((room, Err(error), _))) => {
                                warn!(%room, %error, "could not resolve the owning tenant's notice language");
                                None
                            }
                            (_, None) => {
                                warn!("active consent notices require a room call");
                                None
                            }
                        };
                        let Some(mut notice_events) = notice_events else {
                            prepared.fail(CallSetupFailureReason::MediaPreparationFailed);
                            let _ = refusal_tx.send(Unpublished::Refused(service_unavailable_iq_error(
                                "active consent notices unavailable; please retry",
                            )));
                            return None;
                        };
                        let mut publication = prepared.resume(&ctx, binding_id, sfu);
                        if !publication.issued_token() {
                            let _ = refusal_tx.send(Unpublished::NoToken(publication.events));
                            return None;
                        }
                        if publication.muji_completion.is_some() {
                            notice_events.append(&mut publication.events);
                            publication.events = notice_events;
                        }
                        Some(Ok(publication))
                    })
                    .flatten()
            },
        )
        .await;
    let error = match published {
        Ok(Some(Err(refusal))) => {
            return Ok(BoundPublication::refused(refusal, ctx.media_capabilities));
        }
        Ok(Some(Ok(publication))) => {
            *unpublished = None;
            if let Some(completion) = publication.direct_completion {
                completion.complete();
            }
            let muji_binding = publication
                .muji_completion
                .as_ref()
                .map(|_| (call_id, binding.id));
            return Ok(BoundPublication {
                events: publication.events,
                registration: ctx.participant_registration,
                capabilities: ctx.media_capabilities,
                muji_completion: publication.muji_completion,
                muji_binding,
            });
        }
        Ok(None) => match refusal_rx.try_recv() {
            Ok(Unpublished::Refused(error)) => error,
            Ok(Unpublished::NoToken(answer)) => {
                return Ok(BoundPublication::refused(answer, ctx.media_capabilities));
            }
            Err(_) => {
                return Err(vec![build_iq_error_xml_typed(
                    reply.id,
                    reply.response_from,
                    reply.response_to,
                    forbidden_iq_error("call or resource binding changed before publication"),
                )]);
            }
        },
        Err(error) => admission_error(&error).unwrap_or_else(|| {
            warn!(%error, "durable call publication refused");
            service_unavailable_iq_error("could not publish call; please retry")
        }),
    };
    // The held events were discarded. Roll back only this Muji attempt's
    // registration revision.
    if let Some(expected) = ctx.participant_registration {
        let identity = Identity::from_jid(ctx.full_jid.clone());
        let _ = manager
            .router()
            .rollback_participant_registration(&call_id, &identity, expected);
    }
    Err(vec![build_iq_error_xml_typed(
        reply.id,
        reply.response_from,
        reply.response_to,
        error,
    )])
}

/// Final authorization of a held token after Muji's displaced-media outbox
/// writes and actor checks. A terminal transition, a drain cutoff or the
/// owner switching visitors off can win that wait; neither an absent route
/// nor a replacement may receive the original token. Rollback uses the exact
/// prepared registration fence.
async fn confirm_held_muji_binding(
    state: &WebSocketState,
    room: &jid::BareJid,
    call_id: &CallId,
    binding_id: CallBindingId,
    full_jid: &FullJid,
    registry_owner: Option<&waddle_xmpp::registry::LocalConnectionBindingId>,
    registration: Option<ParticipantRegistrationExpectation>,
) -> Result<(), Box<StanzaError>> {
    let mut refusal = None;
    let current = if let Some(manager) = state.deps.app_state.call_binding_manager() {
        let identities = [Identity::from_jid(full_jid.clone())];
        let standing =
            match manager.audit_subject(call_id, full_jid, &state.deps.occupant_id_secret) {
                Ok(subject) => standing_for_device(state, room, full_jid, &subject).await,
                Err(_) => None,
            };
        let admitted = match standing {
            Some(standing) => {
                manager
                    .admit_exact_for_participants(
                        call_id,
                        binding_id,
                        AdmissionRequest {
                            identities: &identities,
                            gate: AdmissionGate::Room(standing),
                        },
                    )
                    .await
            }
            None => Err(crate::call_binding_runtime::CallBindingManagerError::StandingUnavailable),
        };
        match admitted {
            Ok(binding) => {
                binding.id == binding_id && manager.router().binding_id(call_id) == Some(binding_id)
            }
            Err(error) => {
                refusal = admission_error(&error);
                warn!(%error, "held Muji token no longer has an admissible call incarnation");
                false
            }
        }
    } else {
        false
    };
    let owner_current = registry_owner
        .and_then(|owner| {
            state
                .deps
                .protocol
                .connection_registry
                .local_binding_permit_if_owner(full_jid, owner)
        })
        .is_some_and(|permit| permit.is_active());
    if refusal.is_none() {
        refusal = super::visitor_calls::closed_to(
            &state.deps.app_state.tenant_resolver,
            room,
            &full_jid.to_bare(),
        );
    }
    if current && owner_current && refusal.is_none() {
        return Ok(());
    }
    if let (Some(expected), Some(sfu)) = (registration, state.deps.protocol.sfu.as_ref()) {
        let identity = Identity::from_jid(full_jid.clone());
        let _ = sfu.rollback_participant_registration(call_id, &identity, expected);
    }
    Err(Box::new(refusal.unwrap_or_else(|| {
        service_unavailable_iq_error(
            "call or resource binding ended before token delivery; please retry",
        )
    })))
}

enum FollowupResolution {
    NotFollowup,
    Missing,
    Bound(crate::call_binding::CallBinding),
    /// A 1:1 hang-up between two parties the live durable binding admitted,
    /// while the in-memory registry knows neither: a server restarted, and
    /// the registry is rebuilt from the provider only later (#3719). The
    /// terminate is forwarded to the peer; there is no registration to undo.
    AdmittedUnregistered,
}

/// Resolve both legacy direct-party candidates without modifying the provider,
/// then select the same membership precedence as the pure terminate handler.
/// The caller subsequently holds the selected exact binding while dispatching.
async fn resolve_bound_followups(
    state: &WebSocketState,
    iq: &xmpp_parsers::iq::Iq,
    full_jid: &FullJid,
    domain: &str,
    muc_domain: Option<&str>,
) -> Result<FollowupResolution, Box<StanzaError>> {
    use waddle_xmpp::protocol::handlers::jingle::{
        calls_mixer_jid, room_is_on_local_muc_service, scoped_call_id,
    };
    use xmpp_parsers::jingle::{Action, Jingle};
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Ok(FollowupResolution::NotFollowup);
    };
    let xmpp_parsers::iq::Iq::Set {
        payload,
        to: Some(peer),
        ..
    } = iq
    else {
        return Ok(FollowupResolution::NotFollowup);
    };
    let Ok(jingle) = Jingle::try_from(payload.clone()) else {
        return Ok(FollowupResolution::NotFollowup);
    };
    if matches!(
        jingle.action,
        Action::SessionInitiate | Action::SessionAccept
    ) {
        return Ok(FollowupResolution::NotFollowup);
    }
    let mixer = calls_mixer_jid(domain);
    let error = |_error: crate::call_binding_runtime::CallBindingManagerError| {
        Box::new(service_unavailable_iq_error(
            "call provider unavailable; please retry",
        ))
    };
    if peer.to_bare() == mixer {
        let room = super::jingle_muji_gate::relayed_muji_room(iq)
            .or_else(|| state.muji_session_rooms.room_of(full_jid, &jingle.sid.0));
        let Some(room) = room else {
            return Ok(FollowupResolution::Missing);
        };
        if !room_is_on_local_muc_service(&room, muc_domain) {
            return Ok(FollowupResolution::NotFollowup);
        }
        let Ok(call) = CallId::try_new(room.to_string()) else {
            return Ok(FollowupResolution::NotFollowup);
        };
        return Ok(manager
            .resolve_existing(&call)
            .await
            .map_err(error)?
            .map_or(FollowupResolution::Missing, FollowupResolution::Bound));
    }
    if peer.domain() != full_jid.domain() || waddle_xmpp::xep::xep0272::find_muji(payload).is_some()
    {
        return Ok(FollowupResolution::NotFollowup);
    }
    let Ok(peer_full) = peer.clone().try_into_full() else {
        return Ok(FollowupResolution::NotFollowup);
    };
    let sender = full_jid.to_bare();
    let peer_bare = peer.to_bare();
    let sender_identity = Identity::from_jid(full_jid.clone());
    let peer_identity = Identity::from_jid(peer_full);
    let candidates = if sender == peer_bare {
        vec![sender]
    } else {
        vec![sender, peer_bare]
    };
    let mut resolved = Vec::new();
    for party in candidates {
        if let Ok(call) = scoped_call_id(&party, &jingle.sid.0) {
            if let Some(binding) = manager.resolve_existing(&call).await.map_err(error)? {
                if let Some(provider) = manager.router().bound_sfu(&call, binding.id) {
                    let participants = provider.service.direct_call_parties(&call);
                    resolved.push((binding, participants));
                }
            }
        }
    }
    if jingle.action == Action::SessionTerminate
        && resolved
            .iter()
            .all(|(_, participants)| participants.is_empty())
    {
        let live: Vec<_> = resolved
            .iter()
            .map(|(binding, _)| binding)
            .filter(|binding| {
                binding.end.is_none() && binding.termination_requested_at_ms.is_none()
            })
            .collect();
        if !live.is_empty() {
            // Each such terminate costs a durable read; charge it first.
            if let Err(exceeded) = state
                .deps
                .protocol
                .direct_unregistered_terminate_rate_limit
                .check_and_record(&full_jid.to_bare())
            {
                // As the Jingle handler's own terminate budget answers.
                tracing::warn!(jid = %full_jid.to_bare(), %exceeded, "rate-limit dropped session-terminate");
                waddle_xmpp::telemetry::call::increment_call_control_rate_limited(
                    waddle_xmpp::telemetry::attributes::CallControlRateLimitedSurface::Terminate,
                );
                return Err(Box::new(StanzaError::new(
                    xmpp_parsers::stanza_error::ErrorType::Cancel,
                    xmpp_parsers::stanza_error::DefinedCondition::PolicyViolation,
                    "en",
                    "session-terminate rate limit exceeded",
                )));
            }
        }
        for binding in live {
            if in_call_together(manager, binding, &sender_identity, &peer_identity).await {
                return Ok(FollowupResolution::AdmittedUnregistered);
            }
        }
    }
    let selected = if jingle.action == Action::SessionTerminate {
        resolved
            .iter()
            .find(|(_, participants)| {
                participants.contains(&sender_identity) && participants.contains(&peer_identity)
            })
            .or_else(|| {
                resolved.iter().find(|(_, participants)| {
                    !participants.is_empty() && participants.iter().all(|p| p == &sender_identity)
                })
            })
            .or_else(|| {
                resolved
                    .iter()
                    .find(|(_, participants)| !participants.is_empty())
            })
    } else {
        resolved.first()
    };
    Ok(
        selected.map_or(FollowupResolution::Missing, |(binding, _)| {
            FollowupResolution::Bound(binding.clone())
        }),
    )
}

/// Whether the live durable `binding` shows `sender` and `peer` in the call:
/// both admitted, `sender` joined its media, `peer` still in it. Read only
/// for a hang-up the registry cannot place; an unreadable record is no
/// proof, and the hang-up is answered as before.
async fn in_call_together(
    manager: &crate::call_binding_runtime::CallBindingManager,
    binding: &crate::call_binding::CallBinding,
    sender: &Identity,
    peer: &Identity,
) -> bool {
    match manager
        .participant_snapshot_for_call(&binding.call_id, binding.id)
        .await
    {
        // Admitted is not enough: an invitee a superseding initiate replaced
        // stays admitted. The sender must have joined the media, and the
        // peer must still be in it, so a duplicate or glare terminate of a
        // session already ended is answered unknown-session as before.
        Ok(Some(snapshot)) => {
            snapshot.has_admission_for(sender)
                && snapshot.has_admission_for(peer)
                && snapshot.has_joined(sender)
                && snapshot.is_in_call(peer)
        }
        Ok(None) => false,
        Err(error) => {
            tracing::debug!(%error, call = %binding.call_id, "no durable admissions for a 1:1 hang-up");
            false
        }
    }
}

/// Whether any serialized reply frame is an IQ of `type='error'`.
fn frames_contain_iq_error(frames: &[String]) -> bool {
    frames.iter().any(|frame| {
        frame
            .parse::<xmpp_parsers::minidom::Element>()
            .is_ok_and(|element| element.name() == "iq" && element.attr("type") == Some("error"))
    })
}

pub(super) fn events_contain_iq_error(events: &[waddle_xmpp::protocol::OutboundEvent]) -> bool {
    use waddle_xmpp::protocol::OutboundEvent;
    use waddle_xmpp::Stanza;
    events.iter().any(|event| {
        let OutboundEvent::SendStanza(stanza) = event else {
            return false;
        };
        matches!(
            stanza.as_ref(),
            Stanza::Iq(iq) if matches!(iq.as_ref(), xmpp_parsers::iq::Iq::Error { .. })
        )
    })
}

/// Dispatch an IQ whose payload namespace has a registered handler in
/// the protocol dispatcher.
///
/// Returns `Some(frames)` when a registered handler owned the IQ —
/// even when `frames` is empty. An empty `Some` is a legitimate,
/// terminal outcome: a handler may forward the stanza to a peer
/// (`OutboundEvent::RouteToConnection`) and produce no synchronous
/// frame for the sender (e.g. XEP-0166 Jingle 1:1 `session-initiate`,
/// which the peer's client answers). The caller MUST treat `Some(_)`
/// as final and NOT fall through to the unhandled-IQ branch, otherwise
/// a successfully-forwarded call IQ is wrongly answered with
/// `service-unavailable`.
///
/// Returns `None` only when no registered handler claims the
/// namespace, so the caller can continue to the remaining (disco,
/// misc, MUC, pubsub) branches.
pub(super) async fn handle_sans_io_iq(
    ctx: IqHandlerContext<'_>,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
) -> Option<Vec<String>> {
    // Boxed for the same reason as `interpret`: the IQ dispatcher and the
    // frame handler above it would each carry this future by value in their
    // poll frames.
    Box::pin(handle_sans_io_iq_with_relay_override(
        ctx,
        state,
        authenticated_session,
        phase,
        conn_state,
        MujiActionCharge::Due,
        None,
    ))
    .await
}

/// [`handle_sans_io_iq`] for a Jingle request whose caller had to do work of
/// its own first, and so charged the sender with [`charge_muji_action`]
/// before that work.
pub(super) async fn handle_charged_jingle_iq(
    ctx: IqHandlerContext<'_>,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
) -> Option<Vec<String>> {
    Box::pin(handle_sans_io_iq_with_relay_override(
        ctx,
        state,
        authenticated_session,
        phase,
        conn_state,
        MujiActionCharge::Taken,
        None,
    ))
    .await
}

/// Whether the sender of a request is still to be charged for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MujiActionCharge {
    Due,
    Taken,
}

async fn handle_sans_io_iq_with_relay_override(
    ctx: IqHandlerContext<'_>,
    state: &WebSocketState,
    authenticated_session: Option<&Session>,
    phase: &ConnectionPhase,
    conn_state: &mut IqConnState<'_>,
    charge: MujiActionCharge,
    muji_relay_override: Option<MujiRelayOutcome>,
) -> Option<Vec<String>> {
    let iq = ctx.iq;
    let id = ctx.id;
    let payload_ns = ctx.payload_ns;
    let domain = ctx.domain;
    let response_from = ctx.response_from;
    let response_to = ctx.response_to;

    // Sans-I/O dispatch: if the IQ namespace has a registered handler in
    // the protocol dispatcher, route through it and translate the emitted
    // OutboundEvents into outbound XML frames via `interpret()`.
    //
    // Handlers that still need async I/O (for example MAM, Jingle, disco,
    // and any other namespaces not yet registered with the dispatcher)
    // continue to fall through to the legacy string-matching branches
    // below until the two-phase async callback machinery lands.
    let carbons_toggle = match iq {
        xmpp_parsers::iq::Iq::Set { payload: e, .. }
            if e.ns() == CARBONS_NS && (e.name() == "enable" || e.name() == "disable") =>
        {
            Some(e.name() == "enable")
        }
        _ => None,
    };
    if state.deps.protocol.dispatcher.has_iq_handler(payload_ns) {
        if payload_ns == waddle_xmpp::xep::NS_VERSION && !is_version_query(iq) {
            return Some(vec![build_iq_error_xml_typed(
                id,
                response_from,
                response_to,
                bad_request_iq_error("Malformed IQ payload."),
            )]);
        }
        if payload_ns == waddle_xmpp::xep::NS_VERSION
            && iq
                .to()
                .is_some_and(|target| target.to_bare().as_str() != domain)
        {
            return Some(vec![build_iq_error_xml_typed(
                id,
                response_from,
                response_to,
                service_unavailable_iq_error("Service unavailable at this address."),
            )]);
        }
        if payload_ns == waddle_xmpp::xep::NS_TIME {
            if !is_time_query(iq) {
                return Some(vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    bad_request_iq_error("Malformed IQ payload."),
                )]);
            }
            if iq
                .to()
                .is_some_and(|target| target.to_bare().as_str() != domain)
            {
                return Some(vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    service_unavailable_iq_error("Service unavailable at this address."),
                )]);
            }
        }
        let Some(full_jid) = phase.bound_jid() else {
            return Some(vec![build_iq_error_xml_typed(
                id,
                response_from,
                response_to,
                not_authorized_iq_error("Authentication required."),
            )]);
        };
        // XEP-0272 puts `<muji room/>` only on the initiate; a hangup names its
        // session by `sid` alone. Resolve it through the session this replica
        // accepted, so it is located, relayed and cleared like a terminate that
        // carries the room, wherever the room is owned.
        let resolved_terminate;
        let iq = match (payload_ns == waddle_xmpp::xep::xep0166::NS_JINGLE)
            .then(|| super::jingle_muji_gate::plain_mixer_terminate_sid(iq, domain))
            .flatten()
            .and_then(|sid| state.muji_session_rooms.room_of(full_jid, &sid))
        {
            Some(room) => {
                resolved_terminate = super::jingle_muji_gate::with_muji_room(iq, &room);
                &resolved_terminate
            }
            None => iq,
        };
        if payload_ns == waddle_xmpp::xep::xep0166::NS_JINGLE {
            if let Some(reply) = peer_jingle_blocklist_reply(state, full_jid, iq, domain).await {
                return Some(vec![match reply {
                    PeerJingleBlocklistReply::Bounce(stanza) => stanza_to_xml(&stanza),
                    PeerJingleBlocklistReply::Error(error) => {
                        build_iq_error_xml_typed(id, response_from, response_to, error)
                    }
                }]);
            }
            let refused = match charge {
                MujiActionCharge::Due => pre_dispatch_muji_rate_limit_error(state, full_jid, iq),
                MujiActionCharge::Taken => None,
            };
            if let Some(rate_limit_error) = refused {
                return Some(vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    rate_limit_error,
                )]);
            }
        }
        if let Some(enabled) = carbons_toggle {
            #[cfg(test)]
            super::conn_state::wait_before_resource_metadata_write().await;
            let Some(owner) = conn_state.registry_owner.filter(|owner| {
                state
                    .deps
                    .protocol
                    .connection_registry
                    .set_carbons_enabled_if_owner(full_jid, owner, enabled)
            }) else {
                return Some(vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    service_unavailable_iq_error("Resource binding unavailable."),
                )]);
            };
            *conn_state.carbons_enabled = enabled;
            mirror_remote_carbons_update(state, full_jid, owner, enabled).await;
        }
        let muji_terminate_room = super::jingle_muji_gate::muji_session_terminate_room(iq);
        // A Muji initiate from this connection must still hold the room's
        // CURRENT occupancy for its full JID (#1703): a superseded
        // connection's initiate would otherwise mint a token and rebind the
        // SFU registration over the replacement's. Terminates are fenced by
        // the registry's occupant+sid gate instead. Mirrors the relayed path.
        // XMPP-native MUC-call membership gate (XEP-0272 Muji): a
        // session may only mint a LiveKit JWT for a room it has
        // actually joined through the XEP-0045 path. The pure
        // dispatcher in `waddle-xmpp` has no handle to the room
        // registry, so the check has to happen here before
        // dispatch. The gate triggers on the Jingle namespace and
        // only when the embedded `<jingle/>` carries a `<muji/>`
        // child — 1:1 Jingle traffic passes through untouched.
        let mut media_capabilities = None;
        let record_initiated_session = || {
            if let Some((sid, room)) = super::jingle_muji_gate::muji_initiate_session(iq) {
                state.muji_session_rooms.record(
                    &state.deps.protocol.connection_registry,
                    full_jid,
                    &sid,
                    &room,
                );
            }
        };
        if payload_ns == waddle_xmpp::xep::xep0166::NS_JINGLE {
            match super::jingle_muji_gate::verify_muji_jingle_request(
                state,
                full_jid,
                iq,
                super::jingle_muji_gate::GateInvocation::ClientOrigin,
            )
            .await
            {
                super::jingle_muji_gate::GateOutcome::Allow {
                    media_capabilities: gate_capabilities,
                } => {
                    // Authorization produced the grant: the Jingle
                    // handler's Muji mint consumes exactly the
                    // capabilities the gate derived from the sender's
                    // current XEP-0045 role.
                    media_capabilities = gate_capabilities;
                }
                super::jingle_muji_gate::GateOutcome::Deny(stanza_error) => {
                    return Some(vec![build_iq_error_xml_typed(
                        id,
                        response_from,
                        response_to,
                        *stanza_error,
                    )]);
                }
                super::jingle_muji_gate::GateOutcome::RoomNotLocal { room_jid } => {
                    // #1445: no room actor in this process. On a
                    // clustered deployment the room may be alive on the
                    // claim-owning node — relay the Muji IQ there
                    // instead of answering for a room that exists
                    // elsewhere.
                    let reply = IqReplyAddressing {
                        id,
                        response_from,
                        response_to,
                    };
                    let relay_outcome = match muji_relay_override {
                        Some(outcome) => outcome,
                        None => {
                            relay_muji_to_room_owner(
                                state,
                                conn_state,
                                full_jid,
                                iq,
                                &room_jid,
                                reply,
                                authenticated_session
                                    .and_then(|session| session.authenticated_principal_ref().ok()),
                            )
                            .await
                        }
                    };
                    if let Some(frames) = resolve_muji_relay_outcome(
                        state,
                        &room_jid,
                        full_jid,
                        Some(*conn_state.occupancy_session),
                        super::jingle_muji_gate::muji_session_terminate_session(iq).as_ref(),
                        relay_outcome,
                        IqReplyAddressing {
                            id,
                            response_from,
                            response_to,
                        },
                    )
                    .await
                    {
                        if !frames_contain_iq_error(&frames) {
                            record_initiated_session();
                        }
                        return Some(frames);
                    }
                }
            }
        }
        if muji_terminate_room.is_none() {
            if let Some(room) = super::jingle_muji_gate::relayed_muji_room(iq) {
                match super::jingle_muji_gate::relayed_muji_generation_is_current(
                    state,
                    &room,
                    full_jid,
                    *conn_state.occupancy_session,
                )
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return Some(vec![build_iq_error_xml_typed(
                            ctx.id,
                            ctx.response_from,
                            ctx.response_to,
                            forbidden_iq_error(
                                "occupant session was replaced; rejoin before retrying",
                            ),
                        )]);
                    }
                    Err(()) => {
                        return Some(vec![build_iq_error_xml_typed(
                            ctx.id,
                            ctx.response_from,
                            ctx.response_to,
                            internal_server_error_iq_error(
                                "could not verify the current occupant session; please retry",
                            ),
                        )]);
                    }
                }
            }
        }
        // Manager-enabled Jingle dispatch pauses after pure authorization;
        // only its admitted continuation may prepare or publish media. The
        // direct legacy seam remains for tests without a binding authority.
        let durable_jingle = payload_ns == waddle_xmpp::xep::xep0166::NS_JINGLE
            && state.deps.app_state.call_binding_manager().is_some();
        let prepare_room = if durable_jingle {
            None
        } else {
            super::jingle_muji_gate::muji_session_initiate_room(iq)
        };
        let mut participant_registration = if let Some(room) = prepare_room {
            let registration = match super::jingle_muji_gate::participant_registration_expectation(
                state, &room, full_jid,
            )
            .await
            {
                Ok(registration) => registration,
                Err(error) => {
                    return Some(vec![build_iq_error_xml_typed(
                        id,
                        response_from,
                        response_to,
                        *error,
                    )]);
                }
            };
            match super::jingle_muji_gate::verify_muji_jingle_request(
                state,
                full_jid,
                iq,
                super::jingle_muji_gate::GateInvocation::RelayedReplay,
            )
            .await
            {
                super::jingle_muji_gate::GateOutcome::Allow {
                    media_capabilities: current_capabilities,
                } => media_capabilities = current_capabilities,
                super::jingle_muji_gate::GateOutcome::Deny(error) => {
                    return Some(vec![build_iq_error_xml_typed(
                        id,
                        response_from,
                        response_to,
                        *error,
                    )]);
                }
                super::jingle_muji_gate::GateOutcome::RoomNotLocal { .. } => {
                    return Some(vec![build_iq_error_xml_typed(
                        id,
                        response_from,
                        response_to,
                        internal_server_error_iq_error(
                            "room ownership changed during media preparation; please retry",
                        ),
                    )]);
                }
            }
            if let Some(error) = super::jingle_muji_gate::current_muji_generation_error(
                state,
                &room,
                full_jid,
                *conn_state.occupancy_session,
            )
            .await
            {
                return Some(vec![build_iq_error_xml_typed(
                    id,
                    response_from,
                    response_to,
                    error,
                )]);
            }
            Some(registration)
        } else {
            None
        };
        let reply_context = ctx;
        let (reply_id, reply_from, reply_to) = (ctx.id, ctx.response_from, ctx.response_to);
        let ctx = ProtocolStanzaContext {
            participant_registration,
            domain,
            full_jid,
            media_capabilities,
            muc_domain: conn_state
                .tenant
                .serves_rooms()
                .then_some(conn_state.tenant.services().muc.as_str()),
            calls: conn_state.tenant.calls(),
            tenant: waddle_xmpp::telemetry::attributes::TenantLabel::of(
                conn_state.tenant.tenant_id(),
            ),
            occupant_session: Some(*conn_state.occupancy_session),
        };
        let mut terminate_binding = None;
        let mut hangup = waddle_xmpp::protocol::handlers::jingle::PendingHangup::default();
        let mut muji_completion = None;
        let mut muji_binding = None;
        let events = if durable_jingle {
            let followup =
                match resolve_bound_followups(state, iq, full_jid, domain, ctx.muc_domain).await {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        return Some(vec![build_iq_error_xml_typed(
                            id,
                            response_from,
                            response_to,
                            *error,
                        )]);
                    }
                };
            match followup {
                FollowupResolution::Missing => {
                    waddle_xmpp::protocol::handlers::jingle::unknown_session_reply(iq)
                }
                FollowupResolution::AdmittedUnregistered => {
                    // The same fence as a bound follow-up: the sender's
                    // connection must still own its resource.
                    let current = conn_state.registry_owner.is_some_and(|owner| {
                        state
                            .deps
                            .protocol
                            .connection_registry
                            .local_binding_permit_if_owner(full_jid, owner)
                            .is_some_and(|permit| permit.is_active())
                    });
                    match iq.to() {
                        Some(peer) if current => {
                            waddle_xmpp::protocol::handlers::jingle::forward_to_peer(
                                iq,
                                peer.clone(),
                                full_jid,
                            )
                        }
                        Some(_) => {
                            return Some(vec![build_iq_error_xml_typed(
                                id,
                                response_from,
                                response_to,
                                forbidden_iq_error("resource binding changed before Jingle action"),
                            )]);
                        }
                        None => waddle_xmpp::protocol::handlers::jingle::unknown_session_reply(iq),
                    }
                }
                FollowupResolution::Bound(binding) => {
                    terminate_binding = Some(binding.id);
                    let Some(manager) = state.deps.app_state.call_binding_manager() else {
                        return Some(vec![build_iq_error_xml_typed(
                            id,
                            response_from,
                            response_to,
                            service_unavailable_iq_error("call binding authority unavailable"),
                        )]);
                    };
                    let permit = conn_state.registry_owner.and_then(|owner| {
                        state
                            .deps
                            .protocol
                            .connection_registry
                            .local_binding_permit_if_owner(full_jid, owner)
                    });
                    let Some(permit) = permit else {
                        return Some(vec![build_iq_error_xml_typed(
                            id,
                            response_from,
                            response_to,
                            forbidden_iq_error("resource binding changed before Jingle action"),
                        )]);
                    };
                    manager
                        .router()
                        .with_binding_service(&binding.call_id, binding.id, |sfu| {
                            permit.start_if_current(|| {
                                state.deps.protocol.dispatcher.dispatch_with_hangup(
                                    iq,
                                    &ctx,
                                    Some((&binding.call_id, sfu)),
                                    &mut hangup,
                                )
                            })
                        })
                        .flatten()
                        .unwrap_or_else(|| {
                            waddle_xmpp::protocol::handlers::jingle::unknown_session_reply(iq)
                        })
                }
                FollowupResolution::NotFollowup => match state
                    .deps
                    .protocol
                    .dispatcher
                    .dispatch_iq_for_binding(iq, &ctx)
                {
                    BindingDispatchOutcome::Complete(events) => events,
                    BindingDispatchOutcome::Admit(prepared) => {
                        match publish_prepared_binding(
                            state,
                            reply_context,
                            iq,
                            ctx,
                            conn_state.registry_owner,
                            *prepared,
                        )
                        .await
                        {
                            Ok(publication) => {
                                participant_registration = publication.registration;
                                media_capabilities = publication.capabilities;
                                muji_completion = publication.muji_completion;
                                muji_binding = publication.muji_binding;
                                publication.events
                            }
                            Err(frames) => return Some(frames),
                        }
                    }
                },
            }
        } else {
            state
                .deps
                .protocol
                .dispatcher
                .dispatch_with_hangup(iq, &ctx, None, &mut hangup)
        };
        // The exact route and connection permit have both been released.
        // Give the receipt and its protocol effects the same lifetime.
        if hangup.is_pending() {
            if let Some(bound) = state
                .deps
                .app_state
                .bound_websocket_state()
                .filter(|bound| std::ptr::eq(bound.as_ref(), state))
            {
                return Some(
                    super::jingle_hangup::respond(
                        &bound,
                        conn_state,
                        full_jid,
                        iq,
                        terminate_binding,
                        hangup,
                        events,
                    )
                    .await,
                );
            }
        }
        // Synchronous providers still have a mixer-session completion.
        // Unbound in-process adapters have no background delivery endpoint.
        if let Err(result) = hangup.complete().await {
            return Some(vec![build_iq_error_xml_typed(
                reply_id,
                reply_from,
                reply_to,
                super::jingle_hangup::failure(result),
            )]);
        }
        if muji_terminate_room.is_none() && !events_contain_iq_error(&events) {
            if let Some(room) = super::jingle_muji_gate::relayed_muji_room(iq) {
                if let Err(error) = super::jingle_muji_gate::finalize_muji_publication(
                    state,
                    &room,
                    full_jid,
                    *conn_state.occupancy_session,
                    participant_registration,
                    media_capabilities,
                )
                .await
                {
                    return Some(vec![build_iq_error_xml_typed(
                        reply_id, reply_from, reply_to, *error,
                    )]);
                }
                if let Some((call_id, binding_id)) = muji_binding.as_ref() {
                    if let Err(error) = confirm_held_muji_binding(
                        state,
                        &room,
                        call_id,
                        *binding_id,
                        full_jid,
                        conn_state.registry_owner,
                        participant_registration,
                    )
                    .await
                    {
                        // The events and live completion ticket drop without
                        // exposing any credential from the ended incarnation.
                        return Some(vec![build_iq_error_xml_typed(
                            reply_id, reply_from, reply_to, *error,
                        )]);
                    }
                }
                record_initiated_session();
                if let Some(completion) = muji_completion.take() {
                    completion.complete();
                }
            }
        }
        let muji_clear_after = muji_terminate_room.filter(|_| !events_contain_iq_error(&events));
        let deps = Deps {
            dispatch_probe_budget: None,
            ingress_delivery_uow: None,
            ingress_delivery_stop: None,
            #[cfg(test)]
            unwired: &[],
            delivery_execution_context: DeliveryExecutionContext::Live,
            connection_registry: &state.deps.protocol.connection_registry,
            user_registry: Some(&state.deps.protocol.user_registry),
            sm_session_registry: Some(&state.deps.protocol.sm_session_registry),
            mam_storage: Some(&state.deps.protocol.mam_storage),
            inbox_storage: Some(&state.deps.protocol.inbox_storage),
            extensions: Some(&state.deps.protocol.extensions),
            room_registry: Some(&state.deps.protocol.room_registry),
            web_socket_state: Some(state),
            authenticated_principal: authenticated_session
                .map(ResolvedPrincipal::from_authenticated_session),
            local_domain: conn_state.tenant.domain(),
            blocking_storage: Some(&state.deps.protocol.blocking_storage),
            message_dispatcher: Some(&state.deps.protocol.dispatcher),
            pending_delivery_storage: Some(&state.deps.protocol.pending_delivery_storage),
            ordered_relay_origin: conn_state.ordered_relay_origin.clone(),
            sfu: state.deps.protocol.sfu.as_deref(),
            ingress_effect_capture: None,
            direct_route_identity: None,
            host_sender: None,
            host_copy_consumer: None,
            ingress_append_context: None,
            effects: &ImmediateSink,
        };
        let outcome = crate::server::routes::interpret::interpret(events, &deps).await;
        if let Some(room_jid) = muji_clear_after {
            let terminate_session = super::jingle_muji_gate::muji_session_terminate_session(iq);
            if !durable_jingle || terminate_binding.is_some() {
                crate::server::routes::muc_muji_clear::clear_muji_presence_for_departure_bound(
                    state,
                    &room_jid,
                    full_jid,
                    crate::server::routes::muc_muji_clear::DepartureEvidence {
                        observed_sids: None,
                        occupant: Some(*conn_state.occupancy_session),
                        unbound: waddle_sfu::UnboundOccupantPolicy::TearDown,
                        session: terminate_session.as_ref(),
                        binding_id: terminate_binding,
                    },
                )
                .await;
            }
            if let xmpp_parsers::iq::Iq::Set { payload, .. } = iq {
                if let Some(sid) = payload.attr("sid") {
                    state.muji_session_rooms.forget(full_jid, sid, &room_jid);
                }
            }
        }
        if outcome.close {
            warn!(
                ns = %payload_ns,
                "Sans-I/O handler requested transport close; \
                 WebSocket adapter cannot honour CloseTransport yet"
            );
        }
        // A registered handler owned this IQ. Empty frames are valid
        // and terminal (e.g. a Jingle 1:1 stanza forwarded to the peer
        // with no synchronous reply for the sender) — return `Some` so
        // the caller does NOT fall through to the unhandled-IQ error.
        return Some(outcome.frames);
    }
    None
}

/// Enforce the target account's XEP-0191 blocklist before a direct-call
/// negotiation reaches the Jingle handler. That handler mints credentials and
/// registers both identities, so filtering only at the later routing boundary
/// is too late even though it prevents delivery to the blocked peer.
///
/// Muji is membership-gated separately, and extdisco uses a different
/// namespace, so neither surface enters this check.
enum PeerJingleBlocklistReply {
    Bounce(Stanza),
    Error(xmpp_parsers::stanza_error::StanzaError),
}

async fn peer_jingle_blocklist_reply(
    state: &WebSocketState,
    sender: &FullJid,
    iq: &xmpp_parsers::iq::Iq,
    local_domain: &str,
) -> Option<PeerJingleBlocklistReply> {
    peer_jingle_blocklist_reply_inner(state, sender, iq, local_domain, true).await
}

async fn peer_jingle_blocklist_reply_inner(
    state: &WebSocketState,
    sender: &FullJid,
    iq: &xmpp_parsers::iq::Iq,
    local_domain: &str,
    record_rejection: bool,
) -> Option<PeerJingleBlocklistReply> {
    let xmpp_parsers::iq::Iq::Set { payload, to, .. } = iq else {
        return None;
    };
    if payload.ns() != waddle_xmpp::xep::xep0166::NS_JINGLE
        || payload.name() != "jingle"
        || waddle_xmpp::xep::xep0272::find_muji(payload).is_some()
    {
        return None;
    }
    let action = xmpp_parsers::jingle::Jingle::try_from(payload.clone())
        .ok()
        .map(|jingle| jingle.action);
    if !matches!(
        action,
        Some(
            xmpp_parsers::jingle::Action::SessionInitiate
                | xmpp_parsers::jingle::Action::SessionAccept
        )
    ) {
        return None;
    }
    let target = to
        .as_ref()
        .filter(|target| target.resource().is_some() && target.domain().as_str() == local_domain)?;

    // A bounced/errored session-INITIATE is a complete, terminal call
    // setup attempt: it must contribute one attempted/failed pair even
    // though the gate returns before a `CallSetupAttempt` ever opens
    // (#1612 review round 13). Accepts stay uncounted — the matching
    // initiate already paid.
    let is_initiate =
        record_rejection && matches!(action, Some(xmpp_parsers::jingle::Action::SessionInitiate));
    let blocking = super::super::tenant_stores::blocking(state, &target.to_bare());
    match blocking
        .is_blocked_jid(&target.to_bare(), &Jid::from(sender.clone()))
        .await
    {
        Ok(true) => {
            if is_initiate {
                waddle_xmpp::telemetry::call::record_call_setup_rejected(
                    waddle_xmpp::telemetry::attributes::CallSetupFailureReason::PeerBlocked,
                    super::super::super::call_signaling_telemetry::account_tenant_label(
                        state,
                        sender.domain().as_str(),
                    ),
                );
            }
            crate::server::routes::interpret::undeliverable_iq_reply(&Stanza::Iq(Box::new(
                iq.clone(),
            )))
            .map(PeerJingleBlocklistReply::Bounce)
        }
        Ok(false) => None,
        Err(error) => {
            warn!(
                error = %error,
                target = %target,
                sender = %sender,
                "Failed to check blocklist before dispatching direct Jingle IQ"
            );
            if is_initiate {
                waddle_xmpp::telemetry::call::record_call_setup_rejected(
                    waddle_xmpp::telemetry::attributes::CallSetupFailureReason::MembershipCheckFailed,
                    super::super::super::call_signaling_telemetry::account_tenant_label(
                        state,
                        sender.domain().as_str(),
                    ),
                );
            }
            Some(PeerJingleBlocklistReply::Error(
                internal_server_error_iq_error("Internal server error."),
            ))
        }
    }
}

/// Pre-dispatch limiter for the Muji actions that can be expensive
/// before the sans-I/O Jingle handler sees them. These buckets are
/// intentionally separate from the handler's own limiters: the
/// websocket path must charge before room-locality checks, membership
/// asks, or cross-node relays do any work, while the handler still
/// defends non-websocket dispatch.
pub(super) fn pre_dispatch_muji_rate_limit_error(
    state: &WebSocketState,
    sender: &FullJid,
    iq: &xmpp_parsers::iq::Iq,
) -> Option<xmpp_parsers::stanza_error::StanzaError> {
    let xmpp_parsers::iq::Iq::Set { payload, .. } = iq else {
        return None;
    };
    if payload.ns() != waddle_xmpp::xep::xep0166::NS_JINGLE
        || payload.name() != "jingle"
        || waddle_xmpp::xep::xep0272::find_muji(payload).is_none()
    {
        return None;
    }
    let action = xmpp_parsers::jingle::Jingle::try_from(payload.clone())
        .ok()
        .map(|jingle| jingle.action)?;
    // Terminates are NOT charged here (#1612 review round 10): a
    // pre-dispatch charge cannot be refunded when the local Jingle
    // handler later rejects an unknown session, so bogus terminates
    // would exhaust the shared bucket. The charge instead happens
    // where the bounded work is: at the clustered relay entry
    // (token-refunded on no-relay outcomes) and on the authorized
    // mutating branch inside the local Muji terminate handler.
    if action == xmpp_parsers::jingle::Action::SessionTerminate {
        return None;
    }
    charge_muji_action(state, sender)
}

/// Charge `sender` for one Muji action, or return why it may not make
/// another now.
pub(super) fn charge_muji_action(
    state: &WebSocketState,
    sender: &FullJid,
) -> Option<xmpp_parsers::stanza_error::StanzaError> {
    let sender_bare = sender.to_bare();
    let exceeded = state
        .deps
        .protocol
        .muji_pre_dispatch_action_rate_limit
        .check_and_record(&sender_bare)
        .err()?;
    tracing::warn!(
        jid = %sender_bare,
        %exceeded,
        "rate-limit dropped Muji control work before membership, preparation or relay checks"
    );
    waddle_xmpp::telemetry::call::increment_call_control_rate_limited(
        waddle_xmpp::telemetry::attributes::CallControlRateLimitedSurface::MujiAction,
    );
    Some(xmpp_parsers::stanza_error::StanzaError::new(
        xmpp_parsers::stanza_error::ErrorType::Cancel,
        xmpp_parsers::stanza_error::DefinedCondition::PolicyViolation,
        "en",
        "Muji action rate limit exceeded",
    ))
}

/// Non-clustering builds have no other replica that could own the
/// room, so local absence is definitive — the terminal denial,
/// byte-identical to the pre-#1445 wire behavior.
enum MujiRelayOutcome {
    Frames(Vec<String>),
    ProcessLocally { enqueue_owner_cleanup: bool },
}

async fn relay_muji_to_room_owner(
    state: &WebSocketState,
    _conn_state: &IqConnState<'_>,
    full_jid: &FullJid,
    iq: &xmpp_parsers::iq::Iq,
    room_jid: &jid::BareJid,
    reply: IqReplyAddressing<'_>,
    _principal: Option<waddle_xmpp::auth::AuthenticatedPrincipalRef>,
) -> MujiRelayOutcome {
    if super::jingle_muji_gate::muji_session_terminate_room(iq).is_some() {
        return MujiRelayOutcome::ProcessLocally {
            enqueue_owner_cleanup: false,
        };
    }
    let denial = if matches!(
        iq,
        xmpp_parsers::iq::Iq::Set { payload, .. }
            if payload.ns() == waddle_xmpp::xep::xep0166::NS_JINGLE
                && payload.name() == "jingle"
                && payload.attr("action") == Some("session-initiate")
    ) {
        super::jingle_muji_gate::deny_room_not_found(
            room_jid,
            &full_jid.to_bare(),
            super::super::super::call_signaling_telemetry::room_call_tenant_label(
                state, room_jid, full_jid,
            ),
        )
    } else {
        super::jingle_muji_gate::deny_room_not_found_without_setup_telemetry()
    };
    MujiRelayOutcome::Frames(vec![build_iq_error_xml_typed(
        reply.id,
        reply.response_from,
        reply.response_to,
        *denial,
    )])
}

/// Persist the owner-side convergence that a failed cross-node terminate
/// could not deliver. The success ACK is only safe after this synchronous
/// insert succeeds; the in-memory retry supervisor narrows an outage window
/// but is not itself a durability boundary.
enum QueuedFallback {
    AlreadyEnded,
    Queued(Option<CallBindingId>),
}

async fn enqueue_muji_relay_teardown_fallback(
    state: &WebSocketState,
    room_jid: &jid::BareJid,
    departed: &jid::FullJid,
    occupant: Option<waddle_xmpp_core::OccupancySessionGeneration>,
    session: Option<&waddle_sfu::SessionBinding>,
) -> Result<QueuedFallback, CallTeardownOutboxError> {
    let call_id = match waddle_sfu::CallId::try_new(room_jid.to_string()) {
        Ok(call_id) => call_id,
        Err(error) => {
            tracing::warn!(
                room = %room_jid,
                %error,
                "could not model Muji relay fallback as a typed teardown intent"
            );
            return Err(error.into());
        }
    };
    let binding_id = if let Some(manager) = state.deps.app_state.call_binding_manager() {
        match manager.resolve_existing(&call_id).await {
            Ok(Some(binding)) => Some(binding.id),
            Ok(None) => return Ok(QueuedFallback::AlreadyEnded),
            Err(_) => return Err(CallTeardownOutboxError::OwningTenantUnavailable),
        }
    } else {
        None
    };
    // Both intents record the terminate's own Jingle session (#1608):
    // at drain time on the owning side, a registration bound to a
    // NEWER session proves this fallback was superseded by a rejoin,
    // which the created-after-the-registration timestamp fence alone
    // cannot see.
    let intents = [
        CallTeardownIntent {
            call_id: call_id.clone(),
            binding_id,
            target: TeardownTarget::MujiPresenceClear {
                room_jid: room_jid.clone(),
                departed: departed.clone(),
                participant_sid: None,
            },
            generation: None,
            occupant,
            unbound_occupant: waddle_sfu::UnboundOccupantPolicy::TearDown,
            room_sid: None,
            session: session.cloned(),
        },
        CallTeardownIntent {
            call_id,
            binding_id,
            target: TeardownTarget::Participant {
                identity: departed.clone(),
                participant_sid: None,
            },
            generation: None,
            occupant,
            unbound_occupant: waddle_sfu::UnboundOccupantPolicy::TearDown,
            room_sid: None,
            session: session.cloned(),
        },
    ];
    match crate::call_teardown_outbox::enqueue_batch_for_call(state, intents.to_vec()).await {
        Ok(_) => Ok(QueuedFallback::Queued(binding_id)),
        Err(error) => {
            tracing::warn!(
                room = %room_jid,
                departed = %departed,
                %error,
                    "failed to persist Muji teardown fallback; rejecting the ACK and retrying asynchronously"
            );
            Err(error)
        }
    }
}

async fn fallback_muji_terminate_owner_cleanup_ack(
    state: &WebSocketState,
    room_jid: &jid::BareJid,
    departed: &jid::FullJid,
    occupant: Option<waddle_xmpp_core::OccupancySessionGeneration>,
    session: Option<&waddle_sfu::SessionBinding>,
    reply: IqReplyAddressing<'_>,
) -> Vec<String> {
    let persisted =
        enqueue_muji_relay_teardown_fallback(state, room_jid, departed, occupant, session).await;
    match persisted {
        Ok(QueuedFallback::Queued(binding_id)) => {
            let _ = crate::server::routes::muc_muji_clear::clear_muji_presence_for_departure_bound(
                state,
                room_jid,
                departed,
                crate::server::routes::muc_muji_clear::DepartureEvidence {
                    observed_sids: None,
                    occupant,
                    unbound: waddle_sfu::UnboundOccupantPolicy::TearDown,
                    session,
                    binding_id,
                },
            )
            .await;
        }
        Ok(QueuedFallback::AlreadyEnded) => {}
        Err(_) => {
            return vec![build_iq_error_xml_typed(
                reply.id,
                reply.response_from,
                reply.response_to,
                internal_server_error_iq_error(
                    "the leave could not be durably accepted; please retry",
                ),
            )];
        }
    }
    muji_terminate_ack_frames(reply.id, reply.response_from, reply.response_to)
}

/// Resolve the relay decision before the normal IQ dispatcher runs.
///
/// A relay failure with durable owner cleanup is terminal here: the origin
/// acknowledges the accepted leave directly and MUST NOT ask its local Jingle
/// handler to validate a session that only the owner ever held. Returning
/// `unknown-session` would be false because the session exists on the owner.
/// The queued participant removal and presence clear are harmless no-ops for a
/// non-participant, and this ingress path is rate-limited. A benign local
/// fallback returns `None` so the existing local handler path remains intact.
async fn resolve_muji_relay_outcome(
    state: &WebSocketState,
    room_jid: &jid::BareJid,
    departed: &jid::FullJid,
    occupant: Option<waddle_xmpp_core::OccupancySessionGeneration>,
    session: Option<&waddle_sfu::SessionBinding>,
    outcome: MujiRelayOutcome,
    reply: IqReplyAddressing<'_>,
) -> Option<Vec<String>> {
    match outcome {
        MujiRelayOutcome::Frames(frames) => Some(frames),
        MujiRelayOutcome::ProcessLocally {
            enqueue_owner_cleanup: false,
        } => None,
        MujiRelayOutcome::ProcessLocally {
            enqueue_owner_cleanup: true,
        } => {
            // #1608 (PR #1626 review round 3): a terminate whose sid
            // cannot become a binding (blank / over-cap) must not be
            // ACKed into session-less durable intents — those would
            // pass the drain's accept-any path and clear a normally
            // bound current registration the local handler would have
            // refused. Mirror the initiate-side policy instead.
            if session.is_none() {
                return Some(vec![build_iq_error_xml_typed(
                    reply.id,
                    reply.response_from,
                    reply.response_to,
                    super::errors::bad_request_iq_error(
                        "Muji session-terminate sid must be non-blank and at most 256 bytes",
                    ),
                )]);
            }
            Some(
                fallback_muji_terminate_owner_cleanup_ack(
                    state, room_jid, departed, occupant, session, reply,
                )
                .await,
            )
        }
    }
}

fn muji_terminate_ack_frames(
    id: &str,
    response_from: Option<&str>,
    response_to: Option<&str>,
) -> Vec<String> {
    vec![
        crate::server::routes::websocket::transport_xml::build_iq_result_xml(
            id,
            response_from,
            response_to,
            None,
        ),
    ]
}

/// The (id, from, to) triple every IQ error reply is stamped with —
/// bundled so the relay helper's signature stays readable.
struct IqReplyAddressing<'a> {
    id: &'a str,
    response_from: Option<&'a str>,
    response_to: Option<&'a str>,
}

async fn mirror_remote_carbons_update(
    _state: &WebSocketState,
    _jid: &FullJid,
    _owner: &waddle_xmpp::registry::LocalConnectionBindingId,
    _enabled: bool,
) {
}

#[cfg(test)]
mod tests {
    use crate::call_teardown_outbox::TeardownTarget;
    use crate::db::actor::DbExecute;
    use crate::db::blocking::DatabaseBlockingStorage;
    use crate::server::routes::websocket::get_room_actor;
    use crate::server::routes::websocket::handlers::presence::handle_muc_join;
    use crate::server::routes::websocket::tests::{
        create_test_server_owner_session, create_test_websocket_state_with_calls,
        create_test_websocket_state_with_sfu, register_test_connection, snapshot_room,
        RecordingSfu,
    };
    use chrono::Utc;
    use jid::{FullJid, Jid};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;
    use waddle_sfu::{
        ApiSecret, CallId, Identity, JoinToken, Jti, Jwt, MediaCapabilities, MintGrant, SfuError,
        SfuService, TurnCredential, WebsocketUrl,
    };
    use waddle_xmpp::muc::room_actor::UpsertMujiPresence;
    use waddle_xmpp::protocol::frame::{parse_frame, InboundFrame};
    use waddle_xmpp::registry::OutboundStanza;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::{Creator, Muji, MujiContent};
    use waddle_xmpp::Stanza;
    use xmpp_parsers::iq::Iq;
    use xmpp_parsers::jingle::{Action, Jingle, SessionId};
    use xmpp_parsers::minidom::Element;

    #[derive(Default)]
    struct RecordingCallSfu {
        issued: Mutex<Vec<(CallId, Identity, MediaCapabilities)>>,
        registered: Mutex<Vec<(CallId, Identity)>>,
    }

    impl RecordingCallSfu {
        fn issued_snapshot(&self) -> Vec<(CallId, Identity, MediaCapabilities)> {
            self.issued.lock().expect("recording lock").clone()
        }

        fn registered_snapshot(&self) -> Vec<(CallId, Identity)> {
            self.registered.lock().expect("recording lock").clone()
        }
    }

    impl SfuService for RecordingCallSfu {
        fn issue_join_token(
            &self,
            grant: &MintGrant,
            capabilities: MediaCapabilities,
        ) -> Result<JoinToken, SfuError> {
            let call_id = grant.call_id();
            let identity = grant.identity();
            self.issued.lock().expect("recording lock").push((
                call_id.clone(),
                identity.clone(),
                capabilities,
            ));
            Ok(JoinToken {
                url: WebsocketUrl::try_new("wss://livekit.test/".parse().expect("valid url"))
                    .expect("valid ws url"),
                room: call_id.clone(),
                identity: identity.clone(),
                jwt: Jwt::from_wire("test.jwt".to_string()),
                jti: Jti::new(),
                expires_at: Utc::now(),
            })
        }

        fn issue_turn_credentials(&self, _: &Identity) -> Result<TurnCredential, SfuError> {
            unimplemented!("not exercised by these tests")
        }

        fn register_call_participant(&self, call_id: &CallId, identity: &Identity) {
            self.registered
                .lock()
                .expect("recording lock")
                .push((call_id.clone(), identity.clone()));
        }

        fn register_call_participant_observed(
            &self,
            _: &CallId,
            _: &Identity,
            _: &waddle_sfu::ObservedCallSids,
        ) -> waddle_sfu::SidObservationDisposition {
            unimplemented!("not exercised by these tests")
        }

        fn has_call_participant(&self, _: &CallId, _: &Identity) -> bool {
            false
        }

        fn revoke_issued_token(&self, _: &CallId, _: &Identity, _: &Jti) {
            unimplemented!("not exercised by these tests")
        }

        fn unregister_call_participant(
            &self,
            _: &CallId,
            _: &Identity,
            _: Option<&waddle_sfu::ObservedCallSids>,
        ) -> waddle_sfu::TeardownDisposition {
            unimplemented!("not exercised by these tests")
        }

        fn note_participant_left(
            &self,
            _: &CallId,
            _: &Identity,
            _: Option<&waddle_sfu::ObservedCallSids>,
        ) -> waddle_sfu::TeardownDisposition {
            unimplemented!("not exercised by these tests")
        }

        fn observe_call_participant_sids(
            &self,
            _: &CallId,
            _: &Identity,
            _: Option<&waddle_sfu::ObservedCallSids>,
            _: waddle_sfu::SidObservationDirection,
        ) -> waddle_sfu::SidObservationDisposition {
            unimplemented!("not exercised by these tests")
        }

        fn update_participant_capabilities(&self, _: &CallId, _: &Identity, _: MediaCapabilities) {
            unimplemented!("not exercised by these tests")
        }

        fn is_revoked(&self, _: &Jti) -> bool {
            false
        }

        fn webhook_secret_for_room(
            &self,
            _: Option<&waddle_sfu::CallRoomOwner>,
        ) -> Option<ApiSecret> {
            static SECRET: std::sync::OnceLock<ApiSecret> = std::sync::OnceLock::new();
            Some(
                SECRET
                    .get_or_init(|| {
                        ApiSecret::from_text("recording-webhook-secret-32-bytes")
                            .expect("recording webhook secret meets minimum length")
                    })
                    .clone(),
            )
        }

        fn participants_for_call(&self, _: &CallId) -> Vec<Identity> {
            Vec::new()
        }

        fn media_access_counts(&self, _: &CallId) -> waddle_sfu::MediaAccessCounts {
            waddle_sfu::MediaAccessCounts::default()
        }
    }

    fn ready_phase(jid: &FullJid) -> waddle_xmpp::protocol::ConnectionPhase {
        waddle_xmpp::protocol::ConnectionPhase::ready(jid.clone(), false)
    }

    fn parse_iq(xml: &str) -> Iq {
        match parse_frame(xml).expect("iq parses") {
            InboundFrame::Stanza(stanza) => match *stanza {
                Stanza::Iq(iq) => *iq,
                _ => panic!("expected iq stanza"),
            },
            _ => panic!("expected iq stanza"),
        }
    }

    fn direct_jingle_frame(id: &str, target: &str, action: &str) -> String {
        let description = Element::builder("description", waddle_xmpp::xep::xep0167::NS_JINGLE_RTP)
            .attr(minidom::rxml::xml_ncname!("media").to_owned(), "audio")
            .append(
                Element::builder("payload-type", waddle_xmpp::xep::xep0167::NS_JINGLE_RTP)
                    .attr(minidom::rxml::xml_ncname!("id").to_owned(), "111")
                    .attr(minidom::rxml::xml_ncname!("name").to_owned(), "opus")
                    .attr(minidom::rxml::xml_ncname!("clockrate").to_owned(), "48000")
                    .attr(minidom::rxml::xml_ncname!("channels").to_owned(), "2")
                    .build(),
            )
            .append(Element::builder("rtcp-mux", waddle_xmpp::xep::xep0167::NS_JINGLE_RTP).build())
            .build();
        let content = Element::builder("content", waddle_xmpp::xep::xep0166::NS_JINGLE)
            .attr(
                minidom::rxml::xml_ncname!("creator").to_owned(),
                "initiator",
            )
            .attr(minidom::rxml::xml_ncname!("name").to_owned(), "audio")
            .append(description)
            .append(
                Element::builder(
                    waddle_xmpp::xep::xep_waddle_livekit_transport::TRANSPORT_NAME,
                    waddle_xmpp::xep::xep_waddle_livekit_transport::NS_WADDLE_LIVEKIT_TRANSPORT,
                )
                .build(),
            )
            .build();
        let mut jingle: Element = Jingle::new(
            action.parse().expect("valid Jingle action"),
            SessionId("dmcall1".into()),
        )
        .with_initiator(
            "alice@example.com/web"
                .parse()
                .expect("valid initiator JID"),
        )
        .into();
        jingle.append_child(content);

        super::iq_to_xml(Iq::Set {
            from: None,
            to: Some(target.parse().expect("valid target JID")),
            id: id.into(),
            payload: jingle,
        })
    }

    fn muji_jingle_frame(id: &str, target: &str, action: &str, room: &str) -> String {
        let mut jingle: Element = Jingle::new(
            action.parse().expect("valid Jingle action"),
            SessionId("muji1".into()),
        )
        .with_initiator(
            "alice@example.com/web"
                .parse()
                .expect("valid initiator JID"),
        )
        .into();
        jingle
            .append_child(Muji::for_room(room.parse().expect("valid Muji room JID")).to_element());

        super::iq_to_xml(Iq::Set {
            from: None,
            to: Some(target.parse().expect("valid target JID")),
            id: id.into(),
            payload: jingle,
        })
    }

    fn muji_initiate_iq(room: &str) -> Iq {
        let jingle = Jingle::new(Action::SessionInitiate, SessionId("i-sid".into()));
        let mut elem: xmpp_parsers::minidom::Element = jingle.into();
        elem.append_child(
            Muji {
                room: Some(room.parse().expect("valid room jid")),
                preparing: false,
                contents: vec![MujiContent::new(
                    "audio",
                    Creator::Initiator,
                    MediaKind::Audio,
                )],
            }
            .to_element(),
        );
        Iq::Set {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("calls.example.com".parse().expect("valid mixer jid")),
            id: "init-1".into(),
            payload: elem,
        }
    }

    fn muji_terminate_iq(room: &str) -> Iq {
        let jingle = Jingle::new(Action::SessionTerminate, SessionId("t-sid".into()));
        let mut elem: xmpp_parsers::minidom::Element = jingle.into();
        elem.append_child(
            Muji {
                room: Some(room.parse().expect("valid room jid")),
                preparing: false,
                contents: vec![MujiContent::new(
                    "audio",
                    Creator::Initiator,
                    MediaKind::Audio,
                )],
            }
            .to_element(),
        );
        Iq::Set {
            from: Some("alice@example.com/web".parse().expect("valid full jid")),
            to: Some("calls.example.com".parse().expect("valid mixer jid")),
            id: "term-1".into(),
            payload: elem,
        }
    }

    #[tokio::test]
    async fn owner_cleanup_fallback_persists_presence_and_participant_intents() {
        let state = create_test_websocket_state_with_calls().await;
        let room: jid::BareJid = "general@muc.example.com".parse().expect("room JID");
        let alice: jid::FullJid = "alice@example.com/web".parse().expect("full JID");
        let occupant = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let session = waddle_sfu::SessionBinding::try_new("muji-fallback-sid").expect("binding");
        super::enqueue_muji_relay_teardown_fallback(
            &state,
            &room,
            &alice,
            Some(occupant),
            Some(&session),
        )
        .await
        .expect("persist fallback intents");

        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim fallback intents");
        assert_eq!(jobs.len(), 2, "claimed fallback jobs: {jobs:#?}");
        assert!(jobs
            .iter()
            .any(|job| matches!(job.intent.target, TeardownTarget::MujiPresenceClear { .. })));
        assert!(jobs
            .iter()
            .any(|job| matches!(job.intent.target, TeardownTarget::Participant { .. })));
        assert!(jobs.iter().all(|job| job.intent.generation.is_none()));
        assert!(jobs.iter().all(|job| job.intent.occupant == Some(occupant)));
        assert!(jobs.iter().all(|job| job.intent.room_sid.is_none()));
    }

    #[tokio::test]
    async fn sans_io_owner_cleanup_fallback_returns_before_local_jingle_dispatch() {
        let sfu = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(Arc::clone(&sfu) as Arc<_>).await;
        let alice: jid::FullJid = "alice@example.com/web".parse().expect("full JID");
        let iq = muji_terminate_iq("general@muc.example.com");
        let phase = ready_phase(&alice);
        let authenticated_session = None;
        let mut carbons = false;
        let mut roster = false;
        let mut blocklist = false;
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let mut conn_state = super::IqConnState {
            carbons_enabled: &mut carbons,
            roster_interested: &mut roster,
            blocklist_interested: &mut blocklist,
            occupancy_session: &occupancy_session,
            registry_owner: None,
            state_machine: None,
            ordered_relay_origin: None,
            active_inference_sessions: None,
            tenant: &state.default_tenant(),
        };

        let frames = super::handle_sans_io_iq_with_relay_override(
            super::IqHandlerContext {
                iq: &iq,
                id: iq.id(),
                payload_ns: waddle_xmpp::xep::xep0166::NS_JINGLE,
                target_to: Some("calls.example.com"),
                has_destroy: false,
                domain: "example.com",
                muc_domain: "muc.example.com",
                upload_domain: "upload.example.com",
                spaces_domain: "spaces.example.com",
                community_domain: "community.example.com",
                extensions_domain: "extensions.example.com",
                push_domain: "push.example.com",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
            &state,
            authenticated_session.as_ref(),
            &phase,
            &mut conn_state,
            super::MujiActionCharge::Due,
            Some(super::MujiRelayOutcome::ProcessLocally {
                enqueue_owner_cleanup: true,
            }),
        )
        .await
        .expect("registered Jingle handler owns the IQ");

        assert_eq!(frames.len(), 1);
        assert!(matches!(
            parse_iq(&frames[0]),
            Iq::Result { payload: None, .. }
        ));
        assert!(
            sfu.snapshot().is_empty(),
            "the full sans-IO path must return before local Jingle unregister dispatch"
        );
        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim fallback intents");
        assert_eq!(jobs.len(), 2, "claimed fallback jobs: {jobs:#?}");
    }

    #[tokio::test]
    async fn owner_cleanup_fallback_acks_before_local_muji_handler_dispatch() {
        let sfu = Arc::new(RecordingSfu::default());
        let state = create_test_websocket_state_with_sfu(Arc::clone(&sfu) as Arc<_>).await;
        let room: jid::BareJid = "general@muc.example.com".parse().expect("room JID");
        let alice: jid::FullJid = "alice@example.com/web".parse().expect("full JID");
        let owner_session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();

        let _ = handle_muc_join(
            state.as_ref(),
            "example.com",
            &room,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session,
                authenticated_session: Some(&owner_session),
                registry_owner: None,
            },
        )
        .await;
        get_room_actor(state.as_ref(), &room)
            .await
            .expect("room actor")
            .ask(UpsertMujiPresence {
                sender_jid: alice.clone(),
                occupant: None,
                muji: Muji {
                    room: None,
                    preparing: false,
                    contents: vec![MujiContent::new(
                        "audio",
                        Creator::Initiator,
                        MediaKind::Audio,
                    )],
                },
            })
            .await
            .expect("muji update")
            .expect("occupant update");

        let session = waddle_sfu::SessionBinding::try_new("muji-fallback-sid").expect("binding");
        let frames = super::resolve_muji_relay_outcome(
            &state,
            &room,
            &alice,
            Some(occupancy_session),
            Some(&session),
            super::MujiRelayOutcome::ProcessLocally {
                enqueue_owner_cleanup: true,
            },
            super::IqReplyAddressing {
                id: "term-ack",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
        )
        .await
        .expect("owner-cleanup relay outcome is terminal before dispatch");

        assert_eq!(frames.len(), 1, "fallback branch must answer immediately");
        let reply = parse_iq(&frames[0]);
        assert!(
            matches!(reply, Iq::Result { payload: None, .. }),
            "owner-cleanup fallback must return an empty IQ result instead of reaching the local Muji handler",
        );
        assert!(
            snapshot_room(state.as_ref(), &room)
                .await
                .room
                .muji_for_session("alice", &alice)
                .is_none(),
            "the fallback ack path must still run the local Muji clear-after side effect",
        );
        assert!(
            sfu.snapshot().is_empty(),
            "the terminal relay outcome must not reach the local Jingle handler unregister path",
        );

        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim fallback intents");
        assert_eq!(jobs.len(), 2, "owner cleanup must stay durable");
    }

    #[tokio::test]
    async fn owner_cleanup_fallback_rejects_ack_when_durable_enqueue_fails() {
        let state = create_test_websocket_state_with_calls().await;
        let room: jid::BareJid = "general@muc.example.com".parse().expect("room JID");
        let alice: jid::FullJid = "alice@example.com/web".parse().expect("full JID");
        let connection = state
            .deps
            .app_state
            .db_pool
            .global()
            .guard()
            .await
            .expect("database");
        connection
            .execute("DROP TABLE call_teardown_outbox", ())
            .await
            .expect("drop outbox table");

        let session = waddle_sfu::SessionBinding::try_new("muji-fallback-sid").expect("binding");
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let frames = super::resolve_muji_relay_outcome(
            &state,
            &room,
            &alice,
            Some(occupancy_session),
            Some(&session),
            super::MujiRelayOutcome::ProcessLocally {
                enqueue_owner_cleanup: true,
            },
            super::IqReplyAddressing {
                id: "term-enqueue-failed",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
        )
        .await
        .expect("owner-cleanup relay outcome remains terminal");

        let reply = parse_iq(&frames[0]);
        let Iq::Error { error, .. } = reply else {
            panic!("durability failure must not acknowledge the leave")
        };
        assert_eq!(
            error.defined_condition,
            xmpp_parsers::stanza_error::DefinedCondition::InternalServerError
        );
        assert_eq!(error.type_, xmpp_parsers::stanza_error::ErrorType::Wait);
    }

    /// #1445: a relay failure is not a membership decision. Routing it
    /// through the SFU token-denial counter classified it as
    /// `membership_check_failed`, which would make a clustering
    /// incident read as a permissions problem on the very dashboards
    /// used to diagnose it. It must land in its own bucket, and must
    /// not touch `sfu_token.denied` at all — the gate never ran.
    #[tokio::test(flavor = "current_thread")]
    async fn definite_relay_failure_is_attributed_to_the_owner_not_the_membership_gate() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let alice: jid::FullJid = "alice@example.com/web".parse().unwrap();
        let room: jid::BareJid = "general@muc.example.com".parse().unwrap();
        let mut carbons = false;
        let mut roster = false;
        let mut blocklist = false;
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let conn_state = super::IqConnState {
            carbons_enabled: &mut carbons,
            roster_interested: &mut roster,
            blocklist_interested: &mut blocklist,
            occupancy_session: &occupancy_session,
            registry_owner: None,
            state_machine: None,
            ordered_relay_origin: None,
            active_inference_sessions: None,
            tenant: &state.default_tenant(),
        };

        // An INITIATE (not a terminate — those fall back silently) for
        // a room with no relay substrate: a definite, terminal failure.
        let outcome = super::relay_muji_to_room_owner(
            &state,
            &conn_state,
            &alice,
            &muji_initiate_iq("general@muc.example.com"),
            &room,
            super::IqReplyAddressing {
                id: "init-1",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
            None,
        )
        .await;
        assert!(matches!(outcome, super::MujiRelayOutcome::Frames(_)));

        assert_eq!(
            metrics
                .counter_sum(
                    "waddle.call.setup.failed",
                    &[("reason", "membership_check_failed")]
                )
                .unwrap_or(0),
            0,
            "a relay failure must not be blamed on the membership check"
        );
    }

    /// #1445: a cross-node hangup falls back to local execution when
    /// it cannot be relayed, and that fallback must be SILENT. The
    /// error builders it bypasses carry telemetry side effects — a
    /// token-denial counter, a call-setup failure, a WARN naming the
    /// room and user — and a hangup is neither a token denial nor a
    /// call-setup attempt. Evaluating them eagerly (rather than as
    /// closures behind the initiate branch) fabricated a
    /// `room_not_found` denial on every cross-node teardown, including
    /// every hangup for a non-local room on a single-node deployment.
    #[tokio::test(flavor = "current_thread")]
    async fn unrelayable_terminate_records_no_denial_telemetry() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let alice: jid::FullJid = "alice@example.com/web".parse().unwrap();
        let room: jid::BareJid = "general@muc.example.com".parse().unwrap();
        let mut carbons = false;
        let mut roster = false;
        let mut blocklist = false;
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let conn_state = super::IqConnState {
            carbons_enabled: &mut carbons,
            roster_interested: &mut roster,
            blocklist_interested: &mut blocklist,
            occupancy_session: &occupancy_session,
            registry_owner: None,
            state_machine: None,
            ordered_relay_origin: None,
            active_inference_sessions: None,
            tenant: &state.default_tenant(),
        };

        let outcome = super::relay_muji_to_room_owner(
            &state,
            &conn_state,
            &alice,
            &muji_terminate_iq("general@muc.example.com"),
            &room,
            super::IqReplyAddressing {
                id: "term-1",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
            None,
        )
        .await;

        assert!(
            matches!(outcome, super::MujiRelayOutcome::ProcessLocally { .. }),
            "an unrelayable terminate must fall back to local execution"
        );
        assert_eq!(
            metrics
                .counter_sum(
                    "waddle.call.sfu_token.denied",
                    &[("reason", "room_not_found")]
                )
                .unwrap_or(0),
            0,
            "a hangup must not record a token denial"
        );
        assert_eq!(
            metrics
                .counter_sum("waddle.call.setup.attempted", &[])
                .unwrap_or(0),
            0,
            "a hangup is not a call-setup attempt"
        );
    }

    /// Dedicated XEP-0191 (Blocking Command) conformance suite for
    /// direct Jingle calls (#1612 review round 10): a blocked caller's
    /// `session-initiate`/`session-accept` must bounce with the exact
    /// undeliverable reply BEFORE any LiveKit token mint, registry
    /// registration, or peer delivery.
    mod xep0191_jingle_blocking {
        use super::*;

        #[tokio::test]
        async fn blocked_direct_jingle_initiate_returns_service_unavailable_without_mint_or_register(
        ) {
            let sfu = Arc::new(RecordingCallSfu::default());
            let state = create_test_websocket_state_with_sfu(sfu.clone()).await;
            let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
            let bob: FullJid = "bob@example.com/phone".parse().expect("bob jid");
            let (bob_tx, mut bob_rx) = mpsc::channel::<OutboundStanza>(8);
            register_test_connection(state.as_ref(), &bob, bob_tx).await;
            DatabaseBlockingStorage::new(state.deps.app_state.db_pool.global().clone())
                .add_blocks(&bob.to_bare(), &[Jid::from(alice.clone())])
                .await
                .expect("seed blocklist");

            let responses = super::super::super::handle_iq(
                &direct_jingle_frame(
                    "blocked-call-1",
                    "bob@example.com/phone",
                    "session-initiate",
                ),
                "example.com",
                "muc.example.com",
                state.as_ref(),
                None,
                &ready_phase(&alice),
            )
            .await;

            assert_eq!(responses.len(), 1, "blocked call gets one error reply");
            let response = &responses[0];
            let expected = crate::server::routes::interpret::undeliverable_iq_reply(&Stanza::Iq(
                Box::new(parse_iq(&direct_jingle_frame(
                    "blocked-call-1",
                    "bob@example.com/phone",
                    "session-initiate",
                ))),
            ))
            .map(|stanza| super::super::stanza_to_xml(&stanza))
            .expect("blocked direct Jingle must produce a bounced IQ reply");
            assert_eq!(
                response, &expected,
                "blocked direct Jingle must reuse the undeliverable reply builder exactly"
            );
            assert!(
                response.contains("<service-unavailable")
                    && response.contains("<jingle xmlns='urn:xmpp:jingle:1'"),
                "blocked direct call must carry the sanitized undeliverable Jingle echo: {response}"
            );
            assert!(
                bob_rx.try_recv().is_err(),
                "blocked direct call must not reach the peer connection"
            );
            assert!(
                sfu.issued_snapshot().is_empty(),
                "blocked direct call must not mint a LiveKit token"
            );
            assert!(
                sfu.registered_snapshot().is_empty(),
                "blocked direct call must not register a participant"
            );
        }

        #[tokio::test]
        async fn blocklist_storage_failure_returns_internal_server_error_before_dispatch() {
            let sfu = Arc::new(RecordingCallSfu::default());
            let state = create_test_websocket_state_with_sfu(sfu.clone()).await;
            let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
            let bob: FullJid = "bob@example.com/phone".parse().expect("bob jid");
            let (bob_tx, mut bob_rx) = mpsc::channel::<OutboundStanza>(8);
            register_test_connection(state.as_ref(), &bob, bob_tx).await;
            state
                .deps
                .app_state
                .db_pool
                .global_actor()
                .ask(DbExecute {
                    sql: "DROP TABLE blocking_list".to_string(),
                    params: Vec::new(),
                })
                .await
                .expect("drop blocking table");

            let responses = super::super::super::handle_iq(
                &direct_jingle_frame(
                    "blocked-call-2",
                    "bob@example.com/phone",
                    "session-initiate",
                ),
                "example.com",
                "muc.example.com",
                state.as_ref(),
                None,
                &ready_phase(&alice),
            )
            .await;

            assert_eq!(responses.len(), 1, "storage failure gets one error reply");
            let response = &responses[0];
            assert!(
                response.contains("type='error'") && response.contains("<internal-server-error"),
                "blocklist failures must fail closed with internal-server-error: {response}"
            );
            assert!(
                bob_rx.try_recv().is_err(),
                "fail-closed blocklist error must not dispatch to the peer connection"
            );
            assert!(
                sfu.issued_snapshot().is_empty(),
                "fail-closed blocklist error must not mint a LiveKit token"
            );
            assert!(
                sfu.registered_snapshot().is_empty(),
                "fail-closed blocklist error must not register a participant"
            );
        }

        #[tokio::test]
        async fn peer_jingle_blocklist_helper_blocks_session_accept_only_for_local_non_muji_targets(
        ) {
            let state =
                create_test_websocket_state_with_sfu(Arc::new(RecordingSfu::default())).await;
            let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
            let bob: FullJid = "bob@example.com/phone".parse().expect("bob jid");
            DatabaseBlockingStorage::new(state.deps.app_state.db_pool.global().clone())
                .add_blocks(&bob.to_bare(), &[Jid::from(alice.clone())])
                .await
                .expect("seed blocklist");

            let blocked_accept = parse_iq(&direct_jingle_frame(
                "blocked-call-3",
                "bob@example.com/phone",
                "session-accept",
            ));
            let blocked_reply = super::super::peer_jingle_blocklist_reply(
                state.as_ref(),
                &alice,
                &blocked_accept,
                "example.com",
            )
            .await;
            let Some(super::super::PeerJingleBlocklistReply::Bounce(stanza)) = blocked_reply else {
                panic!(
                    "session-accept to a blocked local full JID must bounce via the shared helper"
                );
            };
            let Stanza::Iq(reply) = stanza else {
                panic!("expected IQ bounce");
            };
            let xmpp_parsers::iq::Iq::Error { error, payload, .. } = reply.as_ref() else {
                panic!("expected IQ error bounce");
            };
            assert_eq!(
                error.defined_condition,
                xmpp_parsers::stanza_error::DefinedCondition::ServiceUnavailable
            );
            assert!(
                payload.as_ref().is_some_and(
                    |payload| payload.is("jingle", waddle_xmpp::xep::xep0166::NS_JINGLE)
                ),
                "shared bounce must echo the sanitized Jingle payload"
            );

            let muji_accept = parse_iq(&muji_jingle_frame(
                "blocked-call-4",
                "bob@example.com/phone",
                "session-accept",
                "general@muc.example.com",
            ));
            assert!(
                super::super::peer_jingle_blocklist_reply(
                    state.as_ref(),
                    &alice,
                    &muji_accept,
                    "example.com"
                )
                .await
                .is_none(),
                "Muji Jingle is exempt from the direct-peer blocklist gate"
            );

            let remote_accept = parse_iq(&direct_jingle_frame(
                "blocked-call-5",
                "bob@remote.example/phone",
                "session-accept",
            ));
            assert!(
                super::super::peer_jingle_blocklist_reply(
                    state.as_ref(),
                    &alice,
                    &remote_accept,
                    "example.com"
                )
                .await
                .is_none(),
                "non-local targets are exempt from the local pre-dispatch gate"
            );
        }

        #[tokio::test]
        async fn blocked_direct_jingle_accept_bounces_before_forward_or_mint() {
            let sfu = Arc::new(RecordingCallSfu::default());
            let state = create_test_websocket_state_with_sfu(sfu.clone()).await;
            let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
            let bob: FullJid = "bob@example.com/phone".parse().expect("bob jid");
            let (bob_tx, mut bob_rx) = mpsc::channel::<OutboundStanza>(8);
            register_test_connection(state.as_ref(), &bob, bob_tx).await;
            DatabaseBlockingStorage::new(state.deps.app_state.db_pool.global().clone())
                .add_blocks(&bob.to_bare(), &[Jid::from(alice.clone())])
                .await
                .expect("seed blocklist");

            let responses = super::super::super::handle_iq(
                &direct_jingle_frame(
                    "blocked-accept-1",
                    "bob@example.com/phone",
                    "session-accept",
                ),
                "example.com",
                "muc.example.com",
                state.as_ref(),
                None,
                &ready_phase(&alice),
            )
            .await;

            assert_eq!(responses.len(), 1, "blocked accept gets one error reply");
            assert!(
                responses[0].contains("<service-unavailable"),
                "blocked session-accept must bounce as undeliverable: {}",
                responses[0]
            );
            assert!(
                bob_rx.try_recv().is_err(),
                "blocked session-accept must not be forwarded to the blocker"
            );
            assert!(
                sfu.issued_snapshot().is_empty(),
                "blocked session-accept must not mint a LiveKit token"
            );
            assert!(
                sfu.registered_snapshot().is_empty(),
                "blocked session-accept must not register a participant"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bogus_muji_terminates_stay_uncharged_and_never_trip_the_limiter() {
        // #1612 review round 10: unknown-session terminates carry no
        // pre-dispatch charge — the terminate budget is only consumed
        // by relayed asks (token-refunded on no-relay outcomes) and by
        // authorized mutating teardowns in the handler. A burst of
        // bogus terminates therefore cannot exhaust the shared
        // bare-JID bucket and starve a legitimate hangup from another
        // resource of the same account.
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
        let room: jid::BareJid = "uncharged-room@muc.example.com".parse().expect("room JID");
        // A LOCAL room: the gate Allows and dispatch reaches the local
        // Muji terminate handler, which rejects the unknown session
        // WITHOUT charging (the exact starvation scenario from review).
        let owner_session = create_test_server_owner_session(state.as_ref(), "alice").await;
        let occupancy_session = waddle_xmpp_core::OccupancySessionGeneration::mint();
        let _ = handle_muc_join(
            state.as_ref(),
            "example.com",
            &room,
            &alice,
            "alice",
            None,
            crate::server::routes::websocket::handlers::presence::MucJoinConnectionContext {
                occupancy_session,
                authenticated_session: Some(&owner_session),
                registry_owner: None,
            },
        )
        .await;
        let max_terminates =
            waddle_xmpp::protocol::handlers::session_initiate_rate_limit::DEFAULT_MAX_TERMINATES;

        // Well past the old budget: every bogus terminate must still be
        // answered idempotently, and none may consume limiter budget.
        for attempt in 0..=max_terminates {
            let frame = muji_jingle_frame(
                &format!("term-uncharged-{attempt}"),
                "calls.example.com",
                "session-terminate",
                "uncharged-room@muc.example.com",
            );
            let responses = super::super::handle_iq(
                &frame,
                "example.com",
                "muc.example.com",
                state.as_ref(),
                None,
                &ready_phase(&alice),
            )
            .await;
            assert_eq!(responses.len(), 1);
            assert!(
                !responses[0].contains("<policy-violation"),
                "a bogus unknown-session terminate must never be answered with the \
                 limiter's policy-violation: {}",
                responses[0]
            );
        }

        assert_eq!(
            metrics
                .counter_sum(
                    "waddle.call.control.rate_limited",
                    &[("surface", "terminate")]
                )
                .unwrap_or(0),
            0,
            "bogus terminates must not consume or trip the shared terminate budget"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn muji_non_initiate_rate_limit_fires_before_room_relay() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let state = create_test_websocket_state_with_calls().await;
        let alice: FullJid = "alice@example.com/web".parse().expect("alice jid");
        let max_actions =
            waddle_xmpp::protocol::handlers::session_initiate_rate_limit::DEFAULT_MAX_MUJI_ACTIONS;

        for attempt in 0..=max_actions {
            let frame = muji_jingle_frame(
                &format!("muji-action-{attempt}"),
                "calls.example.com",
                "transport-info",
                "ghost-room@muc.example.com",
            );
            let responses = super::super::handle_iq(
                &frame,
                "example.com",
                "muc.example.com",
                state.as_ref(),
                None,
                &ready_phase(&alice),
            )
            .await;
            assert_eq!(responses.len(), 1);
            if attempt == 0 {
                assert!(
                    responses[0].contains("<forbidden"),
                    "under-budget foreign-room Muji action should still hit the room-locality path"
                );
            }
            if attempt == max_actions {
                assert!(
                    responses[0].contains("<policy-violation"),
                    "over-budget Muji action must be rejected before room relay/membership work: {}",
                    responses[0]
                );
            }
        }

        assert_eq!(
            metrics.counter_sum(
                "waddle.call.control.rate_limited",
                &[("surface", "muji_action")]
            ),
            Some(1),
            "the websocket pre-gate limiter must report the Muji-action drop"
        );
    }

    #[tokio::test]
    async fn owner_cleanup_fallback_rejects_an_unbindable_sid_without_persisting_intents() {
        // #1608 (PR #1626 review round 3): a relay-failed terminate
        // whose sid cannot become a binding must be answered with
        // bad-request, never ACKed into session-less durable intents
        // that the drain's accept-any path could later execute against
        // a bound current registration.
        let state = create_test_websocket_state_with_calls().await;
        let room: jid::BareJid = "general@muc.example.com".parse().expect("room JID");
        let alice: jid::FullJid = "alice@example.com/web".parse().expect("full JID");

        let frames = super::resolve_muji_relay_outcome(
            &state,
            &room,
            &alice,
            None,
            None,
            super::MujiRelayOutcome::ProcessLocally {
                enqueue_owner_cleanup: true,
            },
            super::IqReplyAddressing {
                id: "term-unbindable",
                response_from: Some("calls.example.com"),
                response_to: Some("alice@example.com/web"),
            },
        )
        .await
        .expect("terminal frames");

        assert_eq!(frames.len(), 1);
        assert!(
            frames[0].contains("bad-request"),
            "unbindable-sid fallback must answer bad-request: {frames:?}"
        );
        let jobs = state
            .deps
            .protocol
            .call_teardown_outbox
            .claim_due(8)
            .await
            .expect("claim");
        assert!(
            jobs.is_empty(),
            "no session-less fallback intents may be persisted"
        );
    }
}
