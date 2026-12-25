//! Room entry checks shared by presence joins and waiting-room requests.

use std::borrow::Cow;

use jid::{BareJid, FullJid};
use tracing::warn;
use waddle_xmpp::muc::room_actor::{
    GetSnapshot, JoinAffiliationGrant, JoinDenialReason, JoinPassword,
};
use waddle_xmpp::muc::RoomRegistry;
use waddle_xmpp::telemetry::attributes::{MucJoinDenyReason, StanzaErrorCondition};
use waddle_xmpp::Affiliation;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::access::get_managed_channel_for_room;
use super::access::{
    principal_witness, resolve_managed_channel_admission, ManagedChannelAffiliation,
};
use super::implementation::{JoinAdmissionDenial, ManagedAdmissionResolverOutcome};
use crate::call_waiting_room::AccountStanding;
use crate::permissions::host_grant::{PrincipalEvidence, RoomGate, StreamEvidence};
use crate::server::routes::interpret::account_owns_room_tenant;
use crate::server::routes::websocket::room_standing::{
    room_standing, RoomStanding, VoidStanding, ROOM_ASK_TIMEOUT,
};
use crate::server::routes::websocket::s2s_rooms::room_open_to_other_servers;
use crate::server::routes::websocket::waiting_room_gate::standing_for_account;
use crate::server::routes::websocket::WebSocketState;
use crate::server::xmpp_state::XmppChannelRecord;

pub(super) struct JoinPrincipal<'a> {
    pub(super) account: &'a BareJid,
    pub(super) subject: &'a str,
    pub(super) evidence: &'a PrincipalEvidence,
}

pub(super) struct ManagedJoinRefusal {
    pub(super) denial: JoinAdmissionDenial,
    /// What the join mirrors into a live room actor. The refusal comes before
    /// the actor is asked, so a stale resolver-derived affiliation would stay on
    /// the room's list until eviction. Explicit bans are left alone.
    pub(super) sync: Option<Affiliation>,
}

impl JoinAdmissionDenial {
    pub(super) fn stanza_error(self) -> StanzaError {
        StanzaError::new(
            self.error_type,
            self.condition.to_xmpp(),
            "en",
            self.message,
        )
    }
}

/// A remote principal's join (ADR-0020 D10) is decided on the evidence of the
/// stream that carried it. Whatever the room holds for it counts only while its
/// domain is admitted under the S2S snapshot this replica runs (D1), decided
/// here and not taken from the stream's own admission.
pub(super) fn check_join_principal(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    evidence: &PrincipalEvidence,
) -> Result<(), JoinAdmissionDenial> {
    if matches!(evidence, PrincipalEvidence::Stream(_))
        && !principal_witness(state, room, account, evidence)
            .is_some_and(|witness| witness.grants_honoured())
    {
        return Err(JoinAdmissionDenial {
            condition: StanzaErrorCondition::Forbidden,
            error_type: ErrorType::Auth,
            deny_reason: MucJoinDenyReason::MembershipRequired,
            resolver_outcome: ManagedAdmissionResolverOutcome::NotConsulted,
            message: Cow::Borrowed("This room does not admit your server."),
        });
    }
    Ok(())
}

/// A room an enrolled host-grant scope manages is entered through its channel
/// row and canonical grants only. Without the row it would be joined as an
/// instant room under the room actor's own admission, so it is refused, as is a
/// room whose management cannot be read.
pub(super) async fn check_uncatalogued_room(
    state: &WebSocketState,
    room: &BareJid,
) -> Result<(), JoinAdmissionDenial> {
    match state.deps.app_state.host_grants.room(room).await {
        RoomGate::Unmanaged => Ok(()),
        RoomGate::Unavailable => Err(JoinAdmissionDenial {
            condition: StanzaErrorCondition::ServiceUnavailable,
            error_type: ErrorType::Cancel,
            deny_reason: MucJoinDenyReason::ManagedChannelLookup,
            resolver_outcome: ManagedAdmissionResolverOutcome::NotConsulted,
            message: Cow::Borrowed("The room is not available."),
        }),
    }
}

