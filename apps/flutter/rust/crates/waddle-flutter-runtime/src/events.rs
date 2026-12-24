use serde::Serialize;
use serde_json::Value;
use waddle_xmpp_client_ffi::{WaddleClientEvent, WaddleMessage, WaddleRemoteSpaceEvent};

use crate::dispatch::Output;
use crate::error::RuntimeError;
use crate::wire_dto::{
    WaddleActivityDto, WaddleArchivedMessageDto, WaddleBlockListChangeDto, WaddleCallEventDto,
    WaddleInboxEntryDto, WaddleMdsDisplayedEntryDto, WaddleMessageDto, WaddleMucInvitationEventDto,
    WaddlePresenceDto, WaddleRemoteSpaceEventDto, WaddleSaslConditionDto,
    WaddleStatusPreferenceDto,
};

/// Kept typed until poll serializes at the C ABI I/O boundary.
pub(crate) enum Outbound {
    Result {
        request_id: u64,
        result: Result<Box<Output>, RuntimeError>,
    },
    Event(Box<WaddleClientEvent>),
    RemoteSpace(Box<WaddleRemoteSpaceEvent>),
    SessionLifecycle,
    CallReaction(CallReaction),
    MdsDisplayed(Vec<waddle_xmpp_client_ffi::WaddleMdsDisplayedEntry>),
    Overflow,
}

#[derive(Serialize)]
pub(crate) struct CallReaction {
    from: String,
    message_type: String,
    sid: String,
    emoji: String,
}

impl CallReaction {
    pub(crate) fn from_ffi_message(message: &WaddleMessage) -> Option<Self> {
        let reaction = message.in_call_reaction.as_ref()?;
        if message.carbon.is_some() || message.muc_user {
            return None;
        }
        Some(Self {
            from: message.from.clone()?,
            message_type: message.message_type.clone(),
            sid: reaction.sid.clone(),
            emoji: reaction.emoji.clone(),
        })
    }
}

pub(crate) struct Envelope {
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
    pub(crate) outbound: Outbound,
}

impl Serialize for Envelope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut out = serializer.serialize_map(None)?;
        out.serialize_entry("generation", &self.generation)?;
        out.serialize_entry("sequence", &self.sequence)?;
        match &self.outbound {
            Outbound::Result { request_id, result } => {
                out.serialize_entry("kind", "result")?;
                out.serialize_entry("request_id", request_id)?;
                out.serialize_entry("ok", &result.is_ok())?;
                match result {
                    Ok(value) => out.serialize_entry("data", value)?,
                    Err(error) => out.serialize_entry("error", error)?,
                }
            }
            event => {
                out.serialize_entry("kind", "event")?;
                let value = event_view(event).map_err(serde::ser::Error::custom)?;
                out.serialize_entry("event", &value)?;
            }
        }
        out.end()
    }
}

#[derive(Serialize)]
struct EventView {
    #[serde(rename = "type")]
    kind: &'static str,
    data: Value,
}

fn event_view(event: &Outbound) -> Result<EventView, serde_json::Error> {
    let (kind, data) = match event {
        Outbound::Event(event) => client_event_view(event)?,
        Outbound::RemoteSpace(event) => (
            "remoteSpaceEvent",
            serde_json::to_value(WaddleRemoteSpaceEventDto::from((**event).clone()))?,
        ),
        Outbound::SessionLifecycle => ("sessionLifecycle", serde_json::json!({"mode": "fresh"})),
        Outbound::CallReaction(reaction) => ("callReaction", serde_json::to_value(reaction)?),
        Outbound::MdsDisplayed(entries) => {
            let dtos: Vec<WaddleMdsDisplayedEntryDto> =
                entries.iter().cloned().map(Into::into).collect();
            ("mdsDisplayed", serde_json::to_value(dtos)?)
        }
        Outbound::Overflow => ("error", serde_json::to_value(RuntimeError::overflow())?),
        Outbound::Result { .. } => (
            "error",
            serde_json::to_value(RuntimeError::invalid("Invalid event envelope"))?,
        ),
    };
    Ok(EventView { kind, data })
}

fn client_event_view(
    event: &WaddleClientEvent,
) -> Result<(&'static str, Value), serde_json::Error> {
    let pair = match event {
        WaddleClientEvent::Connected => ("connected", Value::Null),
        WaddleClientEvent::Disconnected => ("disconnected", Value::Null),
        WaddleClientEvent::Message { message } => (
            "message",
            serde_json::to_value(WaddleMessageDto::from(message.clone()))?,
        ),
        WaddleClientEvent::Presence { presence } => (
            "presence",
            serde_json::to_value(WaddlePresenceDto::from(presence.clone()))?,
        ),
        WaddleClientEvent::MamResult { message } => (
            "mamResult",
            serde_json::to_value(WaddleArchivedMessageDto::from(message.clone()))?,
        ),
        WaddleClientEvent::DeliveryAcked { stanza_id } => {
            ("deliveryAcked", serde_json::json!({"stanza_id": stanza_id}))
        }
        WaddleClientEvent::DeliveryFailed { stanza_id } => (
            "deliveryFailed",
            serde_json::json!({"stanza_id": stanza_id}),
        ),
        WaddleClientEvent::MessageRejected {
            stanza_id,
            from,
            to,
            reason,
        } => (
            "messageRejected",
            serde_json::json!({
                "stanza_id": stanza_id.as_str(),
                "from": from.to_string(),
                "to": to.as_ref().map(ToString::to_string),
                "reason": reason,
            }),
        ),
        WaddleClientEvent::AvatarChanged { jid, avatar_id } => (
            "avatarChanged",
            serde_json::json!({"jid": jid.to_string(), "avatar_id": avatar_id}),
        ),
        WaddleClientEvent::StatusPreferenceChanged { preference } => (
            "statusPreferenceChanged",
            serde_json::to_value(WaddleStatusPreferenceDto::from(*preference))?,
        ),
        WaddleClientEvent::InboxPush { entry } => (
            "inboxPush",
            serde_json::to_value(WaddleInboxEntryDto::from(entry.clone()))?,
        ),
        WaddleClientEvent::Call { event } => (
            "call",
            serde_json::to_value(WaddleCallEventDto::from(event.clone()))?,
        ),
        WaddleClientEvent::AuthenticationFailed { condition } => (
            "authenticationFailed",
            serde_json::json!({
                "condition": serde_json::to_value(WaddleSaslConditionDto::from(*condition))?,
            }),
        ),
        WaddleClientEvent::Error { .. } => (
            "error",
            serde_json::json!({"code": "client_error", "message": "The XMPP operation failed"}),
        ),
        WaddleClientEvent::ActivityChanged { jid, activity } => (
            "activityChanged",
            serde_json::json!({
                "jid": jid.to_string(),
                "activity": activity.clone().map(WaddleActivityDto::from),
            }),
        ),
        WaddleClientEvent::BlockListChanged { change } => (
            "blockListChanged",
            serde_json::json!({
                "change": serde_json::to_value(WaddleBlockListChangeDto::from(change.clone()))?,
            }),
        ),
        WaddleClientEvent::MucInvitation { event } => (
            "mucInvitation",
            serde_json::json!({
                "event": serde_json::to_value(WaddleMucInvitationEventDto::from(event.clone()))?,
            }),
        ),
    };
    Ok(pair)
}
