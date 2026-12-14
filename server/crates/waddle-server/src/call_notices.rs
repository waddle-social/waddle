//! The server-authored participant notice path. Features supply meaning and
//! translations; this component owns localization, delivery and consent replay.

mod owner_end;

use jid::{BareJid, FullJid};
use serde::{Deserialize, Serialize};
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{CallBindingId, CallId};
use waddle_xmpp::protocol::OutboundEvent;
use waddle_xmpp::xep::xep0421::{
    generate_room_occupant_id, set_occupant_id_on_message, OccupantIdSecret,
};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    build_notice_message, NoticeCode, NoticeDelivery, NoticePayload, NoticeValue, NoticeValueName,
    NoticeValueText,
};
use waddle_xmpp::Stanza;
use xmpp_parsers::jingle::SessionId;
use xmpp_parsers::message::{Lang, Message};

use crate::call_binding_runtime::CallBindingManagerError;
use crate::db::{DatabaseError, WriteTransaction};
use crate::server::routes::interpret::{
    broadcast_room_system_message, deliver_direct_to_full_with_registered_remote,
    FullJidDeliveryOutcome,
};
use crate::server::routes::websocket::interpret_loop::build_interpret_deps;
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_call_settings::LanguageTag;

/// A feature defines a stable code, interpolation values, and readable text.
/// Consent-bearing notices must be activated, not just broadcast.
pub trait CallNotice: Send + Sync {
    fn payload(&self) -> NoticePayload;
    fn consent_bearing(&self) -> bool;
    fn texts(&self) -> NoticeTexts;
}

/// English is required. Keep the translations with active state so a changed
/// tenant language can be used at the next join, even on another replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeTexts {
    english: String,
    translations: Vec<(LanguageTag, String)>,
}

impl NoticeTexts {
    pub fn new(english: impl Into<String>) -> Self {
        Self {
            english: english.into(),
            translations: Vec::new(),
        }
    }

    pub fn with_translation(mut self, language: LanguageTag, body: impl Into<String>) -> Self {
        self.translations.push((language, body.into()));
        self
    }

    fn valid(&self) -> bool {
        let valid_body = |body: &str| !body.trim().is_empty() && valid_xml_text(body);
        valid_body(&self.english) && self.translations.iter().all(|(_, body)| valid_body(body))
    }

    fn readable(&self, language: &LanguageTag) -> (Lang, &str) {
        let primary = primary_language(language);
        self.translations
            .iter()
            .find(|(tag, _)| tag.as_str().eq_ignore_ascii_case(language.as_str()))
            .or_else(|| {
                self.translations
                    .iter()
                    .find(|(tag, _)| primary_language(tag).eq_ignore_ascii_case(primary))
            })
            .map_or_else(
                || (Lang::from("en"), self.english.as_str()),
                |(tag, body)| (Lang::from(tag.as_str()), body.as_str()),
            )
    }
}

fn primary_language(tag: &LanguageTag) -> &str {
    let tag = tag.as_str();
    tag.split_once('-').map_or(tag, |(primary, _)| primary)
}

#[derive(Debug, thiserror::Error)]
pub enum NoticeStateError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error("invalid active call notice")]
    InvalidNotice,
    #[error("notice state serialization failed")]
    Serialization(#[from] serde_json::Error),
    #[error("the notice's call incarnation is no longer active")]
    InactiveBinding,
}