/// Resolve the affiliation presented to a managed room. Only the presence
/// join applies the resolver's result to the room actor.
pub(super) async fn managed_join_affiliation(
    state: &WebSocketState,
    room: &BareJid,
    principal: JoinPrincipal<'_>,
    channel: &XmppChannelRecord,
    members_only: bool,
    allow_repairs: bool,
) -> Result<Affiliation, ManagedJoinRefusal> {
    let ManagedChannelAffiliation {
        affiliation,
        void,
        members_only,
    } = resolve_managed_channel_admission(
        state,
        principal.account,
        principal.evidence,
        room,
        channel,
        members_only,
        allow_repairs,
    )
    .await
    .map_err(|()| ManagedJoinRefusal {
        denial: JoinAdmissionDenial {
            condition: StanzaErrorCondition::InternalServerError,
            error_type: ErrorType::Wait,
            deny_reason: MucJoinDenyReason::AffiliationResolver,
            resolver_outcome: ManagedAdmissionResolverOutcome::ResolverError,
            message: Cow::Borrowed("Failed to resolve managed-channel affiliation."),
        },
        sync: None,
    })?;

    // An owner or admin standing that does not count is not the same as none:
    // its holder is refused with the reason, in an open room and whether or not
    // the room is loaded. An account of another server is no member of a
    // members-only room, and is refused as one below (XEP-0045 §7.2.6).
    if let Some(void) = void {
        if !(members_only && void == VoidStanding::NotHonoured) {
            return Err(ManagedJoinRefusal {
                denial: void_standing_denial(&void, ManagedAdmissionResolverOutcome::NoAffiliation),
                sync: None,
            });
        }
    }

    // An announcement room is moderated: the tenant's owners must enter as
    // owners and everyone else as a visitor. A configured administrator the
    // permission store has not yet seen is still an owner of the tenant's rooms.
    let affiliation = if state
        .deps
        .app_state
        .declared_room(room)
        .is_some_and(|room| room.owners_post())
        && !matches!(
            affiliation,
            Some(Affiliation::Owner | Affiliation::Admin | Affiliation::Outcast)
        )
        && account_owns_room_tenant(
            &state.deps.app_state,
            principal.account,
            principal.subject,
            room,
        )
        .await
    {
        Some(Affiliation::Owner)
    } else {
        affiliation
    };

    match affiliation {
        Some(Affiliation::Outcast) => Err(ManagedJoinRefusal {
            denial: JoinAdmissionDenial {
                condition: StanzaErrorCondition::Forbidden,
                error_type: ErrorType::Auth,
                deny_reason: MucJoinDenyReason::ChannelBan,
                resolver_outcome: ManagedAdmissionResolverOutcome::Banned,
                message: Cow::Borrowed("Banned from managed channel."),
            },
            sync: Some(Affiliation::Outcast),
        }),
        Some(affiliation) => Ok(affiliation),
        None if members_only => Err(ManagedJoinRefusal {
            denial: JoinAdmissionDenial {
                condition: StanzaErrorCondition::RegistrationRequired,
                error_type: ErrorType::Auth,
                deny_reason: MucJoinDenyReason::MembershipRequired,
                resolver_outcome: ManagedAdmissionResolverOutcome::NoAffiliation,
                message: Cow::Borrowed("Membership required to join managed channel."),
            },
            sync: Some(Affiliation::None),
        }),
        None => Ok(Affiliation::None),
    }
}

