//! Remote people in the interface: the names looked up for them and the
//! small marker shown after a remote person's name. The rules live in
//! `crate::remote_names`; this is the widgets and the lookup task.

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::glib;
use waddle_xmpp_client_ffi::WaddleError;

use super::WaddleWindow;
use crate::profile::Details;
use crate::remote_names::{self, Outcome, RemoteLabel, RemoteNames};

/// A flat icon button that, on hover, focus or activation, tells whose
/// address this is and which server it lives on. Hidden until given a
/// label with [`show_marker`].
pub(super) fn marker() -> gtk::MenuButton {
    let detail = gtk::Label::builder()
        .selectable(true)
        .xalign(0.0)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(8)
        .margin_end(8)
        .build();
    let popover = gtk::Popover::new();
    popover.set_child(Some(&detail));
    let button = gtk::MenuButton::builder()
        .icon_name("network-server-symbolic")
        .popover(&popover)
        .valign(gtk::Align::Center)
        .has_frame(false)
        .visible(false)
        .build();
    button.add_css_class("flat");
    button.add_css_class("dim-label");
    super::a11y::label(&button, RemoteLabel::ACCESSIBLE_LABEL);
    button
}

/// Show `button` for `label`, or hide it for a local person.
pub(super) fn show_marker(button: &gtk::MenuButton, label: Option<&RemoteLabel>) {
    let Some(label) = label else {
        button.set_visible(false);
        return;
    };
    let detail = label.detail();
    button.set_tooltip_text(Some(&detail));
    super::a11y::describe(button, &detail);
    if let Some(text) = button.popover().and_then(|popover| popover.child()) {
        if let Some(text) = text.downcast_ref::<gtk::Label>() {
            text.set_label(&detail);
        }
    }
    button.set_visible(true);
}

impl WaddleWindow {
    /// The marker for `jid`, when it is a person on another server.
    pub(super) fn remote_label(&self, jid: Option<&str>) -> Option<RemoteLabel> {
        let own = self.own_jid()?;
        remote_names::remote_label(&remote_names::account_domain(&own)?, jid)
    }

    /// The name found for a remote person.
    pub(super) fn remote_name(&self, jid: &str) -> Option<String> {
        self.imp()
            .profile
            .remote
            .borrow()
            .as_ref()?
            .name(jid)
            .map(str::to_string)
    }

    /// `shown`, or the name found for `jid` when `shown` is only its
    /// address. Asks for the name when it is not known yet (and the policy
    /// allows), redrawing labels when it arrives.
    pub(super) fn author_label(&self, jid: Option<&str>, shown: &str) -> String {
        let Some(jid) = jid else {
            return shown.to_string();
        };
        if self.remote_label(Some(jid)).is_none() || !remote_names::lacks_name(shown, jid) {
            return shown.to_string();
        }
        match self.remote_name(jid) {
            Some(name) => name,
            None => {
                self.resolve_remote(jid);
                shown.to_string()
            }
        }
    }

    /// Look up a remote person's name once, as the policy allows.
    pub(super) fn resolve_remote(&self, jid: &str) {
        let imp = self.imp();
        let (Some(session), Some(own)) = (imp.session.borrow().clone(), self.own_jid()) else {
            return;
        };
        let start = imp
            .profile
            .remote
            .borrow_mut()
            .get_or_insert_with(|| RemoteNames::for_account(&own))
            .wants_lookup(jid);
        if !start {
            return;
        }
        let generation = imp.generation.get();
        let (window, jid) = (self.clone(), jid.to_string());
        glib::spawn_future_local(async move {
            let found = session.vcard(jid.clone()).await;
            if window.imp().generation.get() != generation {
                return;
            }
            let outcome = match found {
                Ok(vcard) => {
                    let name = Details::from_wire(vcard).display_name("");
                    if name.is_empty() {
                        Outcome::Missing
                    } else {
                        Outcome::Found(name)
                    }
                }
                Err(WaddleError::Stanza { .. }) => Outcome::Refused,
                Err(_) => Outcome::Failed,
            };
            let changed = window
                .imp()
                .profile
                .remote
                .borrow_mut()
                .as_mut()
                .is_some_and(|names| names.finish(&jid, outcome));
            if changed {
                window.refresh_author_rows(&jid);
                window.render_conversations();
                window.refresh_people();
            }
        });
    }

    /// Record a name read from a profile that was opened, so every label
    /// for that person agrees with it.
    pub(super) fn learn_remote_name(&self, jid: &str, name: &str) {
        let Some(own) = self.own_jid() else {
            return;
        };
        if self.remote_label(Some(jid)).is_none() {
            return;
        }
        let changed = self
            .imp()
            .profile
            .remote
            .borrow_mut()
            .get_or_insert_with(|| RemoteNames::for_account(&own))
            .finish(jid, Outcome::Found(name.to_string()));
        if changed {
            self.refresh_author_rows(jid);
            self.render_conversations();
            self.refresh_people();
        }
    }
}
