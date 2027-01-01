//! `urn:waddle:call-token:0`: a fresh LiveKit join token for a party of a
//! live 1:1 call (#3721).
//!
//! A page reload leaves LiveKit without ending the Jingle session. The server
//! then revokes every token it issued to that identity and ejects it if it
//! comes back with one, so the reloaded page must not reuse its cached token.
//! A 1:1 token is minted only when `session-initiate` or `session-accept` is
//! forwarded, and neither can be sent again for a live session without ringing
//! the peer. This request mints a replacement for the requester alone.
//!
//! The durable call binding authorizes it, not the SFU's in-memory registry,
//! which forgets parties on departure and is empty after a restart: the
//! binding must be live, it must have admitted both the requester and the
//! peer under the full JIDs that negotiated the session, and the peer must
//! still be in the call. A hang-up does not end the binding until the
//! provider confirms the room is gone, but the hanging-up peer leaves the
//! media, so a session its peer left is not rejoined.

use super::{
    bad_request_iq_error, build_iq_error_xml_typed, forbidden_iq_error, iq_to_xml,
    item_not_found_iq_error, not_authorized_iq_error, service_unavailable_iq_error, IqConnState,
    WebSocketState,
};
use crate::call_binding::CallBinding;
use crate::call_binding_runtime::CallBindingManager;
use jid::FullJid;
use waddle_sfu::{CallId, Identity, MediaCapabilities, SfuService};
use waddle_xmpp::protocol::handlers::jingle::scoped_call_id;
use waddle_xmpp::telemetry::attributes::{CallControlRateLimitedSurface, SfuDenialReason};
use waddle_xmpp::telemetry::call::{
    increment_call_control_rate_limited, increment_sfu_token_denied, increment_sfu_token_minted,
};
use waddle_xmpp::xep::xep_waddle_livekit_transport::WaddleLiveKitTransport;
use waddle_xmpp_core::waddle_call_token::CallTokenRefresh;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

/// A refused refresh, boxed as the IQ path carries stanza errors.
type Refusal = Box<StanzaError>;

fn provider_unavailable() -> Refusal {
    Box::new(service_unavailable_iq_error(
        "call provider unavailable; please retry",
    ))
}

/// Whether `iq` is a call token refresh addressed to this server.
pub(super) fn is_call_token_refresh_iq(iq: &Iq) -> bool {
    matches!(iq, Iq::Set { payload, .. } if CallTokenRefresh::is_refresh(payload))
}

/// Answer a call token refresh with the issued LiveKit transport.
pub(super) async fn handle_call_token_refresh_iq(
    iq: &Iq,
    domain: &str,
    state: &WebSocketState,
    sender: Option<&FullJid>,
    conn_state: &IqConnState<'_>,
    response_from: Option<&str>,
    response_to: Option<&str>,
) -> Vec<String> {
    let refuse = |error: StanzaError| {
        vec![build_iq_error_xml_typed(
            iq.id(),
            response_from,
            response_to,
            error,
        )]
    };
    let Some(sender) = sender else {
        return refuse(not_authorized_iq_error("Authentication required."));
    };
    if iq
        .to()
        .is_some_and(|to| to.resource().is_some() || to.to_bare().as_str() != domain)
    {
        return refuse(service_unavailable_iq_error(
            "Ask your own server for a call token.",
        ));
    }
    let Iq::Set { payload, .. } = iq else {
        return refuse(bad_request_iq_error("A call token refresh is an IQ set."));
    };
    let request = match CallTokenRefresh::try_from(payload) {
        Ok(request) => request,
        Err(error) => return refuse(bad_request_iq_error(&error.to_string())),
    };
    match issue(state, sender, conn_state, &request).await {
        Ok(token) => {
            let transport = WaddleLiveKitTransport::from_join_token(token);
            let result = Iq::Result {
                from: response_from.and_then(|from| from.parse().ok()),
                to: Some(sender.clone().into()),
                id: iq.id().to_owned(),
                payload: Some(transport.to_element()),
            };
            vec![iq_to_xml(result)]
        }
        Err(error) => refuse(*error),
    }
}

