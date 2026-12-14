//! Conversations (rooms and DMs), the timeline and the composer.
//!
//! Each conversation's messages live in a `waddle_client_session::Timeline`;
//! this module applies the diffs it returns to a `gio::ListStore` behind a
//! virtualised `ListView`, so only changed rows are touched. Message
//! actions (react, reply, edit, delete) are in `ui/actions.rs`.

use adw::prelude::{
    ActionRowExt, AdjustmentExt, BoxExt, ButtonExt, Cast, CastNone, GestureExt, GtkWindowExt,
    ListBoxRowExt, ListItemExt, ListModelExt, NavigationPageExt, ObjectExt, TextureExt, WidgetExt,
};
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::gio::prelude::FileExtManual;
use gtk::{gdk, gio, glib};
use waddle_client_session::{
    Attachment, Delivery, HistoryPage, Reaction, Timeline, TimelineDiff, TimelineItem,
};

use std::time::Instant;

use super::images::{self, ImageState};
use super::{avatar, WaddleWindow};
use crate::attachments;
use crate::remote_servers as remote;
use crate::session::{self, Arrival, Conversation, Flavor, Kind, SessionEvent};
use crate::settings::MessageOrder;

/// One row in the list: the core's item plus where it sits.
#[derive(Clone)]
pub(super) struct Row {
    pub item: TimelineItem,
    pub layout: Layout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    /// Starts a group: shows the avatar, sender and time.
    pub header: bool,
    /// Starts a local day: shows the date above.
    pub day: bool,
}

impl Layout {
    /// Until `refresh_headers` places the row.
    const UNPLACED: Self = Self {
        header: true,
        day: false,
    };

    pub(super) fn of(timeline: &Timeline, at: usize, utc_offset_ms: i64) -> Self {
        let items = timeline.items();
        let local_day = |item: &TimelineItem| {
            (item.timestamp_ms + utc_offset_ms).div_euclid(24 * 60 * 60 * 1000)
        };
        Self {
            header: !timeline.continues_group(at, utc_offset_ms),
            day: match (
                at.checked_sub(1).and_then(|at| items.get(at)),
                items.get(at),
            ) {
                (Some(previous), Some(item)) => local_day(previous) != local_day(item),
                (None, Some(_)) => true,
                _ => false,
            },
        }
    }
}

/// How long to gather messages read in the open conversation before
/// telling the server (XEP-0430 mark-read).
const READ_DEBOUNCE_SECS: u32 = 2;
/// Bound client-side thread filtering per user request.
const HISTORY_SCAN_PAGES: u8 = 3;

