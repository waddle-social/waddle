//! Notification modes and desktop notifications.
//!
//! The rules (modes, defaults, what is announced) are in `crate::notify`;
//! this module only connects them to the header menu, the sidebar and
//! GNotification.

use adw::prelude::{
    ActionMapExt, ApplicationExt, Cast, GtkWindowExt, ObjectExt, StaticVariantType, ToVariant,
    WidgetExt,
};
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::{gio, glib};

use super::WaddleWindow;
use crate::accounts::{notification_id, AccountKey};
use crate::auth::store::StoredAccount;
use crate::notify::{self, NotifyMode};
use crate::session::{Conversation, Session};
use waddle_client_session::IncomingMessage;

impl WaddleWindow {
    /// The header menu's `win.notify-mode` radio action.
    pub(super) fn setup_notifications(&self) {
        let action = gio::SimpleAction::new_stateful(
            "notify-mode",
            Some(&String::static_variant_type()),
            &NotifyMode::OnMention.id().to_variant(),
        );
        let window = self.downgrade();
        action.connect_activate(move |_, target| {
            let (Some(window), Some(mode)) = (
                window.upgrade(),
                target
                    .and_then(|target| target.get::<String>())
                    .and_then(|id| NotifyMode::from_id(&id)),
            ) else {
                return;
            };
            window.choose_notify_mode(mode);
        });
        self.add_action(&action);
        self.imp()
            .notifications
            .borrow_mut()
            .set_rooms_mentions_only(crate::settings::get().rooms_mentions_only);
    }

    /// The conversation a mode applies to: a thread uses its room's.
    fn notify_target(&self) -> Option<Conversation> {
        let current = self.current_conversation()?;
        if current.thread.is_none() {
            return Some(current);
        }
        self.imp()
            .conversations
            .borrow()
            .iter()
            .find(|known| known.jid == current.jid && known.thread.is_none())
            .cloned()
    }

    /// Show the open conversation's mode in the header button and menu.
    pub(super) fn refresh_notify_button(&self) {
        let imp = self.imp();
        let Some(target) = self.notify_target() else {
            imp.notify_button.set_visible(false);
            return;
        };
        let mode = imp.notifications.borrow().mode(target.kind, &target.jid);
        imp.notify_button.set_icon_name(mode.icon());
        imp.notify_button.set_visible(true);
        if let Some(action) = self
            .lookup_action("notify-mode")
            .and_then(|action| action.downcast::<gio::SimpleAction>().ok())
        {
            action.set_state(&mode.id().to_variant());
        }
    }

    fn choose_notify_mode(&self, mode: NotifyMode) {
        let imp = self.imp();
        let (Some(target), Some(session)) = (self.notify_target(), imp.session.borrow().clone())
        else {
            return;
        };
        let stored = imp.notifications.borrow().stored(target.kind, &target.jid);
        if stored.mode == Some(mode) {
            return;
        }
        let window = self.clone();
        let generation = imp.generation.get();
        glib::spawn_future_local(async move {
            let confirmed = session.set_notify_mode(&target, mode, stored.rich).await;
            if window.imp().generation.get() != generation {
                return;
            }
            let Some(confirmed) = confirmed else {
                window.toast("Could not change notifications.");
                window.refresh_notify_button();
                return;
            };
            window
                .imp()
                .notifications
                .borrow_mut()
                .record(target.kind, &target.jid, confirmed);
            if mode == NotifyMode::Never {
                window.withdraw_conversation_notifications(&target.jid);
            }
            window.refresh_notify_button();
            window.render_conversations();
        });
    }

    /// Whether the sidebar shows this conversation as muted.
    pub(super) fn is_muted(&self, conversation: &Conversation) -> bool {
        self.imp()
            .notifications
            .borrow()
            .is_muted(conversation.kind, &conversation.jid)
    }

    /// Announce a message that arrived while the user was not reading,
    /// unless the conversation's mode says otherwise.
    pub(super) fn announce_arrival(
        &self,
        conversation: &Conversation,
        mentions_me: bool,
        sender: &str,
        body: &str,
    ) {
        let imp = self.imp();
        if !crate::settings::get().notifications
            || !imp
                .notifications
                .borrow()
                .wants(conversation.kind, &conversation.jid, mentions_me)
        {
            return;
        }
        let Some(account) = imp.account.borrow().clone() else {
            return;
        };
        let room = imp
            .conversations
            .borrow()
            .iter()
            .find(|known| known.jid == conversation.jid && known.thread.is_none())
            .map(|known| known.name.clone())
            .unwrap_or_else(|| conversation.name.clone());
        self.post_notification(&account, conversation, &room, sender, body);
        imp.notifications.borrow_mut().shown(&conversation.key());
    }