async fn issue(
    state: &WebSocketState,
    sender: &FullJid,
    conn_state: &IqConnState<'_>,
    request: &CallTokenRefresh,
) -> Result<waddle_sfu::JoinToken, Refusal> {
    let no_call = || -> Refusal {
        Box::new(item_not_found_iq_error(
            "No live call with that peer and session.",
        ))
    };
    // A party's peer is another full JID on its own domain.
    if request.peer.domain() != sender.domain() || request.peer == *sender {
        return Err(no_call());
    }
    // Each request costs durable reads and a mint; charge it first.
    if let Err(exceeded) = state
        .deps
        .protocol
        .call_token_refresh_rate_limit
        .check_and_record(&sender.to_bare())
    {
        tracing::warn!(jid = %sender.to_bare(), %exceeded, "rate-limit dropped call token refresh");
        increment_call_control_rate_limited(CallControlRateLimitedSurface::TokenRefresh);
        return Err(Box::new(StanzaError::new(
            ErrorType::Wait,
            DefinedCondition::PolicyViolation,
            "en",
            "call token refresh rate limit exceeded",
        )));
    }
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Err(Box::new(service_unavailable_iq_error(
            "Calls are not available.",
        )));
    };
    let sender_identity = Identity::from_jid(sender.clone());
    let peer_identity = Identity::from_jid(request.peer.clone());
    let (call, binding) =
        admitted_binding(manager, request, sender, &sender_identity, &peer_identity)
            .await?
            .ok_or_else(no_call)?;

    // The request must come from the connection that still owns the resource
    // the binding admitted, as a bound Jingle follow-up must.
    let permit = conn_state.registry_owner.and_then(|owner| {
        state
            .deps
            .protocol
            .connection_registry
            .local_binding_permit_if_owner(sender, owner)
    });
    let Some(permit) = permit.filter(|permit| permit.is_active()) else {
        return Err(Box::new(forbidden_iq_error(
            "resource binding changed before the call token refresh",
        )));
    };

    // Admit and mint in one writer command, as a forwarded `session-accept`
    // publishes its token: an end, a drain or a removal committed meanwhile,
    // on any replica, refuses the admission and no token leaves the server.
    let (scope, policy) = manager
        .current_owner_policy(&call)
        .map_err(|_| provider_unavailable())?;
    let identities = [sender_identity.clone()];
    let subjects: Vec<_> = manager
        .audit_subjects(&call, &identities, None, &state.deps.occupant_id_secret)
        .map_err(|_| provider_unavailable())?
        .into_iter()
        .map(|subject| subject.admit(MediaCapabilities::direct_call_peer().media_access()))
        .collect();
    // `None` rolls the admission back, so a refusal travels on its own.
    let (refused, mut refusal) = tokio::sync::oneshot::channel::<Refusal>();
    let minted_call = call.clone();
    let published = manager
        .publish_for_participants(
            &call,
            binding.id,
            &identities,
            &subjects,
            move |sfu, _admitted, _notices| {
                permit
                    .start_if_current(move || {
                        mint(
                            &*sfu,
                            &minted_call,
                            &sender_identity,
                            scope.account_domain(),
                            scope.muc_domain(),
                            &policy,
                        )
                        .map_err(|error| {
                            let _ = refused.send(error);
                        })
                        .ok()
                    })
                    .flatten()
            },
        )
        .await;
    match published {
        Ok(Some(token)) => Ok(token),
        Ok(None) => Err(refusal.try_recv().unwrap_or_else(|_| {
            Box::new(forbidden_iq_error(
                "call or resource binding changed before the call token refresh",
            ))
        })),
        Err(error) if error.call_locked() || error.participant_removed() => Err(no_call()),
        Err(error) => {
            tracing::warn!(room = %call.as_str(), %error, "call token refresh publication refused");
            Err(provider_unavailable())
        }
    }
}

/// The live binding of the session `request` names that admitted both
/// parties and still has the peer in its media. The session's call id is
/// scoped by its initiator, either party.
///
/// While the requester's previous connection is still in the media, the
/// refresh waits: LiveKit reports that connection's departure after the
/// mint when it lingers (a crash, a dropped network, or a duplicate
/// identity evicted on rejoin), and a departure revokes every token minted
/// before it, the fresh one too.
async fn admitted_binding(
    manager: &CallBindingManager,
    request: &CallTokenRefresh,
    sender: &FullJid,
    sender_identity: &Identity,
    peer_identity: &Identity,
) -> Result<Option<(CallId, CallBinding)>, Refusal> {
    let mut initiators = vec![sender.to_bare(), request.peer.to_bare()];
    initiators.dedup();
    for initiator in initiators {
        let Ok(call) = scoped_call_id(&initiator, &request.sid.0) else {
            continue;
        };
        let Some(binding) = manager
            .resolve_existing(&call)
            .await
            .map_err(|_| provider_unavailable())?
        else {
            continue;
        };
        if binding.end.is_some() || binding.termination_requested_at_ms.is_some() {
            continue;
        }
        let snapshot = manager
            .participant_snapshot_for_call(&call, binding.id)
            .await
            .map_err(|_| provider_unavailable())?;
        let Some(snapshot) = snapshot else {
            continue;
        };
        if !(snapshot.has_admission_for(sender_identity)
            && snapshot.has_admission_for(peer_identity)
            && snapshot.is_in_call(peer_identity))
        {
            continue;
        }
        if snapshot.is_in_call(sender_identity) {
            return Err(Box::new(service_unavailable_iq_error(
                "the previous connection is still in the call; please retry once it leaves",
            )));
        }
        return Ok(Some((call, binding)));
    }
    Ok(None)
}

/// Mint as a forwarded `session-accept` does for its sender: under the
/// owning tenant's policy, with the symmetric 1:1 grants, then register the
/// party again. The mint clears the eject the departure armed. Runs on the
/// tenant's writer thread, so it touches only in-memory state.
fn mint(
    sfu: &dyn SfuService,
    call: &CallId,
    identity: &Identity,
    domain: &str,
    muc_domain: Option<&str>,
    policy: &waddle_sfu::TenantCallsPolicy,
) -> Result<waddle_sfu::JoinToken, Refusal> {
    // A departure whose writer has not committed yet still holds the
    // registration; a token minted now would be revoked by it.
    if sfu.has_call_participant(call, identity) && !sfu.direct_call_parties(call).contains(identity)
    {
        return Err(Box::new(service_unavailable_iq_error(
            "the previous connection is still leaving the call; please retry",
        )));
    }
    let capabilities = MediaCapabilities::direct_call_peer();
    // The call holds its binding already: refreshing starts no room.
    let grant = policy
        .without_room_limit()
        .authorize(sfu, domain, muc_domain, call, identity)
        .map_err(|denial| -> Refusal {
            tracing::warn!(room = %call.as_str(), reason = %denial, "call token refresh refused by tenant calls policy");
            Box::new(forbidden_iq_error("Calls are not allowed for this account."))
        })?;
    let token = sfu
        .issue_join_token(&grant, capabilities)
        .map_err(|error| -> Refusal {
            tracing::warn!(room = %call.as_str(), %error, "call token refresh mint failed");
            increment_sfu_token_denied(SfuDenialReason::InternalError);
            provider_unavailable()
        })?;
    increment_sfu_token_minted(capabilities.media_access());
    sfu.register_call_participant(call, identity);
    Ok(token)
}