impl WaddleWindow {
    pub(super) fn setup_timeline(&self) {
        let imp = self.imp();
        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let factory = gtk::SignalListItemFactory::new();
        let window = self.downgrade();
        factory.connect_setup(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let widget = row_widget();
            attach_action_gestures(&widget, item, &window);
            super::identity::attach_profile_gesture(&widget, item, &window);
            item.set_child(Some(&widget));
            item.set_activatable(false);
            item.set_selectable(false);
            // Arrow keys reach each message; Menu or Shift+F10 opens its actions.
            item.set_focusable(true);
            if let Some(parent) = widget.parent() {
                super::message_tools::attach_menu_keys(&parent, item, &window);
            }
        });
        let window = self.downgrade();
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let (Some(child), Some(object), Some(window)) = (
                item.child(),
                item.item().and_downcast::<glib::BoxedAnyObject>(),
                window.upgrade(),
            ) else {
                return;
            };
            bind_row(&window.downgrade(), &child, &object.borrow::<Row>());
        });
        factory.connect_unbind(|_, item| {
            if let Some(parts) = item
                .downcast_ref::<gtk::ListItem>()
                .and_then(|item| item.child())
                .and_then(|child| row_parts(&child))
            {
                super::media::bind(&parts.media, "", true);
                super::message_media::bind_cards(&parts.cards, &[], true);
            }
        });
        imp.timeline_view.set_factory(Some(&factory));
        imp.rows.replace(Some(rows));
        // Chat or Social order (see ui/order.rs).
        self.apply_message_order();

        // Page older history in when the user nears the top.
        let window = self.clone();
        imp.timeline_scroller
            .vadjustment()
            .connect_value_changed(move |_| {
                // Thread filtering may skip many pages. Its bounded
                // batches resume only through the Load Earlier button.
                if window.near_oldest()
                    && window
                        .current_conversation()
                        .is_some_and(|conversation| conversation.thread.is_none())
                {
                    window.load_older();
                }
            });

        // "Rooms" and "Direct Messages" above the first row of each, and a
        // server then its Space above rooms from another server.
        let window = self.downgrade();
        imp.room_list.set_header_func(move |row, before| {
            let Some(window) = window.upgrade() else {
                return;
            };
            match window.sidebar_header(row.index(), before.map(|row| row.index())) {
                Some(header) => row.set_header(Some(&super::remote_servers::header_widget(
                    &window, &header,
                ))),
                None => row.set_header(None::<&gtk::Widget>),
            }
        });

        // Coming back to the window reads the open conversation.
        self.connect_is_active_notify(|window| {
            if window.is_active() {
                window.read_current();
            }
        });
        self.setup_notifications();
        self.setup_calls();
        self.setup_composer();
        self.setup_presence_input();
        self.setup_message_tools();
        self.setup_room_tools();
        self.setup_remote_tools();
        self.setup_shortcuts();
        self.setup_link();
    }

    /// The selected account's view starts over: switching to another
    /// account, or signing out. The account's own session, controller and
    /// stored state are the runtime's (`ui/accounts.rs`) and are not
    /// touched here.
    pub(super) fn reset_view(&self) {
        let imp = self.imp();
        imp.generation.set(imp.generation.get().wrapping_add(1));
        self.end_calls();
        imp.session.take();
        imp.connected.set(false);
        self.link_reset_view();
        self.clear_membership();
        self.clear_directory_search();
        imp.conversations.replace(Vec::new());
        self.reset_remote();
        imp.timelines.replace(Default::default());
        imp.thread_roots.replace(Default::default());
        imp.thread_updates.replace(Default::default());
        imp.unread.replace(Default::default());
        imp.notifications.borrow_mut().clear();
        imp.live_unread_keys.borrow_mut().clear();
        imp.current.replace(None);
        imp.pending_open.replace(None);
        imp.read_pending.replace(Default::default());
        imp.images.replace(Default::default());
        imp.extension_commands.take();
        imp.uploading.set(false);
        imp.loading_history.replace(Default::default());
        self.reset_message_tools();
        self.refresh_message_tools();
        self.reset_inbox();
        self.reset_calendar();
        self.reset_admin();
        self.cancel_compose();
        imp.profile.reset();
        self.refresh_account_row();
        if let Some(rows) = imp.rows.borrow().as_ref() {
            rows.remove_all();
        }
        while let Some(row) = imp.room_list.first_child() {
            imp.room_list.remove(&row);
        }
        imp.composer.set_sensitive(false);
    }

    /// The selected account's connection came up (or it was already up when
    /// it was selected): load what the view shows.
    pub(super) fn view_connected(&self, generation: u64) {
        let imp = self.imp();
        let connect_epoch = imp.connect_epoch.get().wrapping_add(1);
        imp.connect_epoch.set(connect_epoch);
        imp.connected.set(true);
        self.refresh_banner();
        imp.live_unread_keys.borrow_mut().clear();
        self.spawn_on_connected(generation, connect_epoch);
        self.probe_admin(generation);
        self.refresh_message_tools();
        self.discover_extension_commands(generation, connect_epoch);
    }

    pub(super) async fn handle(&self, event: SessionEvent, generation: u64) {
        let imp = self.imp();
        match event {
            SessionEvent::Connected => self.view_connected(generation),
            SessionEvent::Disconnected => {
                imp.connect_epoch
                    .set(imp.connect_epoch.get().wrapping_add(1));
                imp.connected.set(false);
                self.presence_disconnected();
                self.refresh_call_button();
                imp.extension_commands.take();
                self.clear_membership();
                self.reset_message_tools();
                self.link_view_disconnected();
            }
            // The account's runtime handles a rejected session
            // (`ui/accounts.rs`); the view never sees it.
            SessionEvent::AuthenticationFailed => {}
            SessionEvent::Message(message) => {
                if message.call_notice.is_some() && message.message_type == "normal" {
                    return self.on_call_notice(&message);
                }
                let Some(me) = imp
                    .session
                    .borrow()
                    .as_ref()
                    .map(|session| session.me.clone())
                else {
                    return;
                };
                self.on_typing_message(&message);
                self.on_read_message(&message);
                if let Some(origin) = &message.origin_id {
                    self.on_own_message_seen(origin);
                }
                if crate::read_sync::is_receipt_only(&message)
                    || crate::typing::is_state_only(&message)
                {
                    return;
                }
                if let Some(update) = crate::session_tools::pin_update(&message, &me) {
                    return self.on_pin_update(update);
                }
                if let Some(arrival) = session::arrival(*message, &me) {
                    self.on_arrival(arrival);
                }
            }
            SessionEvent::Inbox(entry) => self.update_inbox(&entry),
            SessionEvent::Presence(presence) => {
                self.note_presence(&presence);
                if imp.profile.book.borrow_mut().apply(&presence) {
                    self.refresh_people();
                }
                self.note_roster(&presence);
                self.on_room_presence(*presence);
            }
            SessionEvent::AvatarChanged { jid, avatar_id } => {
                self.on_avatar_changed(&jid, avatar_id.as_deref())
            }
            SessionEvent::StatusPreference(preference) => {
                self.on_status_heard(crate::presence::PresenceMode::from_wire(preference))
            }
            SessionEvent::Rejected {
                id,
                from,
                to,
                reason,
            } => self.on_message_rejected(id, from, to, reason),
            SessionEvent::DeliveryAcked(id) => self.on_delivery_ack(&id),
            SessionEvent::DeliveryFailed(id) => self.on_delivery_failed(&id),
            SessionEvent::Call(event) => self.on_call_event(&event),
            SessionEvent::RemoteSpace { event, .. } => self.on_space_event(event, generation),
        }
    }

    pub(super) fn on_arrival(&self, arrival: Arrival) {
        let imp = self.imp();
        let Arrival {
            conversation,
            kind,
            message,
            mentions_me,
            delayed,
            thread,
        } = arrival;
        if kind == Kind::Direct {
            self.ensure_direct(&conversation);
        }
        let base = imp
            .conversations
            .borrow()
            .iter()
            .find(|known| known.jid == conversation && known.thread.is_none())
            .cloned();
        let Some(base) = base else {
            return;
        };
        if is_fastening(&message) {
            self.broadcast_fastening(&conversation, message);
            return;
        }
        self.remember_thread_root(&base, &message);
        // Legacy XEP-0461 replies have no explicit thread. Infer only
        // against an already known thread, preserving ordinary replies.
        let legacy_thread = thread
            .is_none()
            .then(|| {
                imp.conversations
                    .borrow()
                    .iter()
                    .find(|known| {
                        known.jid == base.jid
                            && known.thread.is_some()
                            && crate::threads::belongs_to_thread(
                                &message,
                                None,
                                known.thread.as_ref(),
                            )
                    })
                    .and_then(|known| known.thread.clone())
            })
            .flatten();
        if legacy_thread.is_some() {
            self.edit_conversation(&base.key(), |timeline| timeline.apply_live(message.clone()));
        }
        let thread = thread.or(legacy_thread);
        let destination = match thread {
            Some(thread) => self.ensure_thread(&base, thread, None),
            None => base,
        };
        let conversation = destination.key();
        let notice = (!message.own && !is_fastening(&message))
            .then(|| {
                let body = message
                    .body
                    .clone()
                    .filter(|body| !body.is_empty())
                    .or_else(|| {
                        (!message.attachments.is_empty()).then(|| "Sent a file".to_string())
                    })
                    .map(|body| {
                        let session = imp.session.borrow().clone();
                        super::notifications::notification_text(
                            session.as_ref(),
                            &destination.jid,
                            &message,
                            &body,
                        )
                    });
                (message.sender.clone(), body)
            })
            .and_then(|(sender, body)| Some((sender, body?)));
        let diffs = imp
            .timelines
            .borrow_mut()
            .entry(conversation.clone())
            .or_default()
            .apply_live(message.clone());
        self.refresh_thread_context();
        self.render_conversations();
        let added = diffs
            .iter()
            .any(|diff| matches!(diff, TimelineDiff::Append { .. }));

        if imp.current.borrow().as_deref() == Some(conversation.as_str()) {
            let stick = self.near_newest();
            self.apply(&diffs);
            if stick {
                self.scroll_to_end();
            }
        }
        self.replay_thread_updates(&destination, &message);
        self.refresh_thread_context();
        // A message held while away is already in the inbox's unread
        // count, and too old to announce.
        let Some((sender, body)) = notice.filter(|_| added && !delayed) else {
            return;
        };
        if self.is_reading(&conversation) {
            imp.live_unread_keys
                .borrow_mut()
                .insert(conversation.clone());
            self.queue_read(&conversation);
            return;
        }
        // Unread even when open, if the user is not looking: coming back
        // then marks it read on the server too.
        imp.live_unread_keys
            .borrow_mut()
            .insert(conversation.clone());
        *imp.unread
            .borrow_mut()
            .entry(conversation.clone())
            .or_default() += 1;
        self.inbox_arrival(&conversation, mentions_me);
        self.render_conversations();
        self.announce_arrival(&destination, mentions_me, &sender, &body);
    }

    fn spawn_on_connected(&self, generation: u64, connect_epoch: u64) {
        let imp = self.imp();
        let Some(session) = imp.session.borrow().clone() else {
            return;
        };
        imp.account_status.set_title("Choose a conversation");
        self.presence_connected();
        self.revalidate_avatars();
        let window = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let home = session.me.bare.domain().to_string();
            let (
                (rooms, members_only, space_images),
                inbox,
                (bookmarks, directs),
                followed,
                home_listing,
            ) = tokio::join!(
                session.rooms(),
                session.inbox(),
                session.notify_bookmarks(),
                session.followed_spaces(),
                session.browse_server(&home)
            );
            let imp = window.imp();
            if imp.generation.get() != generation
                || imp.connect_epoch.get() != connect_epoch
                || !imp.connected.get()
            {
                return;
            }
            window.set_space_images(space_images);
            if let Ok(followed) = followed {
                window.set_followed(followed);
            }
            // The own server's Spaces group its rooms; a server that lists
            // none leaves them under "Rooms".
            if let Ok(listing) = home_listing {
                window.set_home_spaces(remote::spaces_of_listing(&listing));
            }
            window.load_server_names(session.clone(), generation);
            for room in rooms.iter().filter(|room| room.autojoin) {
                window.ensure_room_joined(room);
            }
            let mut conversations = rooms;
            for direct in session::direct_from(&inbox) {
                if !conversations.iter().any(|known| known.jid == direct.jid) {
                    conversations.push(direct);
                }
            }
            // Keep DMs that arrived live but are not in the inbox yet.
            for known in imp.conversations.borrow().iter() {
                if (known.kind == Kind::Direct || known.thread.is_some())
                    && !conversations.iter().any(|c| c.key() == known.key())
                {
                    conversations.push(known.clone());
                }
            }
            imp.conversations.replace(conversations);
            imp.notifications
                .borrow_mut()
                .load(&bookmarks, &directs, members_only);
            window.refresh_notify_button();
            for entry in &inbox {
                window.apply_inbox_entry(entry, true);
            }
            window.render_conversations();
            window.load_listed_spaces(session.clone(), generation);
            window.refresh_composer();
            window.bootstrap_cursors(generation, connect_epoch);
            window.flush_outbox();

            // Reopen what was on screen (or asked for from a notification), or
            // the first room on first connect.
            let target = imp
                .pending_open
                .take()
                .or_else(|| imp.current.borrow().clone())
                .or_else(|| {
                    // The overview stays up across a reconnect.
                    (!window.inbox_open()
                        && !window.feed_open()
                        && !window.calendar_open()
                        && !window.admin_open())
                    .then(|| imp.conversations.borrow().first().map(Conversation::key))
                    .flatten()
                });
            if let Some(jid) = target {
                window.open_conversation(&jid);
            }
        });
    }

    /// Add a DM conversation the sidebar does not show yet.
    pub(super) fn ensure_direct(&self, peer: &str) {
        let imp = self.imp();
        if imp
            .conversations
            .borrow()
            .iter()
            .any(|known| known.jid == peer)
        {
            return;
        }
        if let Some(direct) = session::direct_conversation(peer) {
            imp.conversations.borrow_mut().push(direct);
            self.render_conversations();
        }
    }

    pub(super) fn render_conversations(&self) {
        let imp = self.imp();
        while let Some(row) = imp.room_list.first_child() {
            imp.room_list.remove(&row);
        }
        self.sort_conversations();
        let current = imp.current.borrow().clone();
        let only_server = self.shown_server();
        {
            let unread = imp.unread.borrow();
            for conversation in imp.conversations.borrow().iter() {
                let unread = unread.get(&conversation.key()).copied().unwrap_or(0);
                let picture = (conversation.kind == Kind::Direct)
                    .then(|| self.avatar_texture(&conversation.jid))
                    .flatten();
                // A remote peer shows by the name looked up for them, with
                // the remote marker.
                let remote = (conversation.kind == Kind::Direct && conversation.thread.is_none())
                    .then(|| self.remote_label(Some(&conversation.jid)))
                    .flatten();
                let mut shown = conversation.clone();
                if remote.is_some() {
                    shown.name = self.author_label(Some(&conversation.jid), &conversation.name);
                }
                let row = conversation_row(
                    &shown,
                    unread,
                    self.conversation_mentioned(&conversation.key()),
                    self.is_muted(conversation),
                    picture.as_ref(),
                );
                if let Some(label) = remote.as_ref() {
                    let marker = super::remote::marker();
                    super::remote::show_marker(&marker, Some(label));
                    row.add_suffix(&marker);
                }
                // The rows keep their place; a one-at-a-time list hides the
                // other servers' rows, so row and conversation indexes agree.
                row.set_visible(self.listed_on(conversation, only_server.as_deref()));
                imp.room_list.append(&row);
                if current.as_deref() == Some(conversation.key().as_str()) {
                    imp.room_list.select_row(Some(&row));
                }
            }
        }
        self.refresh_server_switcher();
        self.withdraw_read_notifications();
        self.inbox_changed();
        self.refresh_rail();
        self.refresh_thread_context();
    }

    pub(super) fn conversation_at(&self, index: i32) -> Option<Conversation> {
        let index = usize::try_from(index).ok()?;
        self.imp().conversations.borrow().get(index).cloned()
    }

    pub(super) fn current_conversation(&self) -> Option<Conversation> {
        let imp = self.imp();
        let current = imp.current.borrow().clone()?;
        imp.conversations
            .borrow()
            .iter()
            .find(|conversation| conversation.key() == current)
            .cloned()
    }

    /// Open a room or DM, or remember it for when the session has loaded.
    pub fn open_conversation(&self, jid: &str) {
        let imp = self.imp();
        let Some(conversation) = imp
            .conversations
            .borrow()
            .iter()
            .find(|conversation| conversation.key() == jid)
            .cloned()
        else {
            imp.pending_open.replace(Some(jid.to_string()));
            return;
        };
        let switching = imp.current.borrow().as_deref() != Some(jid);
        imp.current.replace(Some(conversation.key()));
        imp.thread_back.set_visible(conversation.thread.is_some());
        if switching {
            self.typing_switched();
            self.cancel_compose();
        }
        let title = sidebar_title(&conversation);
        imp.room_title.set_title(&title);
        imp.room_page.set_title(&conversation.name);
        imp.composer_placeholder
            .set_label(&format!("Message {title}"));
        self.leave_inbox();
        self.leave_calendar();
        self.leave_admin();
        imp.content_stack.set_visible_child_name("timeline");
        self.ensure_room_joined(&conversation);
        self.refresh_composer();
        self.refresh_typing_line();
        self.refresh_notify_button();
        imp.split_view.set_show_content(true);
        self.read_current();
        self.render_conversations();

        let needs_history =
            imp.timelines
                .borrow()
                .get(&conversation.key())
                .is_none_or(|timeline| {
                    timeline.older_cursor().is_none() && !timeline.history_complete()
                });
        self.rebuild_rows();
        self.refresh_history_controls();
        self.refresh_thread_context();
        self.refresh_message_tools();
        self.refresh_room_tools();
        self.scroll_to_end();
        if needs_history {
            self.load_history(conversation, None, HISTORY_SCAN_PAGES);
        }
    }

    /// Whether the user is looking at this conversation right now.
    pub(super) fn is_reading(&self, jid: &str) -> bool {
        self.is_active() && self.is_visible() && self.imp().current.borrow().as_deref() == Some(jid)
    }

    /// Clear the open conversation's unread state, here and on the server.
    pub(super) fn read_current(&self) {
        let imp = self.imp();
        let Some(jid) = imp.current.borrow().clone() else {
            return;
        };
        if !self.is_active() {
            return;
        }
        if let Some(app) = self.application() {
            self.withdraw_conversation_notification(&app, &jid);
        }
        let had_unread = imp
            .unread
            .borrow_mut()
            .remove(&jid)
            .is_some_and(|count| count > 0);
        if had_unread {
            imp.live_unread_keys.borrow_mut().insert(jid.clone());
            self.queue_read(&jid);
            self.render_conversations();
        }
    }

    /// Tell the server this conversation is read, a moment from now, once
    /// for however many messages arrive meanwhile.
    pub(super) fn queue_read(&self, jid: &str) {
        let imp = self.imp();
        if !imp.read_pending.borrow_mut().insert(jid.to_string()) {
            return;
        }
        let window = self.clone();
        glib::timeout_add_seconds_local_once(READ_DEBOUNCE_SECS, move || {
            let imp = window.imp();
            let pending: Vec<String> = imp.read_pending.borrow_mut().drain().collect();
            let Some(session) = imp.session.borrow().clone() else {
                return;
            };
            for key in pending {
                let conversation = imp
                    .conversations
                    .borrow()
                    .iter()
                    .find(|known| known.key() == key)
                    .cloned();
                if let Some(conversation) = conversation {
                    session.mark_read(&conversation);
                    window.publish_read(&conversation);
                }
            }
        });
    }

    fn refresh_history_controls(&self) {
        let imp = self.imp();
        let Some(conversation) = self.current_conversation() else {
            imp.load_earlier.set_visible(false);
            return;
        };
        let key = conversation.key();
        let complete = imp
            .timelines
            .borrow()
            .get(&key)
            .is_some_and(|timeline| timeline.history_complete());
        let loading = imp.loading_history.borrow().contains(&key);
        imp.load_earlier.set_visible(!complete);
        imp.load_earlier.set_sensitive(!loading);
        imp.load_earlier.set_label(if loading {
            "Loading…"
        } else {
            "Load Earlier"
        });
    }

    pub(super) fn load_older(&self) {
        let imp = self.imp();
        let Some(conversation) = self.current_conversation() else {
            return;
        };
        let cursor = {
            let timelines = imp.timelines.borrow();
            let timeline = timelines.get(&conversation.key());
            if timeline.is_some_and(|timeline| timeline.history_complete()) {
                return;
            }
            timeline.and_then(|timeline| timeline.older_cursor().map(str::to_string))
        };
        self.load_history(conversation, cursor, HISTORY_SCAN_PAGES);
    }

    fn load_history(&self, conversation: Conversation, before: Option<String>, remaining: u8) {
        let imp = self.imp();
        let key = conversation.key();
        if !imp.loading_history.borrow_mut().insert(key.clone()) {
            return;
        }
        let Some(session) = imp.session.borrow().clone() else {
            imp.loading_history.borrow_mut().remove(&key);
            self.refresh_history_controls();
            return;
        };
        self.refresh_history_controls();
        let initial = before.is_none();
        let generation = imp.generation.get();
        let window = self.clone();
        glib::spawn_future_local(async move {
            let requested_cursor = before.clone();
            let result = session.history(&conversation, before).await;
            let imp = window.imp();
            if imp.generation.get() != generation {
                return;
            }
            imp.loading_history.borrow_mut().remove(&key);
            window.refresh_history_controls();
            let page = match result {
                Ok(page) => page,
                Err(message) => {
                    window.cancel_jump();
                    window.toast(&message);
                    return;
                }
            };
            // Remember originals before discovering threads: a root can be
            // earlier in this page than its replies.
            for entry in &page.messages {
                window.remember_thread_root(&conversation, &entry.message);
            }
            let mut selected = Vec::new();
            for entry in page.messages {
                if is_fastening(&entry.message) {
                    window.broadcast_fastening(&conversation.jid, entry.message.clone());
                    selected.push(entry.message);
                    continue;
                }
                if let Some(thread) = entry.thread.as_ref() {
                    window.ensure_thread(&conversation, thread.clone(), None);
                }
                if crate::threads::belongs_to_thread(
                    &entry.message,
                    entry.thread.as_ref(),
                    conversation.thread.as_ref(),
                ) {
                    selected.push(entry.message);
                }
            }
            let had_content = selected.iter().any(|message| !is_fastening(message));
            let advanced = page.first_id.is_some() && page.first_id != requested_cursor;
            let context_messages: Vec<_> = selected
                .iter()
                .filter(|message| !is_fastening(message))
                .cloned()
                .collect();
            let next_cursor = page.first_id.clone();
            let diffs = imp
                .timelines
                .borrow_mut()
                .entry(key.clone())
                .or_default()
                .apply_history_page(
                    selected,
                    page.first_id,
                    if page.complete {
                        HistoryPage::Complete
                    } else {
                        HistoryPage::Partial
                    },
                );
            let current = imp.current.borrow().as_deref() == Some(key.as_str());
            if current {
                window.apply(&diffs);
            }
            for message in &context_messages {
                window.replay_thread_updates(&conversation, message);
            }
            window.render_conversations();
            window.refresh_thread_context();
            window.refresh_history_controls();
            if !current {
                return;
            }
            let pushed = diffs.iter().find_map(|diff| match diff {
                TimelineDiff::PushFront { items } => Some(items.len()),
                _ => None,
            });
            if initial {
                window.scroll_to_end();
            } else if let Some(pushed) = pushed {
                // Older rows go above the view in Chat order and below it in
                // Social, where nothing moves.
                if window.message_order() == MessageOrder::Chat {
                    window.scroll_to(pushed);
                }
            }
            // Skip a bounded batch of irrelevant pages. The explicit
            // Load Earlier button resumes once that budget is exhausted.
            if !page.complete && !had_content && advanced && remaining > 1 {
                window.load_history(conversation, next_cursor, remaining - 1);
            }
            // A jump to a pinned or searched message waits on older pages.
            window.advance_jump();
        });
    }

    pub(super) fn set_delivery(&self, id: &str, delivery: Delivery) {
        let imp = self.imp();
        let current = imp.current.borrow().clone();
        let mut current_diffs = Vec::new();
        for (jid, timeline) in imp.timelines.borrow_mut().iter_mut() {
            let diffs = timeline.set_delivery(id, delivery);
            if current.as_deref() == Some(jid.as_str()) {
                current_diffs.extend(diffs);
            }
        }
        self.apply(&current_diffs);
    }

    /// Run `edit` on this conversation's timeline, and show its diffs if
    /// the conversation is open. Async results name the conversation they
    /// started in, so a switch meanwhile cannot misdirect them.
    pub(super) fn edit_conversation(
        &self,
        jid: &str,
        edit: impl FnOnce(&mut Timeline) -> Vec<TimelineDiff>,
    ) {
        let imp = self.imp();
        let diffs = edit(
            imp.timelines
                .borrow_mut()
                .entry(jid.to_string())
                .or_default(),
        );
        if imp.current.borrow().as_deref() == Some(jid) {
            self.apply(&diffs);
        }
    }

    /// Bring the list store in step with the open conversation's timeline.
    pub(super) fn apply(&self, diffs: &[TimelineDiff]) {
        let imp = self.imp();
        let Some(rows) = imp.rows.borrow().clone() else {
            return;
        };
        let mut touched: Vec<usize> = Vec::new();
        for diff in diffs {
            match diff {
                TimelineDiff::PushFront { items } => {
                    let objects: Vec<glib::BoxedAnyObject> = items
                        .iter()
                        .map(|item| boxed(item.clone(), Layout::UNPLACED))
                        .collect();
                    rows.splice(0, 0, &objects);
                    touched.iter_mut().for_each(|at| *at += items.len());
                    touched.extend(0..=items.len());
                }
                TimelineDiff::Append { items } => {
                    let start = rows.n_items() as usize;
                    let objects: Vec<glib::BoxedAnyObject> = items
                        .iter()
                        .map(|item| boxed(item.clone(), Layout::UNPLACED))
                        .collect();
                    rows.extend_from_slice(&objects);
                    touched.extend(start..start + items.len());
                }
                TimelineDiff::Set { index, item } => {
                    let at = *index as usize;
                    rows.splice(*index, 1, &[boxed((**item).clone(), Layout::UNPLACED)]);
                    touched.extend([at, at + 1]);
                }
                _ => {}
            }
        }
        self.refresh_headers(&rows, touched);
    }

    /// Recompute the group header for these rows from the core.
    fn refresh_headers(&self, rows: &gio::ListStore, mut touched: Vec<usize>) {
        let imp = self.imp();
        let Some(jid) = imp.current.borrow().clone() else {
            return;
        };
        let timelines = imp.timelines.borrow();
        let Some(timeline) = timelines.get(&jid) else {
            return;
        };
        let offset = utc_offset_ms();
        touched.sort_unstable();
        touched.dedup();
        for at in touched {
            let Some(item) = timeline.items().get(at) else {
                continue;
            };
            let layout = Layout::of(timeline, at, offset);
            let Ok(position) = u32::try_from(at) else {
                continue;
            };
            let current = rows
                .item(position)
                .and_downcast::<glib::BoxedAnyObject>()
                .map(|object| object.borrow::<Row>().layout);
            if current != Some(layout) {
                rows.splice(position, 1, &[boxed(item.clone(), layout)]);
            }
        }
    }

    pub(super) fn rebuild_rows(&self) {
        let imp = self.imp();
        let Some(rows) = imp.rows.borrow().clone() else {
            return;
        };
        rows.remove_all();
        let Some(jid) = imp.current.borrow().clone() else {
            return;
        };
        let timelines = imp.timelines.borrow();
        let empty = Timeline::new();
        let timeline = timelines.get(&jid).unwrap_or(&empty);
        let offset = utc_offset_ms();
        let objects: Vec<glib::BoxedAnyObject> = timeline
            .items()
            .iter()
            .enumerate()
            .map(|(at, item)| boxed(item.clone(), Layout::of(timeline, at, offset)))
            .collect();
        rows.extend_from_slice(&objects);
    }

    pub(super) fn scroll_to_end(&self) {
        let imp = self.imp();
        let count = imp
            .rows
            .borrow()
            .as_ref()
            .map_or(0, |rows| rows.n_items() as usize);
        if count > 0 {
            // The newest message: the last store row, or the top in Social.
            self.scroll_to(count - 1);
        }
    }

    pub(super) fn scroll_to(&self, index: usize) {
        let count = self
            .imp()
            .rows
            .borrow()
            .as_ref()
            .map_or(0, |rows| rows.n_items() as usize);
        let index = super::order::display_index(self.message_order(), count, index);
        let Ok(index) = u32::try_from(index) else {
            return;
        };
        let view = self.imp().timeline_view.clone();
        // After the list has laid out the new rows.
        glib::idle_add_local_once(move || {
            view.scroll_to(index, gtk::ListScrollFlags::NONE, None);
        });
    }
}

