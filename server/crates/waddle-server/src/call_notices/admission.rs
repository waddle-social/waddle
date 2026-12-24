//! Personal notices for one account's wait.

use jid::BareJid;
use waddle_xmpp::xep::xep_waddle_call_notice::{
    NoticeCode, NoticePayload, NoticeValue, NoticeValueName, NoticeValueText,
};

use super::{CallNotice, NoticeTexts};
use crate::call_binding::CallBindingError;

macro_rules! stored_notice {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub(crate) enum $name { $($variant),+ }

        impl $name {
            pub(crate) fn parse(value: &str) -> Result<Self, CallBindingError> {
                match value {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(CallBindingError::InvalidRecord),
                }
            }

            pub(crate) const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value,)+ }
            }
        }
    };
}

stored_notice!(WaiterNotice {
    Waiting => "waiting",
    Granted => "granted",
    Denied => "denied",
    Unanswered => "unanswered",
    CallEnded => "call-ended",
});

stored_notice!(ModeratorNotice {
    Waiting => "waiting",
    Admitted => "admitted",
    Denied => "denied",
    Expired => "expired",
    Withdrawn => "withdrawn",
});

impl WaiterNotice {
    fn message(self) -> (NoticeCode, &'static str) {
        match self {
            Self::Waiting => (
                NoticeCode::admission_waiting(),
                "You are waiting for a moderator to let you in.",
            ),
            Self::Granted => (
                NoticeCode::admission_granted(),
                "You can join the call now.",
            ),
            Self::Denied => (
                NoticeCode::admission_denied(),
                "A moderator did not let you into the call.",
            ),
            Self::Unanswered => (
                NoticeCode::admission_unanswered(),
                "Nobody was available to let you in. You can ask again.",
            ),
            Self::CallEnded => (NoticeCode::admission_call_ended(), "The call has ended."),
        }
    }
}

impl CallNotice for WaiterNotice {
    fn payload(&self) -> NoticePayload {
        NoticePayload {
            code: self.message().0,
            values: Vec::new(),
        }
    }

    fn consent_bearing(&self) -> bool {
        false
    }

    fn texts(&self) -> NoticeTexts {
        NoticeTexts::new(self.message().1)
    }
}

pub(crate) struct KnockNotice<'a> {
    pub(crate) account: &'a BareJid,
    pub(crate) kind: ModeratorNotice,
}

impl CallNotice for KnockNotice<'_> {
    fn payload(&self) -> NoticePayload {
        let mut values = vec![NoticeValue {
            name: NoticeValueName::account(),
            value: NoticeValueText::new(self.account.as_str()),
        }];
        let code = if self.kind == ModeratorNotice::Waiting {
            NoticeCode::knock_waiting()
        } else {
            values.push(NoticeValue {
                name: NoticeValueName::outcome(),
                value: NoticeValueText::new(self.kind.as_str()),
            });
            NoticeCode::knock_closed()
        };
        NoticePayload { code, values }
    }

    fn consent_bearing(&self) -> bool {
        false
    }

    fn texts(&self) -> NoticeTexts {
        let account = self.account;
        NoticeTexts::new(if self.kind == ModeratorNotice::Waiting {
            format!("{account} is waiting to join the call.")
        } else {
            format!("{account} is no longer waiting to join the call.")
        })
    }
}