    /// Show a message's notification. Its id and its actions' target name
    /// the account, so the same room on two servers has two notifications
    /// and Reply and Mark as Read act on the account that received it.
    pub(super) fn post_notification(
        &self,
        account: &StoredAccount,
        conversation: &Conversation,
        room: &str,
        sender: &str,
        body: &str,
    ) {
        let Some(app) = self.application() else {
            return;
        };
        let account_key = AccountKey::of(account);
        let key = conversation.key();
        let mut title = notify::title(conversation.kind, sender, room);
        if self.account_count() > 1 {
            title.push_str(&format!(" · {}", account.session.jid));
        }
        let notification = gio::Notification::new(&title);
        notification.set_body(Some(body));
        let target = notification_target(&account_key, &key);
        notification.set_default_action_and_target_value("app.open-conversation", Some(&target));
        notification.add_button_with_target_value("Reply", "app.reply-conversation", Some(&target));
        notification.add_button_with_target_value(
            "Mark as Read",
            "app.mark-conversation-read",
            Some(&target),
        );
        // The same id replaces the previous notification of this conversation.
        app.send_notification(Some(&notification_id(&account_key, &key)), &notification);
    }

    /// Withdraw the selected account's notification for a conversation.
    pub(super) fn withdraw_conversation_notification(&self, app: &gtk::Application, key: &str) {
        if let Some(account) = self.active_key() {
            app.withdraw_notification(&notification_id(&account, key));
        }
    }

    /// Take the notification preferences into account: the room default
    /// follows the setting, and turning notifications off withdraws what is
    /// on screen.
    pub(super) fn apply_notification_settings(&self) {
        let settings = crate::settings::get();
        let imp = self.imp();
        imp.notifications
            .borrow_mut()
            .set_rooms_mentions_only(settings.rooms_mentions_only);
        if !settings.notifications {
            let shown = imp.notifications.borrow_mut().take_shown();
            if let (Some(app), Some(account)) = (self.application(), self.active_key()) {
                for key in shown {
                    app.withdraw_notification(&notification_id(&account, &key));
                }
            }
            // Every other account's notifications go too.
            self.withdraw_background_notifications();
        }
        self.refresh_notify_button();
        self.render_conversations();
    }

    /// Withdraw the notifications of conversations that are no longer unread.
    pub(super) fn withdraw_read_notifications(&self) {
        let imp = self.imp();
        let read = {
            let unread = imp.unread.borrow();
            imp.notifications
                .borrow_mut()
                .take_read(|key| unread.get(key).copied().unwrap_or(0) > 0)
        };
        if let (Some(app), Some(account)) = (self.application(), self.active_key()) {
            for key in read {
                app.withdraw_notification(&notification_id(&account, &key));
            }
        }
    }

    /// Withdraw every notification of a conversation and its threads.
    fn withdraw_conversation_notifications(&self, jid: &str) {
        let imp = self.imp();
        let keys: Vec<String> = imp
            .conversations
            .borrow()
            .iter()
            .filter(|known| known.jid == jid)
            .map(Conversation::key)
            .collect();
        if let (Some(app), Some(account)) = (self.application(), self.active_key()) {
            for key in keys {
                app.withdraw_notification(&notification_id(&account, &key));
                imp.notifications.borrow_mut().dismissed(&key);
            }
        }
    }

    /// A notification's "Mark as Read": read here and on the server, on
    /// the account that received it.
    pub fn mark_conversation_read(&self, account: &AccountKey, key: &str) {
        if self.active_key().as_ref() == Some(account) {
            self.mark_shown_conversation_read(key);
        } else {
            self.mark_background_read(account, key);
        }
    }

    /// Mark a conversation of the account on screen read, here and on the
    /// server.
    pub(super) fn mark_shown_conversation_read(&self, key: &str) {
        let imp = self.imp();
        let had_unread = imp.unread.borrow_mut().remove(key).is_some();
        if had_unread {
            imp.live_unread_keys.borrow_mut().insert(key.to_string());
        }
        self.queue_read(key);
        self.render_conversations();
    }

    /// A notification's "Reply": open the conversation of that account,
    /// ready to type. Another account is selected first.
    pub fn reply_in_conversation(&self, account: &AccountKey, key: &str) {
        self.open_account_conversation(account, key);
        self.imp().composer_entry.grab_focus();
    }
}

/// The target an account's notification actions carry: (account key,
/// conversation key).
pub(super) fn notification_target(account: &AccountKey, conversation: &str) -> glib::Variant {
    (account.as_str(), conversation).to_variant()
}

/// What `notification_target` made, read back. A key that is not an
/// account key (an old notification, a foreign caller) is refused.
pub fn read_notification_target(target: &glib::Variant) -> Option<(AccountKey, String)> {
    let (account, conversation) = target.get::<(String, String)>()?;
    Some((AccountKey::parse(&account)?, conversation))
}

/// A message's notification text: plain, with the mentions the timeline
/// draws (recorded under the message's ids) named as `session` knows them.
pub(super) fn notification_text(
    session: Option<&Session>,
    conversation: &str,
    message: &IncomingMessage,
    body: &str,
) -> String {
    let ids = [
        message.stanza_id.as_deref(),
        message.origin_id.as_deref(),
        message.message_id.as_deref(),
        message.reference_id.as_deref(),
    ];
    let spans = crate::markup::lookup(conversation, &ids, body);
    crate::message_text::preview(&message.sender, body, &spans, &|jid| {
        session?.display_name(jid.as_str())
    })
}