pub(super) fn is_fastening(message: &waddle_client_session::IncomingMessage) -> bool {
    message.safety_scores.is_some()
        || message.reaction.is_some()
        || message.replaces_id.is_some()
        || message.retracts_id.is_some()
        || message.moderates_id.is_some()
}

fn sidebar_title(conversation: &Conversation) -> String {
    if conversation.thread.is_some() {
        return format!("Thread: {}", conversation.name);
    }
    match (conversation.kind, conversation.flavor) {
        (Kind::Room, Flavor::Plain | Flavor::Forum) => format!("# {}", conversation.name),
        _ => conversation.name.clone(),
    }
}

/// A room's `#` tile or a DM's avatar, the name, and any unread count.
fn conversation_row(
    conversation: &Conversation,
    unread: u32,
    mentioned: bool,
    muted: bool,
    picture: Option<&gdk::Texture>,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(glib::markup_escape_text(&conversation.name))
        .title_lines(1)
        .activatable(true)
        .build();
    row.add_css_class("conversation");
    if conversation.thread.is_some() {
        row.set_subtitle("Thread");
    }
    let icon: gtk::Widget = match conversation.kind {
        Kind::Room => super::rooms::room_tile(conversation.flavor),
        Kind::Direct => {
            let avatar = avatar::avatar(28);
            avatar::set_name(&avatar, &conversation.name);
            avatar.set_custom_image(picture);
            avatar.upcast()
        }
    };
    icon.set_valign(gtk::Align::Center);
    row.add_prefix(&icon);
    if unread > 0 {
        let count = if unread > 99 {
            "99+".to_string()
        } else {
            unread.to_string()
        };
        let badge = gtk::Label::builder()
            .label(if mentioned {
                format!("@{count}")
            } else {
                count
            })
            .valign(gtk::Align::Center)
            .build();
        badge.add_css_class("unread-badge");
        badge.add_css_class("numeric");
        let phrase = if mentioned {
            format!("{}, you were mentioned", super::a11y::unread_phrase(unread))
        } else {
            super::a11y::unread_phrase(unread)
        };
        super::a11y::label(&badge, &phrase);
        row.add_suffix(&badge);
        row.add_css_class("unread");
        super::a11y::describe(&row, &phrase);
    }
    if muted {
        let icon = gtk::Image::from_icon_name("notifications-disabled-symbolic");
        icon.set_valign(gtk::Align::Center);
        icon.add_css_class("dim-label");
        icon.set_tooltip_text(Some("Notifications are off"));
        super::a11y::label(&icon, "Notifications are off");
        row.add_suffix(&icon);
    }
    row
}