/// A room no enrolled scope manages keeps explicit affiliations in its actor,
/// which a resolver's answer does not replace. An owner or admin entry of a
/// remote principal counts only for a trusted home (ADR-0020 D8). One that is
/// not honoured contributes nothing, and the actor would count it, so the join
/// is refused. A room without a channel row is never created for a remote
/// principal: creating a room makes its creator the owner.
pub(super) async fn check_remote_room_standing(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    evidence: &PrincipalEvidence,
    stored: Option<Affiliation>,
    catalogued: bool,
    resolver_outcome: ManagedAdmissionResolverOutcome,
) -> Result<(), JoinAdmissionDenial> {
    if !matches!(evidence, PrincipalEvidence::Stream(_)) {
        return Ok(());
    }
    let standing = match stored {
        Some(stored) => Some(room_standing(state, room, account, evidence, Some(stored)).await),
        None => None,
    };
    let (condition, error_type, deny_reason, message) = match standing {
        Some(RoomStanding::Void(void)) => {
            return Err(void_standing_denial(&void, resolver_outcome));
        }
        None if !catalogued => (
            StanzaErrorCondition::ItemNotFound,
            ErrorType::Cancel,
            MucJoinDenyReason::RoomCreationNotPermitted,
            "Requested item not found.",
        ),
        Some(RoomStanding::Counts(None)) => (
            StanzaErrorCondition::Forbidden,
            ErrorType::Auth,
            MucJoinDenyReason::MembershipRequired,
            "Your standing in this room is honoured only over a \
             certificate-authenticated stream from a trusted server.",
        ),
        // A channel-backed room whose actor is not live yet is decided once it
        // has seated the joiner.
        None | Some(RoomStanding::Counts(Some(_))) => return Ok(()),
    };
    Err(JoinAdmissionDenial {
        condition,
        error_type,
        deny_reason,
        resolver_outcome,
        message: Cow::Borrowed(message),
    })
}

fn void_standing_denial(
    void: &VoidStanding,
    resolver_outcome: ManagedAdmissionResolverOutcome,
) -> JoinAdmissionDenial {
    let (condition, error_type) = if *void == VoidStanding::Unreadable {
        (StanzaErrorCondition::InternalServerError, ErrorType::Wait)
    } else {
        (StanzaErrorCondition::Forbidden, ErrorType::Auth)
    };
    JoinAdmissionDenial {
        condition,
        error_type,
        deny_reason: MucJoinDenyReason::MembershipRequired,
        resolver_outcome,
        message: Cow::Owned(void.reason()),
    }
}

pub(super) fn actor_join_denial(
    reason: JoinDenialReason,
    resolver_outcome: ManagedAdmissionResolverOutcome,
) -> JoinAdmissionDenial {
    let (condition, deny_reason, message, error_type) = match reason {
        JoinDenialReason::MembersOnly => (
            StanzaErrorCondition::RegistrationRequired,
            MucJoinDenyReason::RoomMembersOnly,
            "Membership required to join this room.",
            ErrorType::Auth,
        ),
        // XEP-0045 §7.2.8: a ban is <forbidden/> even in a members-only room.
        JoinDenialReason::Banned => (
            StanzaErrorCondition::Forbidden,
            MucJoinDenyReason::RoomBan,
            "You are banned from this room.",
            ErrorType::Auth,
        ),
        // XEP-0045 §7.2.1: no password, or a wrong one.
        JoinDenialReason::PasswordRequired => (
            StanzaErrorCondition::NotAuthorized,
            MucJoinDenyReason::RoomPasswordRequired,
            "A password is required to enter this room.",
            ErrorType::Auth,
        ),
        // XEP-0045 §7.2.10: a locked room does not (yet) exist for anyone but
        // its creator.
        JoinDenialReason::Locked => (
            StanzaErrorCondition::ItemNotFound,
            MucJoinDenyReason::RoomLocked,
            "Requested item not found.",
            ErrorType::Cancel,
        ),
    };
    JoinAdmissionDenial {
        condition,
        deny_reason,
        error_type,
        resolver_outcome,
        message: Cow::Borrowed(message),
    }
}

