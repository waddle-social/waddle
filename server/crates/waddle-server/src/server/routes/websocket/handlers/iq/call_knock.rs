//! Room-call knock IQs from bound accounts on this process.

use jid::{BareJid, FullJid, Jid};
use minidom::Element;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::xep::xep_waddle_call_admission::{Request, NS_CALL_ADMISSION};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use super::errors::{bad_request_iq_error, forbidden_iq_error, item_not_found_iq_error};
use super::sans_io::charge_muji_action;
use super::{build_iq_error_xml_typed, iq_to_xml, visitor_calls};
use crate::audit_trail::AuditActor;
use crate::call_waiting_room::knock::{Action, Answer, KnockRequest};
use crate::server::routes::websocket::handlers::presence::call_knock_standing;
use crate::server::routes::websocket::waiting_room_gate::{LOCKED_JOIN_TEXT, REMOVED_JOIN_TEXT};
use crate::server::routes::websocket::WebSocketState;

pub(super) async fn answer(
    iq: &Iq,
    sender: Option<&FullJid>,
    muc_domain: &str,
    state: &WebSocketState,
    visitor: bool,
) -> Option<Vec<String>> {
    let to = iq.to().filter(|to| to.domain().as_str() == muc_domain)?;
    let (payload, set) = match iq {
        Iq::Set { payload, .. } if payload.ns() == NS_CALL_ADMISSION => (payload, true),
        Iq::Get { payload, .. } if payload.ns() == NS_CALL_ADMISSION => (payload, false),
        _ => return None,
    };
    let result = if let Some(sender) = sender {
        process(to, sender, payload, set, state, visitor).await
    } else {
        Err(StanzaError::new(
            ErrorType::Auth,
            DefinedCondition::NotAuthorized,
            "en",
            "Bind a resource before requesting call admission.",
        )
        .into())
    };
    Some(vec![match result {
        Ok(payload) => iq_to_xml(Iq::Result {
            from: Some(to.clone()),
            to: sender.cloned().map(Jid::from),
            id: iq.id().to_owned(),
            payload,
        }),
        Err(error) => build_iq_error_xml_typed(
            iq.id(),
            Some(to.as_str()),
            sender.map(|sender| sender.as_str()),
            *error,
        ),
    }])
}

async fn process(
    to: &Jid,
    sender: &FullJid,
    payload: &Element,
    set: bool,
    state: &WebSocketState,
    visitor: bool,
) -> Result<Option<Element>, Box<StanzaError>> {
    if let Some(mut error) = charge_muji_action(state, sender) {
        error.type_ = ErrorType::Wait;
        return Err(error.into());
    }
    if to.node().is_none() || to.resource().is_some() {
        return Err(bad_request_iq_error("Call admission requires a bare room JID.").into());
    }
    let action = match (Request::try_from(payload), set) {
        (Ok(Request::Knock), true) => Action::Knock,
        (Ok(Request::Knock), false) => Action::Read,
        (Ok(Request::Withdraw), true) => Action::Withdraw,
        _ => return Err(bad_request_iq_error("Malformed call admission request.").into()),
    };
    let room = to.to_bare();
    if let Some(error) = visitor_calls::closed_to(
        &state.deps.app_state.tenant_resolver,
        &room,
        &sender.to_bare(),
    ) {
        return Err(error.into());
    }
    let standing = call_knock_standing(state, &room, sender, visitor).await?;
    let answer = ask_call(state, &room, sender, action, standing).await?;
    match answer {
        Answer::Status(status) => Ok(Some(status.into())),
        Answer::Withdrawn => Ok(None),
        Answer::Missing => Err(item_not_found_iq_error("Requested item not found.").into()),
        Answer::Locked => Err(forbidden_iq_error(LOCKED_JOIN_TEXT).into()),
        Answer::Removed => Err(forbidden_iq_error(REMOVED_JOIN_TEXT).into()),
        Answer::TooManyDenials => Err(StanzaError::new(
            ErrorType::Cancel,
            DefinedCondition::NotAllowed,
            "en",
            "This call has denied your knock three times.",
        )
        .into()),
        Answer::TooManyStarts => Err(wait_error(
            DefinedCondition::PolicyViolation,
            "You have knocked too many times recently.",
        )),
        Answer::Full => Err(wait_error(
            DefinedCondition::ResourceConstraint,
            "The waiting room is full.",
        )),
    }
}

async fn ask_call(
    state: &WebSocketState,
    room: &BareJid,
    sender: &FullJid,
    action: Action,
    standing: crate::call_waiting_room::AccountStanding,
) -> Result<Answer, Box<StanzaError>> {
    let Some(manager) = state.deps.app_state.call_binding_manager() else {
        return Ok(Answer::Missing);
    };
    let call = CallId::try_new(room.as_str())
        .map_err(|_| bad_request_iq_error("Invalid room call address."))?;
    let subjects = manager
        .audit_subjects(
            &call,
            &[Identity::from_jid(sender.clone())],
            None,
            &state.deps.occupant_id_secret,
        )
        .map_err(|error| {
            tracing::warn!(%error, "Could not resolve call admission account");
            unavailable()
        })?;
    let Some(subject) = subjects.into_iter().next() else {
        return Err(unavailable());
    };
    manager
        .answer_knock(
            call,
            KnockRequest {
                action,
                device: sender.clone(),
                standing,
                actor: AuditActor::Participant(subject.subject),
            },
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, "Could not answer call admission request");
            unavailable()
        })
}

fn unavailable() -> Box<StanzaError> {
    wait_error(
        DefinedCondition::ServiceUnavailable,
        "Call admission is unavailable. Try again later.",
    )
}

fn wait_error(condition: DefinedCondition, text: &str) -> Box<StanzaError> {
    StanzaError::new(ErrorType::Wait, condition, "en", text).into()
}