pub(super) fn boxed(item: TimelineItem, layout: Layout) -> glib::BoxedAnyObject {
    glib::BoxedAnyObject::new(Row { item, layout })
}

pub(super) fn utc_offset_ms() -> i64 {
    glib::DateTime::now_local()
        .map(|now| now.utc_offset().as_milliseconds())
        .unwrap_or(0)
}

/// Right-click and long-press open the message's actions.
fn attach_action_gestures(
    widget: &gtk::Box,
    item: &gtk::ListItem,
    window: &glib::WeakRef<WaddleWindow>,
) {
    // Capture phase: the selectable body label would otherwise claim a
    // right-click for its own Cut/Copy/Paste menu.
    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let (list_item, owner) = (item.downgrade(), window.clone());
    click.connect_pressed(move |gesture, _, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let (Some(item), Some(window)) = (list_item.upgrade(), owner.upgrade()) {
            window.show_message_actions(&item, x, y);
        }
    });
    widget.add_controller(click);

    let press = gtk::GestureLongPress::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let (list_item, owner) = (item.downgrade(), window.clone());
    press.connect_pressed(move |gesture, x, y| {
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let (Some(item), Some(window)) = (list_item.upgrade(), owner.upgrade()) {
            window.show_message_actions(&item, x, y);
        }
    });
    widget.add_controller(press);
}

