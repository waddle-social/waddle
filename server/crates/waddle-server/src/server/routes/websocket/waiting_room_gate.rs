//! Sample room standing for the durable call gate and render its refusals.

use jid::{BareJid, FullJid};
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::muc::room_actor::GetAdminContext;
use waddle_xmpp::xep::xep_waddle_call_admission::KnockRequired;
use waddle_xmpp::{Affiliation, Role};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::cleanup::get_room_actor_result;
use super::handlers::iq::errors::forbidden_iq_error;
use super::room_standing::{occupant_moderates, room_standing, RoomStanding, ROOM_ASK_TIMEOUT};
use super::WebSocketState;
use crate::audit_trail::CallParticipant;
use crate::call_binding_runtime::CallBindingManagerError;
use crate::call_waiting_room::{AccountStanding, WaitingRoomRefusal};
use crate::permissions::host_grant::PrincipalEvidence;

pub(crate) const REMOVED_JOIN_TEXT: &str = "a moderator removed you from this call";
pub(crate) const LOCKED_JOIN_TEXT: &str =
    "A moderator locked this call. You can join when it is unlocked.";

pub(crate) async fn standing_for_device(
    state: &WebSocketState,
    room: &BareJid,
    device: &FullJid,
    subject: &CallParticipant,
) -> Option<AccountStanding> {
    let actor = get_room_actor_result(state, room).await.ok()??;
    let context = actor
        .ask(GetAdminContext {
            sender_jid: device.clone(),
        })
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .ok()?;
    Some(account_standing(state, room, subject, context.affiliation, context.role).await)
}

async fn account_standing(
    state: &WebSocketState,
    room: &BareJid,
    subject: &CallParticipant,
    affiliation: Affiliation,
    role: Role,
) -> AccountStanding {
    let account = match subject {
        CallParticipant::Member(account) | CallParticipant::Visitor(account) => &account.account,
        CallParticipant::Guest(_) => return AccountStanding::None,
    };
    standing_for_account(
        state,
        room,
        account,
        matches!(subject, CallParticipant::Visitor(_)),
        affiliation,
        role,
    )
    .await
}

pub(crate) async fn standing_for_account(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    visitor: bool,
    affiliation: Affiliation,
    role: Role,
) -> AccountStanding {
    let standing = room_standing(
        state,
        room,
        account,
        &PrincipalEvidence::NoStream,
        Some(affiliation),
    )
    .await;
    if matches!(standing, RoomStanding::Void(_)) {
        return AccountStanding::None;
    }
    if occupant_moderates(state, room, account, affiliation, role).await {
        return AccountStanding::Moderator;
    }
    if !visitor {
        AccountStanding::OwnTenant
    } else if matches!(
        standing.affiliation(),
        Some(Affiliation::Member | Affiliation::Admin | Affiliation::Owner)
    ) {
        AccountStanding::LastingRole
    } else {
        AccountStanding::None
    }
}

/// Whether `device`, seated in `room` and not in its call, may show a call
/// marker there.
pub(crate) async fn check_marker(
    state: &WebSocketState,
    room: &BareJid,
    device: &FullJid,
    affiliation: Affiliation,
    role: Role,
) -> Result<(), CallBindingManagerError> {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Ok(());
    };
    let call = CallId::try_new(room.as_str()).map_err(|_| CallBindingManagerError::UnknownOwner)?;
    let identity = Identity::from_jid(device.clone());
    let subjects = manager.audit_subjects(
        &call,
        std::slice::from_ref(&identity),
        None,
        &state.deps.occupant_id_secret,
    )?;
    let [subject] = subjects.as_slice() else {
        return Err(CallBindingManagerError::UnknownParticipantTenant);
    };
    let standing = account_standing(state, room, &subject.subject, affiliation, role).await;
    manager
        .check_marker(call, room.clone(), identity, standing)
        .await
}

/// The error for somebody a moderator removed, a lock or the waiting room
/// keeps out of the call. `None` when the check itself failed.
pub(crate) fn admission_error(error: &CallBindingManagerError) -> Option<StanzaError> {
    if error.participant_removed() {
        Some(forbidden_iq_error(REMOVED_JOIN_TEXT))
    } else if error.call_locked() {
        Some(forbidden_iq_error(LOCKED_JOIN_TEXT))
    } else {
        error.waiting_room_refusal().map(stanza_error)
    }
}

pub(crate) fn stanza_error(refusal: WaitingRoomRefusal) -> StanzaError {
    let mut error = StanzaError::new(
        ErrorType::Auth,
        DefinedCondition::Forbidden,
        "en",
        refusal.to_string(),
    );
    if refusal == WaitingRoomRefusal::KnockRequired {
        error.other = Some(KnockRequired.into());
    }
    error
}
