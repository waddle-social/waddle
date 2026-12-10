//! The name and description a Space's owner gives it with a XEP-0060
//! `pubsub#node_config` submission: the `pubsub#title` and
//! `pubsub#description` text fields of XEP-0060 §16.4.4.

use minidom::Element;
use waddle_xmpp::pubsub::NS_PUBSUB_OWNER;
use waddle_xmpp::xep::xep0004::{DataForm, FormType, FromElement};

const FIELD_TITLE: &str = "pubsub#title";
const FIELD_DESCRIPTION: &str = "pubsub#description";

/// Longest description a Space takes, in characters.
const MAX_DESCRIPTION_LEN: usize = 1024;

/// What a submission changes of a Space's name and description. A field the
/// form leaves out keeps its stored value (XEP-0004 §3.5).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SpaceLabelChange {
    /// The new name: trimmed, and as long as a Space's name may be.
    pub(super) title: Option<String>,
    /// The new description; `Some(None)` clears it.
    pub(super) description: Option<Option<String>>,
}

impl SpaceLabelChange {
    pub(super) fn is_empty(&self) -> bool {
        self.title.is_none() && self.description.is_none()
    }

    /// The change the `pubsub#owner` payload of a configure request asks
    /// for; a payload without a submitted form changes nothing. `None` when
    /// it cannot be processed (XEP-0060 §8.2.5, `not-acceptable`): an empty
    /// or overlong name, or an overlong description.
    pub(super) fn from_configure(payload: &Element) -> Option<Self> {
        let Some(form) = payload
            .get_child("configure", NS_PUBSUB_OWNER)
            .and_then(|configure| configure.get_child("x", "jabber:x:data"))
            .and_then(|form| DataForm::from_element(form).ok())
            .filter(|form| form.form_type == FormType::Submit)
        else {
            return Some(Self::default());
        };
        let text = |var| {
            form.field(var)
                .map(|field| field.value().unwrap_or_default().trim().to_owned())
        };
        let title = text(FIELD_TITLE);
        if let Some(title) = &title {
            crate::admin::spaces::validate_name(title).ok()?;
        }
        let description = text(FIELD_DESCRIPTION);
        if description
            .as_ref()
            .is_some_and(|description| description.chars().count() > MAX_DESCRIPTION_LEN)
        {
            return None;
        }
        Some(Self {
            title,
            description: description.map(|text| Some(text).filter(|text| !text.is_empty())),
        })
    }
}