/// Avatar gutter beside sender and time, reply quote, body, images and
/// reaction chips, under the date when the row starts a day. A row that
/// continues its group shows its time in the gutter on hover instead.
fn row_widget() -> gtk::Box {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);

    let day = gtk::Box::builder()
        .spacing(12)
        .margin_top(16)
        .margin_bottom(8)
        .build();
    day.add_css_class("day-divider");
    let day_label = gtk::Label::new(None);
    day_label.add_css_class("caption-heading");
    day_label.add_css_class("dim-label");
    for (at, widget) in [
        gtk::Separator::new(gtk::Orientation::Horizontal).upcast::<gtk::Widget>(),
        day_label.upcast(),
        gtk::Separator::new(gtk::Orientation::Horizontal).upcast(),
    ]
    .into_iter()
    .enumerate()
    {
        widget.set_valign(gtk::Align::Center);
        widget.set_hexpand(at != 1);
        day.append(&widget);
    }

    let row = gtk::Box::builder()
        .spacing(12)
        .accessible_role(gtk::AccessibleRole::Group)
        .build();
    row.add_css_class("waddle-message");
    let gutter = gtk::Stack::builder()
        .width_request(GUTTER)
        .vhomogeneous(false)
        .build();
    let avatar = avatar::avatar(GUTTER);
    avatar.set_valign(gtk::Align::Start);
    gutter.add_named(&avatar, Some("avatar"));
    let gutter_time = gtk::Label::builder()
        .valign(gtk::Align::Start)
        .margin_top(3)
        .build();
    for class in ["gutter-time", "caption", "numeric", "dim-label"] {
        gutter_time.add_css_class(class);
    }
    gutter.add_named(&gutter_time, Some("time"));

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .hexpand(true)
        .build();
    let header = gtk::Box::builder().spacing(8).build();
    let sender = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    sender.add_css_class("sender");
    let time = gtk::Label::builder()
        .xalign(0.0)
        .valign(gtk::Align::Baseline)
        .build();
    for class in ["caption", "numeric", "dim-label"] {
        time.add_css_class(class);
    }
    header.append(&sender);
    header.append(&super::remote::marker());
    header.append(&time);

    let reply = gtk::Box::builder()
        .spacing(6)
        .halign(gtk::Align::Start)
        .build();
    reply.add_css_class("reply-quote");
    let reply_icon = gtk::Image::from_icon_name("mail-reply-sender-symbolic");
    reply_icon.add_css_class("dim-label");
    let reply_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    reply_label.add_css_class("caption");
    reply.append(&reply_icon);
    reply.append(&reply_label);

    let body = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .build();
    body.add_css_class("body");
    let attachments = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .halign(gtk::Align::Start)
        .build();
    let media = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let cards = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let reactions = gtk::Box::builder().spacing(6).margin_top(2).build();
    reactions.add_css_class("reactions");

    content.append(&header);
    content.append(&reply);
    content.append(&body);
    content.append(&media);
    content.append(&attachments);
    content.append(&cards);
    content.append(&reactions);
    let judgments = gtk::Box::new(gtk::Orientation::Vertical, 4);
    content.append(&judgments);
    let thread = gtk::Button::builder()
        .label("Reply in Thread")
        .halign(gtk::Align::Start)
        .build();
    for class in ["flat", "caption", "thread-link"] {
        thread.add_css_class(class);
    }
    content.append(&thread);
    row.append(&gutter);
    row.append(&content);
    // The toolbar floats over the row's top corner while the pointer or
    // keyboard focus is on it (see style.css).
    let overlay = gtk::Overlay::new();
    overlay.add_css_class("message-overlay");
    overlay.set_child(Some(&row));
    overlay.add_overlay(&super::message_tools::new_toolbar());
    outer.append(&day);
    outer.append(&overlay);
    outer
}