#[derive(Debug, thiserror::Error)]
pub enum CallNoticeError {
    #[error(transparent)]
    State(#[from] NoticeStateError),
    #[error(transparent)]
    Binding(#[from] CallBindingManagerError),
    #[error("the owning tenant's call settings are unavailable")]
    TenantUnavailable,
    #[error("the call binding authority is unavailable")]
    AuthorityUnavailable,
    #[error("the room is not a valid call identifier")]
    InvalidRoom,
    #[error("consent-bearing notices must be activated room-wide")]
    ConsentRequiresActivation,
    #[error("only consent-bearing notices can be activated")]
    NotConsentBearing,
    #[error("notice delivery was unavailable")]
    DeliveryUnavailable,
}

/// Durable snapshot of the feature's current state, not a message archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActiveNotice {
    payload: NoticePayload,
    texts: NoticeTexts,
}

impl ActiveNotice {
    fn from_notice(notice: &impl CallNotice) -> Result<Self, NoticeStateError> {
        let snapshot = Self {
            payload: notice.payload(),
            texts: notice.texts(),
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    fn validate(&self) -> Result<(), NoticeStateError> {
        if self.texts.valid()
            && self
                .payload
                .values
                .iter()
                .all(|value| valid_xml_text(value.value.as_str()))
        {
            Ok(())
        } else {
            Err(NoticeStateError::InvalidNotice)
        }
    }

    fn message(
        &self,
        room: &BareJid,
        delivery: NoticeDelivery<'_>,
        language: &LanguageTag,
    ) -> Message {
        let (lang, body) = self.texts.readable(language);
        build_notice_message(room, delivery, lang, body.to_owned(), &self.payload)
    }
}

// XML 1.0 Char. Validate before storing a notice: a body or interpolation
// value that cannot be serialized must not poison every subsequent join.
fn valid_xml_text(value: &str) -> bool {
    value.chars().all(|ch| {
        matches!(ch, '\u{9}' | '\u{a}' | '\u{d}' | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
    })
}

pub(crate) fn owner_language(
    state: &WebSocketState,
    room: &BareJid,
) -> Result<LanguageTag, CallNoticeError> {
    let resolver = &state.deps.app_state.tenant_resolver;
    let tenant = resolver
        .tenant_for_muc_domain(room.domain().as_str())
        .filter(|tenant| {
            room.node().is_some() && tenant.muc_domain.as_str() == room.domain().as_str()
        })
        .ok_or(CallNoticeError::TenantUnavailable)?;
    tenant_language(state, &tenant.tenant_id)
}

fn tenant_language(
    state: &WebSocketState,
    tenant: &TenantId,
) -> Result<LanguageTag, CallNoticeError> {
    state
        .deps
        .app_state
        .tenant_resolver
        .call_settings(tenant)
        .map(|settings| settings.default_language)
        .ok_or(CallNoticeError::TenantUnavailable)
}

/// The feature's only notice delivery surface. Personal delivery may target
/// someone refused admission before they could become a room occupant.
pub struct CallNotices<'a> {
    state: &'a WebSocketState,
}

impl<'a> CallNotices<'a> {
    pub fn new(state: &'a WebSocketState) -> Self {
        Self { state }
    }

    pub async fn send_room(
        &self,
        room: &BareJid,
        notice: &impl CallNotice,
    ) -> Result<(), CallNoticeError> {
        let (snapshot, language) = self.prepare_one_off(room, notice)?;
        self.broadcast(room, &snapshot, &language).await
    }

    pub async fn send_personal(
        &self,
        room: &BareJid,
        recipient: &FullJid,
        notice: &impl CallNotice,
    ) -> Result<(), CallNoticeError> {
        let (snapshot, language) = self.prepare_one_off(room, notice)?;
        let message = personal_message(
            &snapshot,
            room,
            recipient,
            &language,
            &self.state.deps.occupant_id_secret,
        );
        let deps = build_interpret_deps(self.state, None);
        let outcome = deliver_direct_to_full_with_registered_remote(
            &deps,
            recipient,
            &Stanza::Message(message),
        )
        .await;
        match outcome {
            FullJidDeliveryOutcome::Delivered | FullJidDeliveryOutcome::QueuedDetached => Ok(()),
            _ => Err(CallNoticeError::DeliveryUnavailable),
        }
    }

    fn prepare_one_off(
        &self,
        room: &BareJid,
        notice: &impl CallNotice,
    ) -> Result<(ActiveNotice, LanguageTag), CallNoticeError> {
        if notice.consent_bearing() {
            return Err(CallNoticeError::ConsentRequiresActivation);
        }
        let snapshot = ActiveNotice::from_notice(notice)?;
        let language = owner_language(self.state, room)?;
        Ok((snapshot, language))
    }

    /// Record consent state before broadcasting it. If delivery fails, the
    /// state stays active so a later join cannot miss it.
    pub async fn activate(
        &self,
        room: &BareJid,
        binding: CallBindingId,
        notice: &impl CallNotice,
    ) -> Result<(), CallNoticeError> {
        if !notice.consent_bearing() {
            return Err(CallNoticeError::NotConsentBearing);
        }
        let snapshot = ActiveNotice::from_notice(notice)?;
        let language = owner_language(self.state, room)?;
        let code = snapshot.payload.code.clone();
        self.update(room, binding, code, Some(snapshot.clone()))
            .await?;
        self.broadcast(room, &snapshot, &language).await
    }

    /// Remove one active state. A feature sends its separate stopped notice
    /// through send_room; a terminal call automatically removes all state.
    pub async fn deactivate(
        &self,
        room: &BareJid,
        binding: CallBindingId,
        code: &NoticeCode,
    ) -> Result<(), CallNoticeError> {
        self.update(room, binding, code.clone(), None).await
    }

    async fn update(
        &self,
        room: &BareJid,
        binding: CallBindingId,
        code: NoticeCode,
        notice: Option<ActiveNotice>,
    ) -> Result<(), CallNoticeError> {
        let call = CallId::try_new(room.to_string()).map_err(|_| CallNoticeError::InvalidRoom)?;
        let manager = self
            .state
            .deps
            .app_state
            .call_binding_manager()
            .ok_or(CallNoticeError::AuthorityUnavailable)?;
        manager
            .update_active_notice(&call, binding, code, notice)
            .await?;
        Ok(())
    }

    async fn broadcast(
        &self,
        room: &BareJid,
        notice: &ActiveNotice,
        language: &LanguageTag,
    ) -> Result<(), CallNoticeError> {
        let message = notice.message(room, NoticeDelivery::RoomWide, language);
        let deps = build_interpret_deps(self.state, None);
        broadcast_room_system_message(&deps, room.clone(), Box::new(message))
            .await
            .map(|_| ())
            .ok_or(CallNoticeError::DeliveryUnavailable)
    }
}

fn personal_message(
    notice: &ActiveNotice,
    room: &BareJid,
    recipient: &FullJid,
    language: &LanguageTag,
    secret: &OccupantIdSecret,
) -> Message {
    let mut message = notice.message(room, NoticeDelivery::Personal(recipient), language);
    set_occupant_id_on_message(&mut message, &generate_room_occupant_id(room, secret));
    message
}

pub(crate) const LOCKED_JOIN_TEXT: &str =
    "A moderator locked this call. You can join when it is unlocked.";

/// Only the requesting resource should see the refusal. Echo its Jingle
/// session ID so an old refusal cannot end an unrelated join attempt.
pub(crate) fn locked_join_message(
    state: &WebSocketState,
    room: &BareJid,
    joiner: &FullJid,
    sid: SessionId,
) -> Result<Message, CallNoticeError> {
    let notice = ActiveNotice {
        payload: NoticePayload {
            code: NoticeCode::call_locked(),
            values: vec![NoticeValue {
                name: NoticeValueName::sid(),
                value: NoticeValueText::new(sid.0),
            }],
        },
        texts: NoticeTexts::new(LOCKED_JOIN_TEXT),
    };
    Ok(personal_message(
        &notice,
        room,
        joiner,
        &owner_language(state, room)?,
        &state.deps.occupant_id_secret,
    ))
}

/// Build the joiner's ordered direct response before calling the token mint.
/// Do not use the recipient mailbox: it can be overtaken by the IQ response.
pub(crate) fn join_events(
    notices: &[ActiveNotice],
    room: &BareJid,
    joiner: &FullJid,
    language: &LanguageTag,
    secret: &OccupantIdSecret,
) -> Vec<OutboundEvent> {
    notices
        .iter()
        .map(|notice| {
            OutboundEvent::SendStanza(Box::new(Stanza::Message(personal_message(
                notice, room, joiner, language, secret,
            ))))
        })
        .collect()
}

/// Both updates and replay use the same tenant writer and exact binding.
/// This keeps a concurrent activation and token admission ordered.
pub(crate) fn update_active(
    tx: &mut WriteTransaction<'_, '_>,
    call: &CallId,
    binding: CallBindingId,
    code: &NoticeCode,
    notice: Option<&ActiveNotice>,
) -> Result<(), NoticeStateError> {
    let binding = binding.to_string();
    if tx
        .query_one(
            "SELECT 1 FROM call_sfu_bindings WHERE binding_id=? AND call_id=? AND ended_at_ms IS NULL",
            crate::db_params![binding.as_str(), call.as_str()],
        )?
        .is_none()
    {
        return Err(NoticeStateError::InactiveBinding);
    }
    if let Some(notice) = notice {
        notice.validate()?;
        if &notice.payload.code != code {
            return Err(NoticeStateError::InvalidNotice);
        }
        let json = serde_json::to_string(notice)?;
        tx.execute(
            "INSERT INTO call_active_notices (binding_id, code, notice_json) VALUES (?,?,?) \
             ON CONFLICT(binding_id,code) DO UPDATE SET notice_json=excluded.notice_json",
            crate::db_params![binding.as_str(), code.as_str(), json.as_str()],
        )?;
    } else {
        tx.execute(
            "DELETE FROM call_active_notices WHERE binding_id=? AND code=?",
            crate::db_params![binding.as_str(), code.as_str()],
        )?;
    }
    Ok(())
}

pub(crate) fn active_notices(
    tx: &mut WriteTransaction<'_, '_>,
    binding: CallBindingId,
) -> Result<Vec<ActiveNotice>, NoticeStateError> {
    let mut rows = tx.query(
        "SELECT code, notice_json FROM call_active_notices WHERE binding_id=? ORDER BY code",
        crate::db_params![binding.to_string()],
    )?;
    let mut notices = Vec::new();
    while let Some(row) = rows.next_row() {
        let code: String = row.get(0)?;
        let json: String = row.get(1)?;
        let notice: ActiveNotice = serde_json::from_str(&json)?;
        notice.validate()?;
        if code != notice.payload.code.as_str() {
            return Err(NoticeStateError::InvalidNotice);
        }
        notices.push(notice);
    }
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::{LanguageTag, NoticeTexts};
    use xmpp_parsers::message::Lang;

    #[test]
    fn readable_prefers_exact_then_primary_language_then_english() {
        let tag = |value| LanguageTag::parse(value).expect("valid language tag");
        let base = NoticeTexts::new("English").with_translation(tag("nb"), "Norsk");
        let regional = NoticeTexts::new("English").with_translation(tag("nb-NO"), "Bokmål");
        let both = base.clone().with_translation(tag("nb-NO"), "Bokmål");

        assert_eq!(
            both.readable(&tag("NB-no")),
            (Lang::from("nb-NO"), "Bokmål")
        );
        assert_eq!(both.readable(&tag("nb")), (Lang::from("nb"), "Norsk"));
        assert_eq!(base.readable(&tag("nb-NO")), (Lang::from("nb"), "Norsk"));
        assert_eq!(
            regional.readable(&tag("nb")),
            (Lang::from("nb-NO"), "Bokmål")
        );
        assert_eq!(
            regional.readable(&tag("nn-NO")),
            (Lang::from("en"), "English")
        );
    }
}
