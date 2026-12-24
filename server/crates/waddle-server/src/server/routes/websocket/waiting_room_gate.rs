//! Sample room standing for the durable call gate and render its refusals.

use jid::{BareJid, FullJid};
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::muc::room_actor::GetAdminContext;
use waddle_xmpp::xep::xep_waddle_call_admission::KnockRequired;
use waddle_xmpp::{Affiliation, Role};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::cleanup::get_room_actor_result;
use super::room_standing::{occupant_moderates, room_standing, RoomStanding, ROOM_ASK_TIMEOUT};
use super::WebSocketState;
use crate::audit_trail::CallParticipant;
use crate::call_binding_runtime::CallBindingManagerError;
use crate::call_waiting_room::{AccountStanding, WaitingRoomRefusal};
use crate::permissions::host_grant::PrincipalEvidence;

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

pub(crate) async fn marker_refusal(
    state: &WebSocketState,
    room: &BareJid,
    device: &FullJid,
    affiliation: Affiliation,
    role: Role,
) -> Result<Option<WaitingRoomRefusal>, CallBindingManagerError> {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Ok(None);
    };
    let call = CallId::try_new(room.as_str()).map_err(|_| CallBindingManagerError::UnknownOwner)?;
    let identities = [Identity::from_jid(device.clone())];
    let subjects =
        manager.audit_subjects(&call, &identities, None, &state.deps.occupant_id_secret)?;
    let [subject] = subjects.as_slice() else {
        return Err(CallBindingManagerError::UnknownParticipantTenant);
    };
    let standing = account_standing(state, room, &subject.subject, affiliation, role).await;
    manager
        .marker_waiting_room(call, room.clone(), device.to_bare(), standing)
        .await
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