/// The avatar column's width.
const GUTTER: i32 = 36;

struct RowParts {
    day: gtk::Box,
    day_label: gtk::Label,
    row: gtk::Box,
    toolbar: gtk::Box,
    gutter: gtk::Stack,
    avatar: adw::Avatar,
    gutter_time: gtk::Label,
    header: gtk::Box,
    sender: gtk::Label,
    time: gtk::Label,
    reply: gtk::Box,
    reply_label: gtk::Label,
    body: gtk::Label,
    media: gtk::Box,
    attachments: gtk::Box,
    cards: gtk::Box,
    reactions: gtk::Box,
    judgments: gtk::Box,
    thread: gtk::Button,
}

fn row_parts(widget: &gtk::Widget) -> Option<RowParts> {
    let day = widget.first_child().and_downcast::<gtk::Box>()?;
    let overlay = day.next_sibling().and_downcast::<gtk::Overlay>()?;
    let row = overlay.child().and_downcast::<gtk::Box>()?;
    let toolbar = overlay.last_child().and_downcast::<gtk::Box>()?;
    let gutter = row.first_child().and_downcast::<gtk::Stack>()?;
    let content = gutter.next_sibling()?;
    let header = content.first_child().and_downcast::<gtk::Box>()?;
    let reply = header.next_sibling().and_downcast::<gtk::Box>()?;
    let body = reply.next_sibling().and_downcast::<gtk::Label>()?;
    let media = body.next_sibling().and_downcast::<gtk::Box>()?;
    let attachments = media.next_sibling().and_downcast::<gtk::Box>()?;
    let cards = attachments.next_sibling().and_downcast::<gtk::Box>()?;
    let reactions = cards.next_sibling().and_downcast::<gtk::Box>()?;
    let judgments = reactions.next_sibling().and_downcast::<gtk::Box>()?;
    let thread = judgments.next_sibling().and_downcast::<gtk::Button>()?;
    Some(RowParts {
        day_label: day.first_child()?.next_sibling().and_downcast()?,
        avatar: gutter.child_by_name("avatar").and_downcast()?,
        gutter_time: gutter.child_by_name("time").and_downcast()?,
        sender: header.first_child().and_downcast()?,
        time: header.last_child().and_downcast()?,
        reply_label: reply.last_child().and_downcast()?,
        day,
        row,
        toolbar,
        gutter,
        header,
        reply,
        body,
        media,
        attachments,
        cards,
        reactions,
        judgments,
        thread,
    })
}

