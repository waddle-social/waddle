use jid::{BareJid, FullJid};
use waddle_xmpp::xep::xep_waddle_call_notice::{
    NoticeCode, NoticeDelivery, NoticePayload, NoticeValue, NoticeValueName, NoticeValueText,
};
use waddle_xmpp::Stanza;
use xmpp_parsers::jingle::SessionId;

use super::{
    build_interpret_deps, build_notice_message, deliver_direct_to_full_with_registered_remote,
    tenant_language, CallNotice, CallNoticeError, CallNotices, FullJidDeliveryOutcome, NoticeTexts,
};

const OWNER_END_BODY: &str = "The tenant owner ended this call.";

struct OwnerEnded;

impl CallNotice for OwnerEnded {
    fn payload(&self) -> NoticePayload {
        NoticePayload {
            code: NoticeCode::call_ended_by_owner(),
            values: Vec::new(),
        }
    }

    fn consent_bearing(&self) -> bool {
        false
    }

    fn texts(&self) -> NoticeTexts {
        NoticeTexts::new(OWNER_END_BODY)
    }
}

impl CallNotices<'_> {
    pub(crate) async fn send_owner_ended_room(
        &self,
        room: &BareJid,
    ) -> Result<(), CallNoticeError> {
        self.send_room(room, &OwnerEnded).await
    }

    pub(crate) async fn send_owner_ended_direct(
        &self,
        initiator: &BareJid,
        sid: &SessionId,
        recipients: &[&FullJid],
    ) -> Result<(), CallNoticeError> {
        let tenant = BareJid::from_parts(None, initiator.domain());
        let owner = self
            .state
            .deps
            .app_state
            .active_tenant_at_account_domain(tenant.as_str())
            .ok_or(CallNoticeError::TenantUnavailable)?;
        let language = tenant_language(self.state, &owner.tenant_id)?;
        let texts = OwnerEnded.texts();
        let (lang, body) = texts.readable(&language);
        let mut payload = OwnerEnded.payload();
        payload.values = vec![
            NoticeValue {
                name: NoticeValueName::initiator(),
                value: NoticeValueText::new(initiator.as_str()),
            },
            NoticeValue {
                name: NoticeValueName::sid(),
                value: NoticeValueText::new(sid.0.as_str()),
            },
        ];
        let deps = build_interpret_deps(self.state, None);
        for &recipient in recipients {
            let message = build_notice_message(
                &tenant,
                NoticeDelivery::Personal(recipient),
                lang.clone(),
                body.to_owned(),
                &payload,
            );
            let outcome = deliver_direct_to_full_with_registered_remote(
                &deps,
                recipient,
                &Stanza::Message(message),
            )
            .await;
            if !matches!(
                outcome,
                FullJidDeliveryOutcome::Delivered | FullJidDeliveryOutcome::QueuedDetached
            ) {
                tracing::debug!(?outcome, "owner-ended call notice recipient unavailable");
            }
        }
        Ok(())
    }
}
