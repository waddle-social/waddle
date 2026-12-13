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
use crate::call_binding::AdminEnd;

impl AdminEnd {
    pub(crate) fn explanation(self) -> &'static str {
        match self {
            Self::TenantOwner => "The tenant owner ended this call.",
            Self::DeploymentOperator => "A deployment operator ended this call.",
        }
    }
}

impl CallNotice for AdminEnd {
    fn payload(&self) -> NoticePayload {
        NoticePayload {
            code: match self {
                Self::TenantOwner => NoticeCode::call_ended_by_owner(),
                Self::DeploymentOperator => NoticeCode::call_ended_by_operator(),
            },
            values: Vec::new(),
        }
    }

    fn consent_bearing(&self) -> bool {
        false
    }

    fn texts(&self) -> NoticeTexts {
        NoticeTexts::new(self.explanation())
    }
}

impl CallNotices<'_> {
    pub(crate) async fn send_admin_ended_direct(
        &self,
        end: AdminEnd,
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
        let texts = end.texts();
        let (lang, body) = texts.readable(&language);
        let mut payload = end.payload();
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
                tracing::debug!(?outcome, "admin-ended call notice recipient unavailable");
            }
        }
        Ok(())
    }
}