fn bind_row(window: &glib::WeakRef<WaddleWindow>, widget: &gtk::Widget, row: &Row) {
    let Some(parts) = row_parts(widget) else {
        return;
    };
    let item = &row.item;
    // A discarded unsent message keeps its row (rows are addressed by
    // position) but shows nothing.
    widget.set_visible(
        !window
            .upgrade()
            .is_some_and(|window| window.is_discarded(item)),
    );
    // Newest first reads each message on its own: the group start and the
    // day divider are positions in oldest-first order, so every message
    // names its sender and its own day instead.
    let social = crate::settings::get().message_order == MessageOrder::Social;
    let Layout { header, day } = if social {
        Layout {
            header: true,
            day: false,
        }
    } else {
        row.layout
    };
    parts.day.set_visible(day);
    if day {
        parts.day_label.set_label(&format_day(item.timestamp_ms));
    }
    let time = format_time(item.timestamp_ms);
    parts.header.set_visible(header);
    parts.row.set_css_classes(if header {
        &["waddle-message", "starts-group"]
    } else {
        &["waddle-message"]
    });
    parts
        .gutter
        .set_visible_child_name(if header { "avatar" } else { "time" });
    avatar::set_name(&parts.avatar, &item.sender);
    parts.gutter_time.set_label(&time);
    parts.sender.set_label(&item.sender);
    if let Some(window) = window.upgrade() {
        window.decorate_author(&parts.avatar, &parts.sender, item);
    }
    if social {
        parts.time.set_label(&stamp(item.timestamp_ms));
    } else {
        parts.time.set_label(&time);
    }

    match &item.reply {
        Some(reply) => {
            let who = reply.sender.as_deref().unwrap_or("a message");
            let what = if reply.target_retracted {
                "Message deleted".to_string()
            } else {
                match reply.snippet.as_deref() {
                    Some(snippet) if super::media::is_media_only(snippet) => "Photo".to_string(),
                    // Mentions by display name, as the quoted row draws them.
                    Some(snippet) => match window.upgrade() {
                        Some(window) => {
                            let conversation = window
                                .current_conversation()
                                .map(|conversation| conversation.jid)
                                .unwrap_or_default();
                            window.recorded_preview(&conversation, &reply.target_id, who, snippet)
                        }
                        None => crate::message_text::preview(who, snippet, &[], &|_| None),
                    },
                    None => "Original message not loaded".to_string(),
                }
            };
            parts.reply_label.set_markup(&format!(
                "<b>{}</b>  <i>{}</i>",
                glib::markup_escape_text(who),
                glib::markup_escape_text(&what)
            ));
            parts.reply.set_visible(true);
        }
        None => parts.reply.set_visible(false),
    }

    let body = &parts.body;
    for class in ["dim-label", "error"] {
        body.remove_css_class(class);
    }
    parts.row.remove_css_class("sending");
    let (pinned, jumped) = window.upgrade().map_or((false, false), |window| {
        (window.is_pinned(item), window.is_highlighted(item))
    });
    for (class, on) in [
        ("pinned", pinned && !item.retracted),
        ("jump-target", jumped),
    ] {
        if on {
            parts.row.add_css_class(class);
        } else {
            parts.row.remove_css_class(class);
        }
    }
    super::media::bind(&parts.media, &item.body, item.retracted);
    // Link preview cards and the sticker marker, which the timeline does
    // not carry (see media_index.rs).
    let extras = window
        .upgrade()
        .and_then(|window| super::message_media::of(&window, item));
    let is_sticker = extras.as_ref().is_some_and(|extras| extras.sticker);
    super::message_media::bind_cards(
        &parts.cards,
        extras
            .as_ref()
            .map_or(&[], |extras| extras.cards.as_slice()),
        item.retracted,
    );
    bind_reactions(window, &parts.reactions, item);
    super::message_tools::bind_toolbar(window, &parts.toolbar, widget, item);
    super::judgments::bind(&parts.judgments, item);
    // Replace the button on each bind so recycled rows retain no old target.
    let button = gtk::Button::builder()
        .label("Reply in Thread")
        .halign(gtk::Align::Start)
        .build();
    for class in ["flat", "caption", "thread-link"] {
        button.add_css_class(class);
    }
    button.set_visible(
        !item.retracted
            && item.reference_id.is_some()
            && window
                .upgrade()
                .and_then(|window| window.current_conversation())
                .is_some_and(|conversation| conversation.thread.is_none()),
    );
    let (owner, target) = (window.clone(), item.clone());
    button.connect_clicked(move |_| {
        if let Some(window) = owner.upgrade() {
            window.open_message_thread(&target, false);
        }
    });
    if let Some(parent) = parts.thread.parent().and_downcast::<gtk::Box>() {
        parent.remove(&parts.thread);
        parent.append(&button);
    }
    match window.upgrade() {
        Some(window) => {
            bind_attachments(&window, &parts.attachments, item, extras.as_ref());
        }
        None => parts.attachments.set_visible(false),
    }
    let name_row = |delivery: Option<&str>| {
        super::a11y::label(
            &parts.row,
            &super::a11y::message_phrase(
                &item.sender,
                &if social {
                    stamp(item.timestamp_ms)
                } else {
                    time.clone()
                },
                item.edited,
                pinned && !item.retracted,
                delivery,
            ),
        );
    };
    name_row(None);
    if item.retracted {
        body.set_markup("<i>Message deleted</i>");
        body.add_css_class("dim-label");
        body.set_visible(true);
        return;
    }
    // A sticker's text is its description, for clients that draw none.
    let mut markup = if is_sticker || super::media::is_media_only(&item.body) {
        String::new()
    } else {
        // XEP-0245 actions read "* sender action", in italics.
        // Bold, code and quotes from XEP-0394 spans, and mentions by
        // display name (see markup.rs).
        let window = window.upgrade();
        let spans = window
            .as_ref()
            .map(|window| super::composer_view::spans_of(window, item))
            .unwrap_or_default();
        let session = window
            .as_ref()
            .and_then(|window| window.imp().session.borrow().clone());
        let name_of = |jid: &jid::BareJid| session.as_ref()?.display_name(jid.as_str());
        crate::message_text::styled_markup(&item.sender, &item.body, &spans, &name_of)
    };
    let mut note = |text: &str| {
        if !markup.is_empty() {
            markup.push(' ');
        }
        markup.push_str(&format!("<span size=\"small\" alpha=\"60%\">{text}</span>"));
    };
    if item.edited {
        note("(edited)");
    }
    if pinned {
        note("· Pinned");
    }
    if let Some((shown, latest)) = window
        .upgrade()
        .and_then(|window| window.delivery_shown(item))
    {
        if shown.is_pending() {
            parts.row.add_css_class("sending");
        }
        if shown == crate::delivery::Shown::Failed {
            body.add_css_class("error");
        }
        if let Some(text) = shown.note(latest) {
            note(text);
            name_row(Some(text.trim_start_matches("· ")));
        }
    }
    body.set_visible(!markup.is_empty());
    body.set_markup(&markup);
}

/// One toggle chip per emoji; clicking toggles the user's own reaction.
fn bind_reactions(window: &glib::WeakRef<WaddleWindow>, container: &gtk::Box, item: &TimelineItem) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    let reference = item.reference_id.clone().filter(|_| !item.retracted);
    container.set_visible(reference.is_some() && !item.reactions.is_empty());
    let Some(reference) = reference else {
        return;
    };
    for Reaction { emoji, count, own } in &item.reactions {
        let chip = gtk::ToggleButton::builder()
            .label(format!("{emoji} {count}"))
            .active(*own)
            .build();
        chip.add_css_class("reaction");
        let (owner, target, emoji) = (window.clone(), reference.clone(), emoji.clone());
        chip.connect_clicked(move |_| {
            if let Some(window) = owner.upgrade() {
                window.toggle_reaction(&target, &emoji);
            }
        });
        container.append(&chip);
    }
}

/// Largest image shown in a message, in pixels.
const IMAGE_MAX: (i32, i32) = (400, 300);

/// Images inline, other files as a button that saves them.
fn bind_attachments(
    window: &WaddleWindow,
    container: &gtk::Box,
    item: &TimelineItem,
    extras: Option<&crate::media_index::MessageMedia>,
) {
    // Build the new widgets before dropping the old ones: the pictures on
    // screen keep their textures alive, so rebinding finds them instead of
    // fetching them again.
    let mut inline = 0;
    let widgets: Vec<gtk::Widget> = item
        .attachments
        .iter()
        .map(|attachment| {
            if let Some(extras) = extras.filter(|extras| extras.sticker && is_image(attachment)) {
                let widget = image_widget(window, attachment, true);
                super::message_media::link_pack(&widget, window, item, extras);
                widget
            } else if is_inline_image(attachment) && inline < images::MAX_INLINE_PER_MESSAGE {
                inline += 1;
                image_widget(window, attachment, false)
            } else {
                file_widget(window, attachment)
            }
        })
        .collect();
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    container.set_visible(!widgets.is_empty());
    for widget in widgets {
        container.append(&widget);
    }
}