fn room_unavailable() -> StanzaError {
    StanzaError::new(
        ErrorType::Wait,
        DefinedCondition::ServiceUnavailable,
        "en",
        "The room is not available.",
    )
}

/// Check the same room admission that a presence join uses, without seating
/// the device, applying resolver changes or creating a room.
pub(crate) async fn call_knock_standing(
    state: &WebSocketState,
    room: &BareJid,
    sender: &FullJid,
    visitor: bool,
) -> Result<AccountStanding, Box<StanzaError>> {
    let account = sender.to_bare();
    let evidence = if visitor {
        PrincipalEvidence::Stream(StreamEvidence::co_hosted())
    } else {
        PrincipalEvidence::NoStream
    };
    check_join_principal(state, room, &account, &evidence)
        .map_err(JoinAdmissionDenial::stanza_error)?;
    if visitor {
        match room_open_to_other_servers(state, room).await {
            Some(true) => {}
            Some(false) => {
                return Err(StanzaError::new(
                    ErrorType::Cancel,
                    DefinedCondition::ItemNotFound,
                    "en",
                    "Requested item not found.",
                )
                .into());
            }
            None => return Err(room_unavailable().into()),
        }
    }
    let channel = get_managed_channel_for_room(state, room)
        .await
        .map_err(|error| {
            warn!(%room, %error, "Failed to resolve managed MUC channel");
            StanzaError::new(
                ErrorType::Wait,
                DefinedCondition::InternalServerError,
                "en",
                "Failed to resolve managed channel for room.",
            )
        })?;
    let registry = RoomRegistry::wrap(state.room_registry_of(room));
    let snapshot = match registry.get_room(room.clone()).await {
        Ok(Some(actor)) => Some(
            actor
                .ask(GetSnapshot)
                .reply_timeout(ROOM_ASK_TIMEOUT)
                .await
                .map_err(|_| room_unavailable())?,
        ),
        Ok(None) => None,
        Err(_) => return Err(room_unavailable().into()),
    };
    let managed_affiliation = match &channel {
        Some(channel) => Some(
            managed_join_affiliation(
                state,
                room,
                JoinPrincipal {
                    account: &account,
                    subject: account.as_str(),
                    evidence: &evidence,
                },
                channel,
                snapshot.as_ref().map_or(channel.members_only, |snapshot| {
                    snapshot.room.config.members_only
                }),
                false,
            )
            .await
            .map_err(|refusal| refusal.denial.stanza_error())?,
        ),
        None => {
            check_uncatalogued_room(state, room)
                .await
                .map_err(JoinAdmissionDenial::stanza_error)?;
            None
        }
    };
    let mut room_state = snapshot.ok_or_else(room_unavailable)?.room;
    let stored = room_state.affiliation(&account);
    let resolver_outcome = managed_affiliation.map_or(
        ManagedAdmissionResolverOutcome::NotConsulted,
        ManagedAdmissionResolverOutcome::Resolved,
    );
    check_remote_room_standing(
        state,
        room,
        &account,
        &evidence,
        Some(stored),
        channel.is_some(),
        resolver_outcome,
    )
    .await
    .map_err(JoinAdmissionDenial::stanza_error)?;
    if let Some(affiliation) = managed_affiliation {
        room_state.update_affiliation_from_resolver(account.clone(), affiliation);
    }
    room_state
        .check_join_eligibility(
            sender,
            JoinAffiliationGrant::Unaffiliated,
            &JoinPassword::Presented(None),
        )
        .await
        .map_err(|reason| actor_join_denial(reason, resolver_outcome).stanza_error())?;

    // The standing it would have in the room: the join applies the resolver's
    // answer before it seats anybody.
    let affiliation = room_state.affiliation(&account);
    let role = room_state.find_occupant_by_real_jid(sender).map_or_else(
        || room_state.derive_role_from_affiliation(affiliation),
        |occupant| occupant.role,
    );
    Ok(standing_for_account(state, room, &account, visitor, affiliation, role).await)
}