fn is_image(attachment: &Attachment) -> bool {
    attachment
        .media_type
        .as_deref()
        .is_some_and(|media_type| media_type.starts_with("image/"))
}

fn is_inline_image(attachment: &Attachment) -> bool {
    attachment.inline
        && is_image(attachment)
        && attachment
            .size
            .is_none_or(|size| size <= crate::attachments::MAX_UPLOAD_BYTES * 3)
}

/// Largest sticker shown in a message, in pixels.
const STICKER_MAX: (i32, i32) = (160, 160);

fn image_widget(window: &WaddleWindow, attachment: &Attachment, sticker: bool) -> gtk::Widget {
    match window.image(attachment) {
        ImageState::Ready(texture) => {
            let max = if sticker { STICKER_MAX } else { IMAGE_MAX };
            let (width, height) = images::fit(texture.width(), texture.height(), max);
            let picture = gtk::Picture::for_paintable(&texture);
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_size_request(width, height);
            picture.set_halign(gtk::Align::Start);
            // A sticker is drawn on the message, not on a card.
            if !sticker {
                picture.add_css_class("card");
            }
            picture.set_tooltip_text(attachment.name.as_deref());
            picture.upcast()
        }
        ImageState::Failed { .. } => file_widget(window, attachment),
        ImageState::Loading => {
            let spinner = adw::Spinner::builder()
                .width_request(IMAGE_MAX.0 / 2)
                .height_request(IMAGE_MAX.1 / 3)
                .halign(gtk::Align::Start)
                .build();
            spinner.upcast()
        }
    }
}

fn file_widget(window: &WaddleWindow, attachment: &Attachment) -> gtk::Widget {
    let name = attachments::safe_file_name(attachment.name.as_deref().unwrap_or("File"));
    let label = match attachment.size {
        Some(size) => format!("{name} · {}", crate::attachments::format_size(size)),
        None => name,
    };
    let button = gtk::Button::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name("document-save-symbolic")
                .label(label)
                .build(),
        )
        .tooltip_text("Save File")
        .halign(gtk::Align::Start)
        .build();
    let (owner, attachment) = (window.downgrade(), attachment.clone());
    button.connect_clicked(move |_| {
        if let Some(window) = owner.upgrade() {
            window.save_attachment(attachment.clone());
        }
    });
    button.upcast()
}

impl WaddleWindow {
    /// A shared image's state, starting its load on first ask (or a retry
    /// once a transient failure has waited long enough).
    fn image(&self, attachment: &Attachment) -> ImageState {
        let imp = self.imp();
        let key = attachments::cache_key(attachment);
        let now = Instant::now();
        if let Some(state) = imp.images.borrow_mut().lookup(&key, now) {
            return state;
        }
        let Some(session) = imp.session.borrow().clone() else {
            return ImageState::Failed { retry_at: None };
        };
        imp.images.borrow_mut().loading(key.clone());
        let (window, attachment, generation) =
            (self.clone(), attachment.clone(), imp.generation.get());
        glib::spawn_future_local(async move {
            let decoded = match session.fetch(attachment).await {
                Ok(bytes) => images::decode_off_main(bytes).await.map_err(|error| {
                    tracing::warn!(%error, "could not show an image");
                    false
                }),
                Err(error) => {
                    tracing::warn!(%error, "could not fetch an image");
                    Err(error.is_transient())
                }
            };
            let imp = window.imp();
            // Signed out (or into another account) meanwhile.
            if imp.generation.get() != generation {
                return;
            }
            match decoded {
                Ok(decoded) => imp
                    .images
                    .borrow_mut()
                    .ready(key.clone(), decoded.texture()),
                Err(transient) => {
                    imp.images
                        .borrow_mut()
                        .failed(key.clone(), transient, Instant::now())
                }
            }
            window.rebind_rows_with(&key);
        });
        ImageState::Loading
    }

    /// Bind again the rows showing this file, so they pick up its state.
    fn rebind_rows_with(&self, key: &str) {
        let Some(rows) = self.imp().rows.borrow().clone() else {
            return;
        };
        // An image landing at the bottom grows its row: stay at the end.
        let stick = self.near_newest();
        for position in 0..rows.n_items() {
            let Some(object) = rows.item(position).and_downcast::<glib::BoxedAnyObject>() else {
                continue;
            };
            let row = object.borrow::<Row>().clone();
            if row
                .item
                .attachments
                .iter()
                .any(|file| attachments::cache_key(file) == key)
            {
                rows.splice(position, 1, &[glib::BoxedAnyObject::new(row)]);
            }
        }
        if stick {
            self.scroll_to_end();
        }
    }

    /// Fetch, decrypt and save a file where the user chooses.
    fn save_attachment(&self, attachment: Attachment) {
        let Some(session) = self.imp().session.borrow().clone() else {
            return;
        };
        let dialog = gtk::FileDialog::builder()
            .title("Save File")
            // The sender chose this name: no folders, no control characters.
            .initial_name(attachments::safe_file_name(
                attachment.name.as_deref().unwrap_or("file"),
            ))
            .build();
        let window = self.clone();
        glib::spawn_future_local(async move {
            let Ok(destination) = dialog.save_future(Some(&window)).await else {
                return;
            };
            let bytes = match session.fetch(attachment).await {
                Ok(bytes) => bytes,
                Err(error) => return window.toast(&error.to_string()),
            };
            let written = destination
                .replace_contents_future(
                    bytes,
                    None,
                    false,
                    gio::FileCreateFlags::REPLACE_DESTINATION,
                )
                .await;
            if written.is_err() {
                window.toast("The file could not be saved.");
            }
        });
    }
}

fn format_time(ms: i64) -> String {
    glib::DateTime::from_unix_local(ms.div_euclid(1000))
        .and_then(|at| at.format("%H:%M"))
        .map(|text| text.to_string())
        .unwrap_or_default()
}

/// A message's time, with its day unless it is from today.
fn stamp(ms: i64) -> String {
    let time = format_time(ms);
    match format_day(ms).as_str() {
        "Today" | "" => time,
        day => format!("{day} {time}"),
    }
}

/// "Today", "Yesterday", the weekday this week, else the date.
fn format_day(ms: i64) -> String {
    let (Ok(at), Ok(now)) = (
        glib::DateTime::from_unix_local(ms.div_euclid(1000)),
        glib::DateTime::now_local(),
    ) else {
        return String::new();
    };
    let offset = utc_offset_ms();
    let local_day = |ms: i64| (ms + offset).div_euclid(24 * 60 * 60 * 1000);
    let format = match local_day(now.to_unix() * 1000) - local_day(ms) {
        0 => return "Today".to_string(),
        1 => return "Yesterday".to_string(),
        2..=6 => "%A",
        _ if at.year() == now.year() => "%A %-d %B",
        _ => "%-d %B %Y",
    };
    at.format(format)
        .map(|text| text.to_string())
        .unwrap_or_default()
}
