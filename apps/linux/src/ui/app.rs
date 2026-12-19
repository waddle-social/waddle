//! Root GPUI application state entity (`AppModel`) bridging `AppCoordinator`,
//! portal/D-Bus signals, LiveKit `MediaSession` events, and XMPP event streams.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{
    component::{message_scroller::MessageScrollerState, ThemeMode},
    App, AppContext, Context, Entity, Image, ListAlignment, Subscription, Task, Window,
};
use uuid::Uuid;
use waddle_client_session::{Attachment, Delivery, IncomingMessage, LocalEcho};
use waddle_xmpp_client_ffi::{
    WaddleAdhocAction, WaddleCallEventKind, WaddleClient, WaddleClientEvent, WaddleEncryptedFile,
    WaddleEncryptedFileHash, WaddleExtensionCommand, WaddleExtensionCommandFormField,
    WaddleFallbackRange, WaddleInboxMessageContent, WaddleInboxReadFilter, WaddleMentionDirectory,
    WaddleMentionTarget, WaddleMessageAudience, WaddleNotifyMode, WaddlePinAction, WaddlePinEntry,
    WaddleRemoteSpaceEvent, WaddleReplyTarget, WaddleSendMessageOutcome, WaddleSendOptions,
    WaddleSharedFile, WaddleStickerPack, WaddleStickerRef, WaddleThreadTarget, WaddleUploadSlot,
};

use crate::core::accounts::{AccountKey, AccountStatus, Standing};
use crate::core::http::{fetch_bytes_limited, validate_transfer_url};
use crate::core::keyring::CredentialStore;
use crate::core::reconnect::ReconnectAction;
use crate::core::runtime;
use crate::core::session::calls::MediaEvent;
use crate::core::session::media::{self, fetch_gif_proxy_origin, GifResult, MessageMediaMeta};
use crate::core::session::messaging::{
    adapt_archived_message, adapt_live_message, bare_jid_str, parse_composer_markup,
    parse_slash_command, parse_timestamp_ms, should_notify, submit_safe_form_fields, MarkupSpan,
    OutboxEntry, SlashAction, LOCAL_PAUSE_DELAY,
};
use crate::core::session::presence::{
    display_name_for_jid, EffectiveShow, PresenceMode, AUTO_AWAY_DELAY, AUTO_XA_DELAY,
};
use crate::core::session::{
    conversation_key, AppCoordinator, Conversation, ConversationKind, Flavor, Thread,
};
use crate::core::settings::Appearance;
use crate::platform::portals::{self, NotificationKind, PortalEvent};
use crate::platform::single_instance::ActivationSignal;
use crate::theme::init_polar_theme;
use crate::ui::auth_view::{AuthView, AuthViewEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceTab {
    Chat,
    Inbox,
    Feed,
    Calendar,
    People,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub sender: String,
    pub body: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AttachmentDecryptRequest {
    pub attachment: Attachment,
    pub filename: String,
}

#[derive(Debug, Clone)]
pub struct ReplyContext {
    pub id: String,
    pub sender: String,
    pub sender_jid: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct CommandModalState {
    pub service_jid: String,
    pub node: String,
    pub title: String,
    pub instructions: Option<String>,
    pub session_id: Option<String>,
    pub fields: Vec<WaddleExtensionCommandFormField>,
    pub values: HashMap<String, Vec<String>>,
    pub room_jid: Option<String>,
}

#[derive(Debug, Clone)]
pub enum MediaCacheEntry {
    Loading,
    Ready(Arc<Image>, u32, u32),
    Failed(String),
}

impl MediaCacheEntry {
    pub fn image(&self) -> Option<(Arc<Image>, u32, u32)> {
        match self {
            Self::Ready(img, w, h) => Some((img.clone(), *w, *h)),
            Self::Loading | Self::Failed(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum MediaFetchRequest {
    RemoteUrl(String),
    Attachment(Attachment),
    LocalFile(PathBuf),
}

impl MediaFetchRequest {
    pub fn key(&self) -> String {
        match self {
            Self::RemoteUrl(url) => url.clone(),
            Self::Attachment(att) => format!("att:{}", att.url),
            Self::LocalFile(path) => format!("file:{}", path.display()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaLightboxState {
    pub key: String,
    pub title: String,
    pub open_url: Option<String>,
}

const MAX_MEDIA_CACHE: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayModal {
    None,
    QuickSwitcher,
    Preferences,
    Shortcuts,
    Profile,
    PersonSheet(String),
    CreateRoom,
    RoomDetails(String),
    RemoteServers,
    Admin,
    Calls,
    GifPicker,
    StickerPicker,
    MediaLightbox(MediaLightboxState),
}

pub struct AppModel {
    pub coordinator: AppCoordinator,
    pub surface: SurfaceTab,
    pub sidebar_collapsed: bool,
    pub accounts_loaded: bool,
    pub auth_view: Option<Entity<AuthView>>,
    pub auth_sub: Option<Subscription>,
    pub modal: OverlayModal,
    pub pinned_panel_open: bool,
    pub search_active: bool,
    pub search_query: String,
    pub search_results: Vec<SearchHit>,
    pub active_thread: Option<Thread>,
    pub replying_to: Option<ReplyContext>,
    pub editing_message_id: Option<String>,
    pub pending_attachments: Vec<PathBuf>,
    pub command_modal: Option<CommandModalState>,
    pub gif_results: Vec<GifResult>,
    pub gif_loading: bool,
    pub decrypted_cache: HashMap<(AccountKey, String), Vec<u8>>,
    decrypted_order: VecDeque<(AccountKey, String)>,
    pub media_cache: HashMap<(AccountKey, String), MediaCacheEntry>,
    media_order: VecDeque<(AccountKey, String)>,
    pub last_system_theme: ThemeMode,
    pub status_banner: Option<String>,
    pub timeline_scroller: Entity<MessageScrollerState>,
    pub thread_scroller: Entity<MessageScrollerState>,
    portal_rx: async_channel::Receiver<PortalEvent>,
    activation_rx: Option<async_channel::Receiver<ActivationSignal>>,
    last_timeline_count: usize,
    last_thread_count: usize,
    last_local_typing_sent: Option<Instant>,
    _event_task: Option<Task<()>>,
}

impl AppModel {
    pub fn new(
        portal_rx: async_channel::Receiver<PortalEvent>,
        activation_rx: Option<async_channel::Receiver<ActivationSignal>>,
        start_background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let coordinator = AppCoordinator::new();
        let timeline_scroller =
            cx.new(|cx| MessageScrollerState::new(0, cx).with_alignment(ListAlignment::Bottom));
        let thread_scroller =
            cx.new(|cx| MessageScrollerState::new(0, cx).with_alignment(ListAlignment::Bottom));

        let mut model = Self {
            coordinator,
            surface: SurfaceTab::Chat,
            sidebar_collapsed: false,
            accounts_loaded: false,
            auth_view: None,
            auth_sub: None,
            modal: OverlayModal::None,
            pinned_panel_open: false,
            search_active: false,
            search_query: String::new(),
            search_results: Vec::new(),
            active_thread: None,
            replying_to: None,
            editing_message_id: None,
            pending_attachments: Vec::new(),
            command_modal: None,
            gif_results: Vec::new(),
            gif_loading: false,
            decrypted_cache: HashMap::new(),
            decrypted_order: VecDeque::new(),
            media_cache: HashMap::new(),
            media_order: VecDeque::new(),
            last_system_theme: ThemeMode::Dark,
            status_banner: None,
            timeline_scroller,
            thread_scroller,
            portal_rx,
            activation_rx,
            last_timeline_count: 0,
            last_thread_count: 0,
            last_local_typing_sent: None,
            _event_task: None,
        };

        model.apply_appearance(Some(window), cx);
        if start_background {
            model.start_keyring_load(window, cx);
            model.start_event_pump(window, cx);
        }
        model
    }

    pub fn start_keyring_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = async {
                let store = CredentialStore::open().await?;
                store.accounts().await
            }
            .await;
            let _ = tx.send(res).await;
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.accounts_loaded = true;
                    match result {
                        Ok(accounts) if !accounts.is_empty() => {
                            this.coordinator.load_accounts(accounts);
                            this.coordinator.connect_up_to_cap();
                        }
                        Ok(_) => {
                            this.open_auth_flow(None, false, window, cx);
                        }
                        Err(err) => {
                            this.status_banner = Some(format!(
                                "System keyring unavailable ({err}). Sign in to connect."
                            ));
                            this.open_auth_flow(None, false, window, cx);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_event_pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut tick_counter: u64 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(45))
                    .await;
                tick_counter = tick_counter.wrapping_add(1);
                let ok = this.update_in(cx, |this, window, cx| {
                    let changed = this.drain_all_events(tick_counter, window, cx);
                    if changed {
                        this.sync_scroller_counts(cx);
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        self._event_task = Some(task);
    }

    fn drain_all_events(
        &mut self,
        tick_counter: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;
        let win_active = window.is_window_active();
        if win_active != self.coordinator.window_focused {
            self.coordinator.on_window_focus_changed(win_active);
            changed = true;
        }

        // 1. Portal events (color scheme, network availability, notifications).
        while let Ok(ev) = self.portal_rx.try_recv() {
            changed = true;
            match ev {
                PortalEvent::ColorSchemeChanged(mode) => {
                    self.last_system_theme = mode;
                    if self.coordinator.settings.appearance == Appearance::System {
                        init_polar_theme(mode, Some(window), cx);
                    }
                }
                PortalEvent::NetworkAvailableChanged(avail) => {
                    self.coordinator.on_network_changed(avail);
                }
                PortalEvent::OpenConversation {
                    account_key,
                    conversation_key,
                    ..
                } => {
                    if let Some(key) = self.find_account_key(&account_key) {
                        self.select_account(&key, cx);
                        self.select_conversation(&conversation_key, Some(window), cx);
                    }
                    window.activate_window();
                }
                PortalEvent::MarkConversationRead {
                    account_key,
                    conversation_key,
                } => {
                    if let Some(key) = self.find_account_key(&account_key) {
                        self.mark_conversation_read_for(&key, &conversation_key);
                    }
                }
                PortalEvent::AnswerCall { account_key, sid } => {
                    if let Some(slot) = &self.coordinator.calls.engine.slot {
                        if slot.account_key.to_string() == account_key && slot.sid == sid {
                            let effects = self
                                .coordinator
                                .calls
                                .engine
                                .answer_incoming(&sid, Instant::now());
                            self.coordinator
                                .calls
                                .execute_effects(effects, &self.coordinator.accounts);
                            self.modal = OverlayModal::Calls;
                        }
                    }
                    window.activate_window();
                }
                PortalEvent::DeclineCall { account_key, sid } => {
                    if let Some(slot) = &self.coordinator.calls.engine.slot {
                        if slot.account_key.to_string() == account_key && slot.sid == sid {
                            let effects = self
                                .coordinator
                                .calls
                                .engine
                                .decline_incoming(&sid, Instant::now());
                            self.coordinator
                                .calls
                                .execute_effects(effects, &self.coordinator.accounts);
                        }
                    }
                }
                PortalEvent::ShowCall => {
                    self.modal = OverlayModal::Calls;
                    window.activate_window();
                }
            }
        }

        // 2. Single-instance D-Bus activation signal.
        if let Some(rx) = &self.activation_rx {
            while let Ok(ActivationSignal::RaiseWindow) = rx.try_recv() {
                window.activate_window();
                changed = true;
            }
        }

        // 3. LiveKit MediaEvents.
        let mut media_events = Vec::new();
        if let Some(rx) = &self.coordinator.calls.media_rx {
            while let Ok(ev) = rx.try_recv() {
                media_events.push(ev);
            }
        }
        for ev in media_events {
            changed = true;
            self.coordinator
                .calls
                .engine
                .on_media_event(&ev, Instant::now());
            match ev {
                MediaEvent::Devices {
                    inputs, outputs, ..
                } => {
                    self.coordinator.calls.inputs = inputs;
                    self.coordinator.calls.outputs = outputs;
                }
                MediaEvent::Lost { .. } | MediaEvent::Failed { .. } => {
                    self.coordinator.calls.media = None;
                }
                MediaEvent::Connected { .. }
                | MediaEvent::Reconnecting { .. }
                | MediaEvent::Reconnected { .. } => {}
            }
        }

        // 4. Live XMPP events across all running accounts.
        let keys: Vec<AccountKey> = self.coordinator.accounts.keys().cloned().collect();
        for key in keys {
            let mut batch = Vec::new();
            if let Some(acc) = self.coordinator.accounts.get(&key) {
                if let Some(sess) = &acc.session {
                    while let Ok(sig) = sess.rx.try_recv() {
                        batch.push((sess.connect_epoch, sig));
                    }
                }
            }
            for (epoch, sig) in batch {
                changed = true;
                self.handle_session_signal(&key, epoch, sig, cx);
            }
        }

        // 5. Periodic 1s ticks (every ~22 frames): call timeouts, auto-away, typing pause.
        if tick_counter.is_multiple_of(22) {
            let now = Instant::now();
            let call_effects = self.coordinator.calls.engine.tick_timeout(now);
            if !call_effects.is_empty() {
                changed = true;
                self.coordinator
                    .calls
                    .execute_effects(call_effects, &self.coordinator.accounts);
            }
            self.tick_presence_and_typing(now);
        }

        changed
    }

    fn tick_presence_and_typing(&mut self, now: Instant) {
        if let Some(last) = self.last_local_typing_sent {
            if now.duration_since(last) >= LOCAL_PAUSE_DELAY {
                self.last_local_typing_sent = None;
                self.send_local_chat_state(false);
            }
        }
        if let Some(acc) = self.coordinator.active_mut() {
            if let Some(sess) = &acc.session {
                let target = if acc.presence.mode == PresenceMode::Automatic {
                    let idle = now.saturating_duration_since(acc.presence.last_input);
                    match acc.presence.effective_own_show(now) {
                        EffectiveShow::Xa if idle >= AUTO_XA_DELAY => {
                            Some(("xa", Some(chrono::Utc::now().to_rfc3339())))
                        }
                        EffectiveShow::Away if idle >= AUTO_AWAY_DELAY => {
                            Some(("away", Some(chrono::Utc::now().to_rfc3339())))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((show, idle_since)) = target {
                    let client = Arc::clone(&sess.client);
                    let status = acc.presence.status_message.clone();
                    let show_str = show.to_owned();
                    runtime::spawn(async move {
                        client
                            .send_presence(status, Some(show_str), idle_since)
                            .await;
                    });
                }
            }
        }
    }

    fn handle_session_signal(
        &mut self,
        key: &AccountKey,
        epoch: u64,
        signal: crate::core::session::SessionSignal,
        cx: &mut Context<Self>,
    ) {
        let Some(acc) = self.coordinator.accounts.get(key) else {
            return;
        };
        if acc.connect_epoch != epoch {
            return;
        }
        match signal {
            crate::core::session::SessionSignal::Client(ev) => {
                self.handle_client_event(key, *ev, cx);
            }
            crate::core::session::SessionSignal::RemoteSpace(ev) => {
                self.handle_remote_space_event(key, ev);
            }
        }
    }

    fn handle_remote_space_event(&mut self, key: &AccountKey, ev: WaddleRemoteSpaceEvent) {
        let Some(acc) = self.coordinator.accounts.get_mut(key) else {
            return;
        };
        match ev {
            WaddleRemoteSpaceEvent::RoomAdded {
                space,
                room,
                name,
                joined,
            } => {
                let room_jid = room.to_string();
                if !acc.conversations.iter().any(|c| c.jid == room_jid) {
                    acc.conversations.push(Conversation {
                        jid: room_jid.clone(),
                        name: name.unwrap_or_else(|| display_name_for_jid(&room_jid)),
                        kind: ConversationKind::Room,
                        is_group_dm: false,
                        autojoin: joined,
                        flavor: Flavor::Plain,
                        members_only: Some(false),
                        thread: None,
                        unread: 0,
                        mention_unread: 0,
                        space_id: Some(space.node),
                        space_name: None,
                        server_domain: Some(space.service.to_string()),
                    });
                }
            }
            WaddleRemoteSpaceEvent::RoomRemoved { room, .. } => {
                let room_jid = room.to_string();
                acc.conversations.retain(|c| c.jid != room_jid);
            }
            WaddleRemoteSpaceEvent::RoomRenamed { room, name, .. } => {
                let room_jid = room.to_string();
                if let Some(conv) = acc.conversations.iter_mut().find(|c| c.jid == room_jid) {
                    if let Some(new_name) = name {
                        conv.name = new_name;
                    }
                }
            }
        }
    }

    fn handle_client_event(
        &mut self,
        key: &AccountKey,
        ev: WaddleClientEvent,
        cx: &mut Context<Self>,
    ) {
        match ev {
            WaddleClientEvent::Connected => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.reconnect.on_connected();
                    acc.last_error = None;
                }
                self.bootstrap_connected_account(key, cx);
            }
            WaddleClientEvent::Disconnected => {
                let timer_info = if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    match acc.reconnect.on_disconnected(acc.connect_epoch) {
                        ReconnectAction::ScheduleTimer { delay, .. } => {
                            Some((delay, acc.connect_epoch))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some((delay, expected_epoch)) = timer_info {
                    let key_c = key.clone();
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = this.update(cx, |this, cx| {
                            if let Some(acc) = this.coordinator.accounts.get_mut(&key_c) {
                                if acc.standing == Standing::Running
                                    && acc.connect_epoch == expected_epoch
                                {
                                    acc.start_session();
                                    cx.notify();
                                }
                            }
                        });
                    })
                    .detach();
                }
            }
            WaddleClientEvent::AuthenticationFailed { .. } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.mark_needs_sign_in();
                    acc.last_error = Some("Session expired or unauthorized.".into());
                }
            }
            WaddleClientEvent::Error { description } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.last_error = Some(description);
                }
            }
            WaddleClientEvent::Message { message } => {
                self.on_live_message(key, &message, cx);
            }
            WaddleClientEvent::MamResult { .. } => {}
            WaddleClientEvent::Presence { presence } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    let own_bare = acc.own_bare_jid().to_string();
                    acc.presence.observe_presence(&presence, &own_bare);
                    let is_self_muc = presence.muc_status_codes.contains(&110)
                        || presence
                            .muc_jid
                            .as_deref()
                            .is_some_and(|j| bare_jid_str(j).eq_ignore_ascii_case(&own_bare));
                    if is_self_muc {
                        if let (Some(room), Some(aff)) = (
                            presence.from.as_deref().map(bare_jid_str),
                            presence.muc_affiliation,
                        ) {
                            acc.room_affiliations.insert(room.to_owned(), aff);
                        }
                    }
                }
            }
            WaddleClientEvent::DeliveryAcked { stanza_id } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    if acc.outbox.acknowledge(&stanza_id) {
                        acc.outbox.save_for(key);
                    }
                    for tl in acc.timelines.values_mut() {
                        let _ = tl.set_delivery(&stanza_id, Delivery::Sent);
                    }
                }
            }
            WaddleClientEvent::DeliveryFailed { stanza_id } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.outbox.mark_ephemeral_failed(stanza_id.clone());
                    for tl in acc.timelines.values_mut() {
                        let _ = tl.set_delivery(&stanza_id, Delivery::Failed);
                    }
                }
            }
            WaddleClientEvent::MessageRejected {
                stanza_id, reason, ..
            } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    let sid = stanza_id.as_str().to_owned();
                    acc.outbox.mark_ephemeral_failed(sid.clone());
                    for tl in acc.timelines.values_mut() {
                        let _ = tl.reject_send(&sid);
                    }
                    if let Some(r) = reason {
                        acc.last_error = Some(format!("Message rejected: {r}"));
                    }
                }
            }
            WaddleClientEvent::InboxPush { entry } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.inbox.apply_push(entry);
                }
            }
            WaddleClientEvent::Call { event } => {
                let is_trusted = self.coordinator.accounts.get(key).is_some_and(|acc| {
                    let sender_bare = bare_jid_str(&event.from);
                    acc.roster
                        .iter()
                        .any(|r| r.jid.eq_ignore_ascii_case(sender_bare) && r.receives_our_presence)
                });
                if !is_trusted && matches!(event.kind, WaddleCallEventKind::Propose { .. }) {
                    return;
                }
                let effects =
                    self.coordinator
                        .calls
                        .engine
                        .on_xmpp_event(key, &event, Instant::now());
                self.coordinator
                    .calls
                    .execute_effects(effects, &self.coordinator.accounts);
            }
            WaddleClientEvent::AvatarChanged { jid, .. } => {
                if let Some(client) = self
                    .coordinator
                    .accounts
                    .get(key)
                    .and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client))
                {
                    let bare = jid.to_bare().to_string();
                    runtime::spawn(async move {
                        let _ = client.request_avatar(bare, Vec::new()).await;
                    });
                }
            }
            WaddleClientEvent::ActivityChanged { jid, activity } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    let bare = jid.to_string();
                    if bare.eq_ignore_ascii_case(acc.own_bare_jid().as_str()) {
                        acc.presence.own_activity = activity;
                    }
                }
            }
            WaddleClientEvent::StatusPreferenceChanged { preference } => {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.presence.mode = preference.into();
                }
            }
            WaddleClientEvent::BlockListChanged { .. }
            | WaddleClientEvent::MucInvitation { .. } => {}
        }
    }

    fn on_live_message(
        &mut self,
        key: &AccountKey,
        msg: &waddle_xmpp_client_ffi::WaddleMessage,
        cx: &mut Context<Self>,
    ) {
        let Some(acc) = self.coordinator.accounts.get_mut(key) else {
            return;
        };
        let own_bare = acc.own_bare_jid().to_string();
        let own_nick = acc.own_nick();
        let from_raw = msg.from.as_deref().unwrap_or("");
        let is_muc_msg = msg.is_muc || msg.muc_user;
        let conv_jid = if is_muc_msg {
            bare_jid_str(from_raw).to_owned()
        } else {
            let from_bare = bare_jid_str(from_raw);
            if from_bare.eq_ignore_ascii_case(&own_bare) {
                msg.to
                    .as_deref()
                    .map(bare_jid_str)
                    .unwrap_or(&own_bare)
                    .to_owned()
            } else {
                from_bare.to_owned()
            }
        };

        let conv_key = conversation_key(
            &conv_jid,
            msg.thread
                .as_ref()
                .map(|id| Thread {
                    id: id.clone(),
                    parent_id: msg.parent_thread_id.clone(),
                    title: msg.forum_title.clone(),
                })
                .as_ref(),
        );

        // Ensure conversation exists in sidebar list.
        if !acc.conversations.iter().any(|c| c.key() == conv_jid) {
            acc.conversations.push(Conversation {
                jid: conv_jid.clone(),
                name: display_name_for_jid(&conv_jid),
                kind: if is_muc_msg {
                    ConversationKind::Room
                } else {
                    ConversationKind::Direct
                },
                is_group_dm: false,
                autojoin: false,
                flavor: Flavor::Plain,
                members_only: None,
                thread: None,
                unread: 0,
                mention_unread: 0,
                space_id: None,
                space_name: None,
                server_domain: conv_jid.split('@').nth(1).map(str::to_owned),
            });
        }

        // Handle typing indicators (XEP-0085).
        if let Some(cs) = msg.chat_state {
            let sender_label = if is_muc_msg {
                from_raw
                    .split_once('/')
                    .map(|(_, r)| r.to_owned())
                    .unwrap_or_else(|| conv_jid.clone())
            } else {
                display_name_for_jid(&conv_jid)
            };
            match cs {
                waddle_xmpp_client_ffi::WaddleChatState::Composing => {
                    acc.typing
                        .on_peer_composing(&conv_key, &sender_label, Instant::now());
                }
                _ => acc.typing.clear_peer(&conv_key, &sender_label),
            }
        }

        let adapted = adapt_live_message(msg, &conv_jid, is_muc_msg, &own_bare, Some(&own_nick));
        index_incoming_meta(
            acc,
            &conv_key,
            &[
                adapted.reference_id.as_deref(),
                adapted.stanza_id.as_deref(),
                msg.origin_id.as_deref(),
                msg.id.as_deref(),
                msg.replaces_id.as_deref(),
            ],
            &msg.markup_spans,
            &msg.link_previews,
        );

        // Apply `urn:waddle:pin:0` pin/unpin events from the bare room JID only.
        if is_muc_msg && from_raw.eq_ignore_ascii_case(&conv_jid) {
            if let Some(pin) = &msg.pin_event {
                let entries = acc.pins.by_room.entry(conv_jid.clone()).or_default();
                match pin.action {
                    WaddlePinAction::Pinned => {
                        if let Some(preview) = &pin.preview {
                            if !entries
                                .iter()
                                .any(|e| e.target_stanza_id == pin.target_stanza_id)
                            {
                                entries.push(WaddlePinEntry {
                                    target_stanza_id: pin.target_stanza_id.clone(),
                                    pinner_jid: pin.by.clone(),
                                    pinned_at: preview.message_timestamp.clone(),
                                    preview: preview.clone(),
                                });
                            }
                        }
                    }
                    WaddlePinAction::Unpinned => {
                        entries.retain(|e| e.target_stanza_id != pin.target_stanza_id);
                    }
                }
            }
        }

        // XEP-0045 §10.2.1 status code 104: room config changed -> re-check pin permission.
        if is_muc_msg && msg.muc_status_codes.contains(&104) {
            if let Some(sess) = &acc.session {
                let client = Arc::clone(&sess.client);
                let room_c = conv_jid.clone();
                let key_c = key.clone();
                let (tx, rx) = async_channel::bounded(1);
                runtime::spawn(async move {
                    let res = client.room_pin_permission(room_c.clone()).await;
                    let _ = tx.send((room_c, res)).await;
                });
                cx.spawn(async move |this, cx| {
                    if let Ok((room_c, Ok(perm))) = rx.recv().await {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(acc) = this.coordinator.accounts.get_mut(&key_c) {
                                if let Some(p) = perm {
                                    acc.pins.policy_by_room.insert(room_c, p);
                                } else {
                                    acc.pins.policy_by_room.remove(&room_c);
                                }
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
            }
        }

        // XEP-0490 cross-device read cursor sync.
        if let Some(mds_entries) = &msg.mds_displayed {
            for entry in mds_entries {
                if let Some(conv) = acc
                    .conversations
                    .iter_mut()
                    .find(|c| c.jid.eq_ignore_ascii_case(&entry.chat_id))
                {
                    conv.unread = 0;
                    conv.mention_unread = 0;
                }
                acc.inbox.mark_read_local(&entry.chat_id, None);
            }
        }

        if let Some(origin) = &msg.origin_id {
            if acc.outbox.acknowledge(origin) {
                acc.outbox.save_for(key);
            }
        }

        let is_own = adapted.own;
        let mentioned = adapted.body.as_deref().is_some_and(|b| {
            b.contains(&format!("@{own_nick}")) || b.contains("@everyone") || b.contains("@here")
        });

        let tl = acc.timeline_for_mut(&conv_key, &conv_jid, is_muc_msg);
        let _ = tl.apply_live(adapted);

        // Update unread & desktop notification rules.
        let is_active_account = self.coordinator.active_account.as_ref() == Some(key);
        let viewing_this = is_active_account
            && self.coordinator.window_focused
            && self.surface == SurfaceTab::Chat
            && acc.active_conversation.as_deref() == Some(conv_key.as_str());

        if !is_own && msg.body.as_deref().is_some_and(|b| !b.is_empty()) {
            if !viewing_this {
                if let Some(conv) = acc.conversations.iter_mut().find(|c| c.key() == conv_jid) {
                    conv.unread = conv.unread.saturating_add(1);
                    if mentioned {
                        conv.mention_unread = conv.mention_unread.saturating_add(1);
                    }
                }
            }
            let conv_info = acc.conversations.iter().find(|c| c.key() == conv_jid);
            let members_only = conv_info.and_then(|c| c.members_only);
            let explicit_mode = acc.notify_modes.get(&conv_jid).copied();
            if should_notify(
                &self.coordinator.settings,
                is_muc_msg,
                members_only,
                explicit_mode,
                mentioned,
                viewing_this,
            ) {
                let title = conv_info
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| display_name_for_jid(&conv_jid));
                let body = msg.body.clone().unwrap_or_default();
                let notif_id = format!("msg-{key}-{conv_key}");
                acc.active_notification_ids
                    .insert(conv_key.clone(), notif_id.clone());
                let kind = NotificationKind::Message {
                    account_key: key.to_string(),
                    conversation_key: conv_key.clone(),
                    title,
                    body,
                };
                runtime::spawn(async move {
                    portals::post_notification(&notif_id, &kind).await;
                });
            }
        }
    }

    fn bootstrap_connected_account(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.accounts.get(key) else {
            return;
        };
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let api_http = self.coordinator.api_http.clone();
        let server_url = acc.stored.server.clone();
        let session_token = acc.stored.session.session_id.expose().to_owned();
        let own_nick = acc.own_nick();
        let outbox_entries = acc.outbox.entries().to_vec();
        let key_c = key.clone();

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let gif_origin = fetch_gif_proxy_origin(&api_http, &server_url, &session_token).await;
            let topo = client.discover_topology().await;
            let services = client.account_services().await.ok();
            let bookmarks = client.fetch_user_bookmarks().await.ok().unwrap_or_default();
            let dm_bookmarks = client.fetch_dm_bookmarks().await.ok().unwrap_or_default();
            let roster = client
                .fetch_roster_contacts()
                .await
                .ok()
                .unwrap_or_default();
            let inbox = client
                .fetch_inbox(WaddleInboxReadFilter::All, WaddleInboxMessageContent::Omit)
                .await
                .ok();
            let stickers = client
                .fetch_sticker_packs(None)
                .await
                .ok()
                .unwrap_or_default();
            let ext_cmds = client
                .discover_extension_commands()
                .await
                .ok()
                .unwrap_or_default();

            for ch in &topo.channels {
                if ch.autojoin && !ch.has_left {
                    client
                        .join_room(ch.room_jid.clone(), own_nick.clone(), None)
                        .await;
                }
            }
            let channel_jids: HashSet<&str> =
                topo.channels.iter().map(|c| c.room_jid.as_str()).collect();
            for bm in &bookmarks {
                if bm.autojoin && !channel_jids.contains(bm.jid.as_str()) {
                    client
                        .join_room(bm.jid.clone(), own_nick.clone(), None)
                        .await;
                }
            }
            let mds_catchup = client.fetch_mds_displayed().await.ok().unwrap_or_default();
            for entry in &outbox_entries {
                let opts = outbox_entry_send_options(entry);
                if entry.is_muc {
                    let _ = client
                        .send_groupchat_message(
                            entry.conversation_jid.clone(),
                            entry.body.clone(),
                            Some(opts),
                        )
                        .await;
                } else {
                    let _ = client
                        .send_chat_message(
                            entry.conversation_jid.clone(),
                            entry.body.clone(),
                            Some(opts),
                        )
                        .await;
                }
            }
            client.send_presence(None, None, None).await;

            let _ = tx
                .send((
                    gif_origin,
                    topo,
                    services,
                    bookmarks,
                    dm_bookmarks,
                    roster,
                    inbox,
                    stickers,
                    ext_cmds,
                    mds_catchup,
                ))
                .await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok((
                gif_origin,
                topo,
                services,
                bookmarks,
                dm_bookmarks,
                roster,
                inbox,
                stickers,
                ext_cmds,
                mds_catchup,
            )) = rx.recv().await
            {
                let _ = this.update(cx, |this, cx| {
                    let Some(acc) = this.coordinator.accounts.get_mut(&key_c) else {
                        return;
                    };
                    acc.gif_proxy_origin = gif_origin;
                    acc.services = services;
                    acc.roster = roster;
                    acc.sticker_packs = stickers;
                    acc.extension_commands = ext_cmds;

                    let mut space_names: HashMap<String, String> = HashMap::new();
                    for sp in topo.spaces {
                        space_names.insert(sp.id, sp.name);
                    }
                    let mut convs = Vec::new();
                    let mut seen_jids = HashSet::new();
                    for ch in topo.channels {
                        seen_jids.insert(ch.room_jid.clone());
                        if let Some(perm) = ch.pin_permission {
                            acc.pins.policy_by_room.insert(ch.room_jid.clone(), perm);
                        }
                        let space_name = space_names.get(&ch.space_id).cloned();
                        let flavor = if ch.channel_type.eq_ignore_ascii_case("forum") {
                            Flavor::Forum
                        } else {
                            Flavor::Plain
                        };
                        convs.push(Conversation {
                            jid: ch.room_jid.clone(),
                            name: ch.name,
                            kind: if ch.is_group_dm {
                                ConversationKind::Direct
                            } else {
                                ConversationKind::Room
                            },
                            is_group_dm: ch.is_group_dm,
                            autojoin: ch.autojoin && !ch.has_left,
                            flavor,
                            members_only: ch.members_only,
                            thread: None,
                            unread: 0,
                            mention_unread: 0,
                            space_id: Some(ch.space_id),
                            space_name,
                            server_domain: ch.room_jid.split('@').nth(1).map(str::to_owned),
                        });
                    }
                    for bm in bookmarks {
                        if let Some(mode) = bm.notify_mode {
                            acc.notify_modes.insert(bm.jid.clone(), mode);
                        }
                        if bm.autojoin && seen_jids.insert(bm.jid.clone()) {
                            convs.push(Conversation {
                                jid: bm.jid.clone(),
                                name: bm.name.unwrap_or_else(|| display_name_for_jid(&bm.jid)),
                                kind: ConversationKind::Room,
                                is_group_dm: false,
                                autojoin: true,
                                flavor: Flavor::Plain,
                                members_only: None,
                                thread: None,
                                unread: 0,
                                mention_unread: 0,
                                space_id: None,
                                space_name: None,
                                server_domain: bm.jid.split('@').nth(1).map(str::to_owned),
                            });
                        }
                    }
                    for dm in dm_bookmarks {
                        if let Some(mode) = dm.notify_mode {
                            acc.notify_modes.insert(dm.jid.clone(), mode);
                        }
                        if seen_jids.insert(dm.jid.clone()) {
                            convs.push(Conversation {
                                jid: dm.jid.clone(),
                                name: display_name_for_jid(&dm.jid),
                                kind: ConversationKind::Direct,
                                is_group_dm: false,
                                autojoin: false,
                                flavor: Flavor::Plain,
                                members_only: None,
                                thread: None,
                                unread: 0,
                                mention_unread: 0,
                                space_id: None,
                                space_name: None,
                                server_domain: dm.jid.split('@').nth(1).map(str::to_owned),
                            });
                        }
                    }
                    acc.conversations = convs;
                    if let Some(inbox_resp) = inbox {
                        acc.inbox.total_unread = inbox_resp.all_unread;
                        acc.inbox.entries = inbox_resp.conversations;
                        acc.inbox.loaded = true;
                        acc.inbox.sort_and_recompute();
                    }
                    for entry in mds_catchup {
                        if let Some(conv) = acc
                            .conversations
                            .iter_mut()
                            .find(|c| c.jid.eq_ignore_ascii_case(&entry.chat_id))
                        {
                            conv.unread = 0;
                            conv.mention_unread = 0;
                        }
                        acc.inbox.mark_read_local(&entry.chat_id, None);
                    }
                    if acc.active_conversation.is_none() {
                        if let Some(first_key) = acc.conversations.first().map(Conversation::key) {
                            acc.active_conversation = Some(first_key);
                        }
                    }
                    this.fetch_active_history_if_needed(&key_c, cx);
                    this.sync_scroller_counts(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn fetch_active_history_if_needed(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.accounts.get_mut(key) else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        if acc.loading_history.contains(&conv_key) {
            return;
        }
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        let needs = acc
            .timelines
            .get(&conv_key)
            .is_none_or(|t| t.items().is_empty() && !t.history_complete());
        if !needs {
            return;
        }
        let Some(sess) = &acc.session else {
            return;
        };
        acc.loading_history.insert(conv_key.clone());
        let client = Arc::clone(&sess.client);
        let key_c = key.clone();
        let own_bare = acc.own_bare_jid().to_string();
        let own_nick = acc.own_nick();
        let (tx, rx) = async_channel::bounded(1);
        let conv_jid = conv.jid.clone();
        let is_muc = conv.is_muc();
        let thread_id = conv.thread.as_ref().map(|t| t.id.clone());

        runtime::spawn(async move {
            let page = if let Some(tid) = thread_id {
                client
                    .fetch_room_thread_history(conv_jid.clone(), tid, 50, None)
                    .await
                    .ok()
            } else if is_muc {
                Some(client.fetch_room_history(conv_jid.clone(), 50, None).await)
            } else {
                Some(client.fetch_dm_history(conv_jid.clone(), 50, None).await)
            };
            let pins = if is_muc {
                client.fetch_room_pins(conv_jid).await.ok()
            } else {
                None
            };
            let _ = tx.send((page, pins)).await;
        });

        cx.spawn(async move |this, cx| {
            let received = rx.recv().await.ok();
            let _ = this.update(cx, |this, cx| {
                let Some(acc) = this.coordinator.accounts.get_mut(&key_c) else {
                    return;
                };
                acc.loading_history.remove(&conv_key);
                if let Some((page_opt, pins_opt)) = received {
                    if let Some(pins) = pins_opt {
                        acc.pins.by_room.insert(conv.jid.clone(), pins);
                    }
                    if let Some(page) = page_opt {
                        let adapted: Vec<IncomingMessage> = page
                            .messages
                            .iter()
                            .map(|m| {
                                adapt_archived_message(
                                    m,
                                    &conv.jid,
                                    is_muc,
                                    &own_bare,
                                    Some(&own_nick),
                                )
                            })
                            .collect();
                        for (msg, raw) in adapted.iter().zip(page.messages.iter()) {
                            index_incoming_meta(
                                acc,
                                &conv_key,
                                &[
                                    msg.reference_id.as_deref(),
                                    msg.stanza_id.as_deref(),
                                    raw.origin_id.as_deref(),
                                    raw.id.as_deref(),
                                    raw.replaces_id.as_deref(),
                                ],
                                &raw.markup_spans,
                                &raw.link_previews,
                            );
                        }
                        acc.apply_history_page(
                            &conv_key,
                            &conv.jid,
                            is_muc,
                            adapted,
                            page.first_id,
                            page.is_complete,
                        );
                    }
                }
                this.sync_scroller_counts(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_auth_flow(
        &mut self,
        prefill: Option<&str>,
        allow_cancel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let http = self.coordinator.api_http.clone();
        let auth_view = cx.new(|cx| AuthView::new(http, prefill, allow_cancel, window, cx));
        let handle = auth_view.read(cx).domain_focus_handle(cx);
        handle.focus(window, cx);
        let sub = cx.subscribe_in(
            &auth_view,
            window,
            |this, _, ev: &AuthViewEvent, window, cx| {
                match ev {
                    AuthViewEvent::Completed { account } => {
                        this.auth_view = None;
                        this.auth_sub = None;
                        this.status_banner = None;
                        this.coordinator.add_or_replace_account((**account).clone());
                        window.activate_window();
                    }
                    AuthViewEvent::Cancelled => {
                        this.auth_view = None;
                        this.auth_sub = None;
                    }
                }
                cx.notify();
            },
        );
        self.auth_view = Some(auth_view);
        self.auth_sub = Some(sub);
        cx.notify();
    }

    pub fn select_account(&mut self, key: &AccountKey, cx: &mut Context<Self>) {
        self.coordinator.select_account(key);
        self.active_thread = None;
        self.replying_to = None;
        self.editing_message_id = None;
        self.search_active = false;
        self.pinned_panel_open = false;
        self.sync_scroller_counts(cx);
        cx.notify();
    }

    pub fn select_account_by_index(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(key) = self.coordinator.registry.order.get(idx).cloned() {
            self.select_account(&key, cx);
        }
    }

    pub fn select_conversation(
        &mut self,
        conv_key: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let _ = window;
        let Some(active_key) = self.coordinator.active_account.clone() else {
            return;
        };
        if let Some(acc) = self.coordinator.accounts.get_mut(&active_key) {
            acc.active_conversation = Some(conv_key.to_owned());
        }
        self.mark_conversation_read_for(&active_key, conv_key);
        self.surface = SurfaceTab::Chat;
        self.active_thread = None;
        self.replying_to = None;
        self.editing_message_id = None;
        self.search_active = false;
        self.fetch_active_history_if_needed(&active_key, cx);
        self.sync_scroller_counts(cx);
        cx.notify();
    }

    pub fn send_composer_text(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() && self.pending_attachments.is_empty() {
            return;
        }
        let Some(active_key) = self.coordinator.active_account.clone() else {
            return;
        };
        let Some(acc) = self.coordinator.accounts.get_mut(&active_key) else {
            return;
        };
        acc.presence.record_input(Instant::now());

        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        let is_muc = conv.is_muc();

        // 1. Editing existing message (XEP-0308).
        if let Some(target_id) = self.editing_message_id.take() {
            let (plain, spans) = parse_composer_markup(&trimmed);
            let local_spans: Vec<MarkupSpan> = spans.iter().map(MarkupSpan::from).collect();
            let linked_ref_id = acc.timelines.get(&conv_key).and_then(|tl| {
                tl.items()
                    .iter()
                    .find(|it| {
                        it.correction_id.as_deref() == Some(target_id.as_str())
                            || it.reference_id.as_deref() == Some(target_id.as_str())
                    })
                    .and_then(|it| it.reference_id.clone())
            });
            acc.markup_index
                .insert(&conv_key, &target_id, local_spans.clone());
            if let Some(rid) = linked_ref_id.as_deref() {
                acc.markup_index.insert(&conv_key, rid, local_spans);
            }
            if !is_muc {
                let own_nick = acc.own_nick();
                let own_bare = acc.own_bare_jid().to_string();
                let tl = acc.timeline_for_mut(&conv_key, &conv.jid, is_muc);
                let _ = tl.apply_live(IncomingMessage {
                    stanza_id: None,
                    origin_id: None,
                    message_id: Some(Uuid::new_v4().to_string()),
                    reference_id: None,
                    sender: own_nick,
                    author_id: Some(own_bare),
                    own: true,
                    body: Some(plain.clone()),
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    replaces_id: Some(target_id.clone()),
                    retracts_id: None,
                    moderates_id: None,
                    tombstone: false,
                    reply_to: None,
                    reaction: None,
                    score_target: None,
                    safety_scores: None,
                    attachments: Vec::new(),
                });
            }
            let opts = WaddleSendOptions {
                markup_spans: spans,
                ..Default::default()
            };
            let audience = if is_muc {
                WaddleMessageAudience::Muc
            } else {
                WaddleMessageAudience::Direct
            };
            if let Some(sess) = &acc.session {
                let client = Arc::clone(&sess.client);
                let peer_jid = conv.jid.clone();
                runtime::spawn(async move {
                    let _ = client
                        .send_correction(peer_jid, target_id, plain, audience, Some(opts))
                        .await;
                });
            }
            cx.notify();
            return;
        }

        // 2. Slash command dispatch.
        let commands = acc.extension_commands.clone();
        if let Some(action) = parse_slash_command(&trimmed, is_muc, &commands) {
            match action {
                SlashAction::Me(act) => {
                    self.dispatch_plain_message(&active_key, &conv, format!("/me {act}"), cx);
                }
                SlashAction::Shrug(text) => {
                    self.dispatch_plain_message(&active_key, &conv, text, cx);
                }
                SlashAction::Active(msg) => {
                    self.set_own_presence_mode(&active_key, PresenceMode::Online, msg);
                }
                SlashAction::Away(msg) => {
                    self.set_own_presence_mode(&active_key, PresenceMode::Away, msg);
                }
                SlashAction::Dnd(msg) => {
                    self.set_own_presence_mode(&active_key, PresenceMode::Dnd, msg);
                }
                SlashAction::Extension { command, .. } => {
                    self.invoke_extension_command(
                        &active_key,
                        command,
                        is_muc.then_some(conv.jid),
                        cx,
                    );
                }
            }
            return;
        }

        self.dispatch_plain_message(&active_key, &conv, trimmed, cx);
    }

    fn set_own_presence_mode(
        &mut self,
        key: &AccountKey,
        mode: PresenceMode,
        status: Option<String>,
    ) {
        let Some(acc) = self.coordinator.accounts.get_mut(key) else {
            return;
        };
        acc.presence.mode = mode;
        acc.presence.status_message = status.clone();
        if let Some(sess) = &acc.session {
            let client = Arc::clone(&sess.client);
            let show = match mode {
                PresenceMode::Automatic | PresenceMode::Online => None,
                PresenceMode::Away => Some("away".to_owned()),
                PresenceMode::Dnd => Some("dnd".to_owned()),
            };
            let pref: waddle_xmpp_client_ffi::WaddleStatusPreference = mode.into();
            runtime::spawn(async move {
                let _ = client.publish_status_preference(pref).await;
                client.send_presence(status, show, None).await;
            });
        }
    }

    fn invoke_extension_command(
        &mut self,
        key: &AccountKey,
        cmd: WaddleExtensionCommand,
        room_jid: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self
            .coordinator
            .accounts
            .get(key)
            .and_then(|a| a.session.as_ref())
            .map(|s| Arc::clone(&s.client))
        else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        let service_jid = cmd.service_jid.clone();
        let node = cmd.node.clone();
        let title = cmd.name.clone();
        let room_c = room_jid.clone();
        runtime::spawn(async move {
            let res = client
                .invoke_extension_command(service_jid, node, room_c)
                .await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(res)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(form) = res.form {
                        let values = form
                            .fields
                            .iter()
                            .map(|f| (f.var.clone(), f.values.clone()))
                            .collect();
                        this.command_modal = Some(CommandModalState {
                            service_jid: cmd.service_jid,
                            node: cmd.node,
                            title: form.title.unwrap_or(title),
                            instructions: form.instructions,
                            session_id: res.session_id,
                            fields: form.fields,
                            values,
                            room_jid,
                        });
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn submit_command_modal(&mut self, cancel: bool, cx: &mut Context<Self>) {
        let Some(modal) = self.command_modal.take() else {
            return;
        };
        let Some(client) = self
            .coordinator
            .active()
            .and_then(|a| a.session.as_ref())
            .map(|s| Arc::clone(&s.client))
        else {
            cx.notify();
            return;
        };
        let fields = if cancel {
            Vec::new()
        } else {
            submit_safe_form_fields(&modal.fields, &modal.values)
        };
        let action = if cancel {
            WaddleAdhocAction::Cancel
        } else {
            WaddleAdhocAction::Complete
        };
        runtime::spawn(async move {
            let _ = client
                .submit_extension_command_form(
                    modal.service_jid,
                    modal.node,
                    modal.session_id,
                    fields,
                    action,
                    modal.room_jid,
                )
                .await;
        });
        cx.notify();
    }

    fn dispatch_plain_message(
        &mut self,
        key: &AccountKey,
        conv: &Conversation,
        raw_text: String,
        cx: &mut Context<Self>,
    ) {
        let reply = self.replying_to.take();
        let attachments = std::mem::take(&mut self.pending_attachments);
        let thread = self.active_thread.clone().or_else(|| conv.thread.clone());
        let (plain, spans) = parse_composer_markup(&raw_text);
        let origin_id = Uuid::new_v4().to_string();
        let conv_key = conversation_key(&conv.jid, thread.as_ref());
        let is_muc = conv.is_muc();
        let has_attachments = !attachments.is_empty();

        let Some(acc) = self.coordinator.accounts.get_mut(key) else {
            return;
        };
        let own_nick = acc.own_nick();
        let own_jid = acc.own_bare_jid().to_string();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mention_directory = is_muc.then(|| WaddleMentionDirectory {
            targets: acc
                .roster
                .iter()
                .map(|c| {
                    let label = c
                        .name
                        .clone()
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| display_name_for_jid(&c.jid));
                    WaddleMentionTarget {
                        label,
                        jid: c.jid.clone(),
                        display_name: c.name.clone(),
                    }
                })
                .collect(),
            broadcasts: true,
        });

        // Add optimistic LocalEcho; persist text-only messages in Outbox (never
        // persist un-uploaded local paths or XEP-0448 attachment keys on disk).
        let tl = acc.timeline_for_mut(&conv_key, &conv.jid, is_muc);
        let _ = tl.add_local_echo(LocalEcho {
            origin_id: origin_id.clone(),
            sender: own_nick.clone(),
            body: plain.clone(),
            timestamp_ms: now_ms,
            reference_id: (!is_muc).then(|| origin_id.clone()),
            reply_to: reply.as_ref().map(|r| waddle_client_session::ReplyTo {
                id: r.id.clone(),
                sender: Some(r.sender.clone()),
            }),
            attachments: Vec::new(),
        });
        if !has_attachments {
            acc.outbox.enqueue(OutboxEntry {
                origin_id: origin_id.clone(),
                conversation_jid: conv.jid.clone(),
                is_muc,
                thread_id: thread.as_ref().map(|t| t.id.clone()),
                parent_thread_id: thread.as_ref().and_then(|t| t.parent_id.clone()),
                body: plain.clone(),
                reply_to_id: reply.as_ref().map(|r| r.id.clone()),
                reply_to_sender: reply.as_ref().map(|r| r.sender_jid.clone()),
                created_ms: now_ms,
            });
            acc.outbox.save_for(key);
        }
        let client_opt = acc.session.as_ref().map(|s| Arc::clone(&s.client));
        self.last_local_typing_sent = None;
        self.sync_scroller_counts(cx);

        let Some(client) = client_opt else {
            if has_attachments {
                if let Some(acc) = self.coordinator.accounts.get_mut(key) {
                    acc.outbox.mark_ephemeral_failed(origin_id.clone());
                    if let Some(tl) = acc.timelines.get_mut(&conv_key) {
                        let _ = tl.set_delivery(&origin_id, Delivery::Failed);
                    }
                }
            }
            cx.notify();
            return;
        };
        let slot_upload_http = self.coordinator.slot_upload_http.clone();
        let conv_jid = conv.jid.clone();
        let key_c = key.clone();
        let origin_c = origin_id.clone();

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let mut shared_files = Vec::new();
            for path in attachments {
                let Ok(file_part) = upload_encrypted_file(&client, &slot_upload_http, &path).await
                else {
                    let _ = tx.send(None).await;
                    return;
                };
                shared_files.push(file_part);
            }
            let opts = WaddleSendOptions {
                stanza_id: Some(origin_id.clone()),
                chat_state_active: true,
                markup_spans: spans,
                shared_files,
                mention_directory,
                fallback: reply
                    .as_ref()
                    .map(|_| WaddleFallbackRange { start: 0, end: 0 }),
                reply: reply.map(|r| WaddleReplyTarget {
                    author_jid: r.sender_jid,
                    message_id: r.id,
                }),
                thread: thread.map(|t| WaddleThreadTarget {
                    id: t.id,
                    parent: t.parent_id,
                }),
                ..Default::default()
            };
            let outcome = if is_muc {
                client
                    .send_groupchat_message(conv_jid, plain, Some(opts))
                    .await
            } else {
                client.send_chat_message(conv_jid, plain, Some(opts)).await
            };
            let _ = tx.send(Some(outcome)).await;
        });

        let _ = own_jid;
        cx.spawn(async move |this, cx| {
            if let Ok(outcome_opt) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(acc) = this.coordinator.accounts.get_mut(&key_c) {
                        match outcome_opt {
                            Some(WaddleSendMessageOutcome::Sent { .. }) => {
                                if acc.outbox.acknowledge(&origin_c) {
                                    acc.outbox.save_for(&key_c);
                                }
                                if let Some(tl) = acc.timelines.get_mut(&conv_key) {
                                    let _ = tl.set_delivery(&origin_c, Delivery::Sent);
                                }
                            }
                            _ => {
                                acc.outbox.mark_ephemeral_failed(origin_c.clone());
                                if has_attachments && acc.outbox.acknowledge(&origin_c) {
                                    acc.outbox.save_for(&key_c);
                                }
                                if let Some(tl) = acc.timelines.get_mut(&conv_key) {
                                    let _ = tl.set_delivery(&origin_c, Delivery::Failed);
                                }
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn send_sticker(
        &mut self,
        pack: &WaddleStickerPack,
        sticker_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(sticker) = pack.stickers.get(sticker_index).cloned() else {
            return;
        };
        let Some(active_key) = self.coordinator.active_account.clone() else {
            return;
        };
        let Some(acc) = self.coordinator.accounts.get(&active_key) else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let body = if sticker.desc.trim().is_empty() {
            "Sticker".to_owned()
        } else {
            sticker.desc.clone()
        };
        let mut opts = WaddleSendOptions {
            sticker: Some(WaddleStickerRef {
                pack_id: pack.id.clone(),
                pack_jid: None,
                pack_node: None,
            }),
            ..Default::default()
        };
        if let Some(url) = sticker.sources.first().cloned() {
            opts.shared_files.push(WaddleSharedFile {
                url,
                name: None,
                media_type: sticker.media_type,
                size: sticker.size,
                width: sticker.width,
                height: sticker.height,
                desc: Some(sticker.desc),
                hashes: sticker.hashes,
                disposition: "inline".into(),
                encrypted: None,
            });
        }
        let is_muc = conv.is_muc();
        let conv_jid = conv.jid;
        runtime::spawn(async move {
            if is_muc {
                let _ = client
                    .send_groupchat_message(conv_jid, body, Some(opts))
                    .await;
            } else {
                let _ = client.send_chat_message(conv_jid, body, Some(opts)).await;
            }
        });
        self.modal = OverlayModal::None;
        cx.notify();
    }

    pub fn toggle_reaction(&mut self, target_id: &str, emoji: &str, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active_mut() else {
            return;
        };
        let own_nick = acc.own_nick();
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        let Some(tl) = acc.timelines.get_mut(&conv_key) else {
            return;
        };
        let mut current = tl.own_reactions(target_id);
        if let Some(pos) = current.iter().position(|e| e == emoji) {
            current.remove(pos);
        } else {
            current.push(emoji.to_owned());
        }
        let _ = tl.apply_own_reaction(
            target_id,
            &own_nick,
            &current,
            chrono::Utc::now().timestamp_millis(),
        );
        if let Some(sess) = &acc.session {
            let client = Arc::clone(&sess.client);
            let target_jid = conv.jid.clone();
            let sid = target_id.to_owned();
            let audience = if conv.is_muc() {
                WaddleMessageAudience::Muc
            } else {
                WaddleMessageAudience::Direct
            };
            runtime::spawn(async move {
                let _ = client
                    .send_reaction(target_jid, sid, current, audience)
                    .await;
            });
        }
        cx.notify();
    }

    pub fn retract_message(&mut self, target_id: &str, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active() else {
            return;
        };
        let Some(conv_key) = &acc.active_conversation else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == *conv_key)
            .cloned()
        else {
            return;
        };
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let audience = if conv.is_muc() {
            WaddleMessageAudience::Muc
        } else {
            WaddleMessageAudience::Direct
        };
        let tid = target_id.to_owned();
        runtime::spawn(async move {
            let _ = client.send_retraction(conv.jid, tid, audience).await;
        });
        cx.notify();
    }

    pub fn moderate_message(&mut self, target_id: &str, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active() else {
            return;
        };
        let Some(conv_key) = &acc.active_conversation else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == *conv_key)
            .cloned()
        else {
            return;
        };
        if !conv.is_muc() {
            return;
        }
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let tid = target_id.to_owned();
        runtime::spawn(async move {
            let _ = client
                .send_moderation(conv.jid, tid, Some("Removed by moderator".into()))
                .await;
        });
        cx.notify();
    }

    pub fn toggle_pin(&mut self, target_id: &str, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active() else {
            return;
        };
        let Some(conv_key) = &acc.active_conversation else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == *conv_key)
            .cloned()
        else {
            return;
        };
        let pinned = acc.pins.is_pinned(&conv.jid, target_id);
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let tid = target_id.to_owned();
        let is_muc = conv.is_muc();
        runtime::spawn(async move {
            if is_muc {
                if pinned {
                    let _ = client.unpin_message(conv.jid, tid).await;
                } else {
                    let _ = client.pin_message(conv.jid, tid).await;
                }
            } else if pinned {
                let _ = client.unpin_direct_message(conv.jid, tid).await;
            } else {
                let _ = client.pin_direct_message(conv.jid, tid).await;
            }
        });
        cx.notify();
    }

    pub fn retry_failed_message(&mut self, origin_id: &str, cx: &mut Context<Self>) {
        let Some(active_key) = self.coordinator.active_account.clone() else {
            return;
        };
        let Some(acc) = self.coordinator.accounts.get_mut(&active_key) else {
            return;
        };
        let Some(entry) = acc
            .outbox
            .entries()
            .iter()
            .find(|e| e.origin_id == origin_id)
            .cloned()
        else {
            return;
        };
        for tl in acc.timelines.values_mut() {
            let _ = tl.set_delivery(origin_id, Delivery::Sending);
        }
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        runtime::spawn(async move {
            let opts = outbox_entry_send_options(&entry);
            if entry.is_muc {
                let _ = client
                    .send_groupchat_message(entry.conversation_jid, entry.body, Some(opts))
                    .await;
            } else {
                let _ = client
                    .send_chat_message(entry.conversation_jid, entry.body, Some(opts))
                    .await;
            }
        });
        cx.notify();
    }

    pub fn discard_failed_message(&mut self, origin_id: &str, cx: &mut Context<Self>) {
        let Some(active_key) = self.coordinator.active_account.clone() else {
            return;
        };
        if let Some(acc) = self.coordinator.accounts.get_mut(&active_key) {
            if acc.outbox.acknowledge(origin_id) {
                acc.outbox.save_for(&active_key);
            }
            for tl in acc.timelines.values_mut() {
                let _ = tl.reject_send(origin_id);
            }
        }
        self.sync_scroller_counts(cx);
        cx.notify();
    }

    pub fn open_thread(
        &mut self,
        thread_id: String,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.active_thread = Some(Thread {
            id: thread_id,
            parent_id: None,
            title,
        });
        self.sync_scroller_counts(cx);
        cx.notify();
    }

    pub fn start_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_query = query.clone();
        if query.trim().is_empty() {
            self.search_results.clear();
            cx.notify();
            return;
        }
        let Some(acc) = self.coordinator.active() else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        // Immediate local search + server MAM full-text query.
        if let Some(tl) = acc.timelines.get(&conv_key) {
            let q_lower = query.to_ascii_lowercase();
            self.search_results = tl
                .items()
                .iter()
                .filter(|item| item.body.to_ascii_lowercase().contains(&q_lower))
                .map(|item| SearchHit {
                    sender: item.sender.clone(),
                    body: item.body.clone(),
                    timestamp_ms: item.timestamp_ms,
                })
                .collect();
        }
        let Some(sess) = &acc.session else {
            cx.notify();
            return;
        };
        let client = Arc::clone(&sess.client);
        let is_muc = conv.is_muc();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let page = if is_muc {
                client.search_room_history(conv.jid, query, 40).await
            } else {
                client.search_dm_history(conv.jid, query, 40).await
            };
            let _ = tx.send(page).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(page) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    let results: Vec<SearchHit> = page
                        .messages
                        .into_iter()
                        .map(|m| SearchHit {
                            sender: m
                                .sender_display_name
                                .or_else(|| {
                                    m.from
                                        .as_deref()
                                        .map(|f| display_name_for_jid(bare_jid_str(f)))
                                })
                                .unwrap_or_else(|| "Unknown".into()),
                            body: m.body.unwrap_or_default(),
                            timestamp_ms: parse_timestamp_ms(m.timestamp.as_deref()),
                        })
                        .collect();
                    if !results.is_empty() {
                        this.search_results = results;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn cycle_notification_mode(&mut self, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active_mut() else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        let current = acc
            .notify_modes
            .get(&conv.jid)
            .copied()
            .unwrap_or(WaddleNotifyMode::OnMention);
        let next = match current {
            WaddleNotifyMode::Always => WaddleNotifyMode::OnMention,
            WaddleNotifyMode::OnMention => WaddleNotifyMode::Never,
            WaddleNotifyMode::Never => WaddleNotifyMode::Always,
        };
        acc.notify_modes.insert(conv.jid.clone(), next);
        if let Some(sess) = &acc.session {
            let client = Arc::clone(&sess.client);
            let is_muc = conv.is_muc();
            let jid = conv.jid;
            runtime::spawn(async move {
                if is_muc {
                    let _ = client
                        .set_room_notification_mode(jid, next, None, false)
                        .await;
                } else {
                    let _ = client.set_dm_notification_mode(jid, next, false).await;
                }
            });
        }
        cx.notify();
    }

    pub fn send_local_chat_state(&mut self, composing: bool) {
        let Some(acc) = self.coordinator.active_mut() else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.clone() else {
            return;
        };
        let Some(conv) = acc
            .conversations
            .iter()
            .find(|c| c.key() == conv_key)
            .cloned()
        else {
            return;
        };
        if !acc.typing.set_local_composing(&conv_key, composing) {
            return;
        }
        if composing {
            self.last_local_typing_sent = Some(Instant::now());
        }
        let Some(sess) = &acc.session else {
            return;
        };
        let client = Arc::clone(&sess.client);
        let state = if composing {
            waddle_xmpp_client_ffi::WaddleChatState::Composing
        } else {
            waddle_xmpp_client_ffi::WaddleChatState::Paused
        };
        let audience = if conv.is_muc() {
            WaddleMessageAudience::Muc
        } else {
            WaddleMessageAudience::Direct
        };
        let thread_id = self
            .active_thread
            .as_ref()
            .or(conv.thread.as_ref())
            .map(|t| t.id.clone());
        runtime::spawn(async move {
            let _ = client
                .send_chat_state(conv.jid, state, audience, thread_id, None)
                .await;
        });
    }

    pub fn start_1on1_call(&mut self, peer_bare: String, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active() else {
            return;
        };
        let sid = Uuid::new_v4().to_string();
        match self.coordinator.calls.engine.start_outgoing(
            acc.key.clone(),
            peer_bare,
            sid,
            Instant::now(),
        ) {
            Ok(effects) => {
                self.coordinator
                    .calls
                    .execute_effects(effects, &self.coordinator.accounts);
                self.modal = OverlayModal::Calls;
            }
            Err(err) => {
                self.status_banner = Some(err.to_owned());
            }
        }
        cx.notify();
    }

    pub fn retry_active_connection(&mut self, cx: &mut Context<Self>) {
        let Some(acc) = self.coordinator.active_mut() else {
            return;
        };
        if acc.status() == AccountStatus::NeedsSignIn {
            let server = acc.stored.server.to_string();
            let _ = acc;
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.status_banner = Some(format!("Sign in required on {server}"));
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        if matches!(
            acc.reconnect.on_manual_reconnect(),
            ReconnectAction::ConnectNow { .. }
        ) {
            acc.start_session();
        }
        cx.notify();
    }

    pub fn decrypt_and_open_attachment(
        &mut self,
        req: AttachmentDecryptRequest,
        cx: &mut Context<Self>,
    ) {
        let Some(origin_key) = self.coordinator.active_account.clone() else {
            return;
        };
        let AttachmentDecryptRequest {
            attachment,
            filename,
        } = req;
        let scoped_key = (origin_key.clone(), attachment.url.clone());
        if let Some(cached) = self.decrypted_cache.get(&scoped_key).cloned() {
            cx.spawn(async move |_, _| {
                if let Some(save_path) = portals::pick_save_file("Save attachment", &filename).await
                {
                    let _ = crate::core::storage::write_atomic(&save_path, &cached, 0o600);
                }
            })
            .detach();
            return;
        }
        let transfer_http = self.coordinator.transfer_http.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = media::download_attachment(&transfer_http, &attachment).await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                match result {
                    Ok(plain) => {
                        let _ = this.update(cx, |this, cx| {
                            if !this.decrypted_cache.contains_key(&scoped_key) {
                                if this.decrypted_order.len() >= 128 {
                                    if let Some(evicted) = this.decrypted_order.pop_front() {
                                        this.decrypted_cache.remove(&evicted);
                                    }
                                }
                                this.decrypted_order.push_back(scoped_key.clone());
                            }
                            this.decrypted_cache.insert(scoped_key, plain.clone());
                            cx.notify();
                        });
                        if let Some(save_path) =
                            portals::pick_save_file("Save attachment", &filename).await
                        {
                            let _ = crate::core::storage::write_atomic(&save_path, &plain, 0o600);
                        }
                    }
                    Err(err) => {
                        let _ = this.update(cx, |this, cx| {
                            this.status_banner = Some(err);
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }

    pub fn media_cache_get(&self, key: &str) -> Option<&MediaCacheEntry> {
        let origin_key = self.coordinator.active_account.as_ref()?;
        self.media_cache.get(&(origin_key.clone(), key.to_owned()))
    }

    pub fn open_media_lightbox(
        &mut self,
        key: String,
        title: String,
        open_url: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.modal = OverlayModal::MediaLightbox(MediaLightboxState {
            key,
            title,
            open_url,
        });
        cx.notify();
    }

    pub fn clear_account_media_cache(&mut self, account_key: &AccountKey) {
        self.media_cache.retain(|(k, _), _| k != account_key);
        self.media_order.retain(|(k, _)| k != account_key);
        self.decrypted_cache.retain(|(k, _), _| k != account_key);
        self.decrypted_order.retain(|(k, _)| k != account_key);
    }

    fn insert_media_cache_entry(
        &mut self,
        scoped_key: (AccountKey, String),
        entry: MediaCacheEntry,
    ) {
        if !self.media_cache.contains_key(&scoped_key) {
            if self.media_order.len() >= MAX_MEDIA_CACHE {
                if let Some(evicted) = self.media_order.pop_front() {
                    self.media_cache.remove(&evicted);
                }
            }
            self.media_order.push_back(scoped_key.clone());
        }
        self.media_cache.insert(scoped_key, entry);
    }

    pub fn ensure_media_requests(
        &mut self,
        requests: Vec<MediaFetchRequest>,
        cx: &mut Context<Self>,
    ) {
        let Some(origin_key) = self.coordinator.active_account.clone() else {
            return;
        };
        let transfer_http = self.coordinator.transfer_http.clone();
        let mut scheduled = false;

        for req in requests {
            let key = req.key();
            let scoped_key = (origin_key.clone(), key);
            if self.media_cache.contains_key(&scoped_key) {
                continue;
            }
            self.insert_media_cache_entry(scoped_key.clone(), MediaCacheEntry::Loading);
            scheduled = true;

            let cached_plain = match &req {
                MediaFetchRequest::Attachment(att) => self
                    .decrypted_cache
                    .get(&(origin_key.clone(), att.url.clone()))
                    .cloned(),
                MediaFetchRequest::RemoteUrl(_) | MediaFetchRequest::LocalFile(_) => None,
            };

            let http = transfer_http.clone();
            let (tx, rx) = async_channel::bounded(1);
            runtime::spawn(async move {
                let decrypted_att_url = match (&req, cached_plain.as_ref()) {
                    (MediaFetchRequest::Attachment(att), None) => Some(att.url.clone()),
                    _ => None,
                };
                let raw_result: Result<Vec<u8>, String> = match (req, cached_plain) {
                    (_, Some(bytes)) => Ok(bytes),
                    (MediaFetchRequest::RemoteUrl(url_str), None) => {
                        match url::Url::parse(&url_str) {
                            Ok(parsed) => {
                                fetch_bytes_limited(&http, &parsed, media::MAX_DOWNLOAD_BYTES)
                                    .await
                                    .map_err(|e| e.to_string())
                            }
                            Err(_) => Err("Invalid media URL".to_owned()),
                        }
                    }
                    (MediaFetchRequest::Attachment(att), None) => {
                        media::download_attachment(&http, &att).await
                    }
                    (MediaFetchRequest::LocalFile(path), None) => {
                        tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
                            Ok(meta) if meta.len() > media::MAX_UPLOAD_BYTES => {
                                Err("Local image exceeds 10 MB limit".to_owned())
                            }
                            Ok(_) => std::fs::read(&path).map_err(|e| e.to_string()),
                            Err(e) => Err(e.to_string()),
                        })
                        .await
                        .unwrap_or_else(|_| Err("Failed to read local image".to_owned()))
                    }
                };

                let (validated, plain_cache) = match raw_result {
                    Ok(bytes) => {
                        let plain_for_att = decrypted_att_url.map(|u| (u, bytes.clone()));
                        let res = tokio::task::spawn_blocking(move || {
                            let (fmt, w, h) = media::validate_image_for_gpui(&bytes)
                                .map_err(|e| e.to_string())?;
                            Ok((Image::from_bytes(fmt, bytes), w, h))
                        })
                        .await
                        .unwrap_or_else(|_| Err("Image decode task panicked".to_owned()));
                        (res, plain_for_att)
                    }
                    Err(err) => (Err(err), None),
                };
                let _ = tx.send((validated, plain_cache)).await;
            });

            cx.spawn(async move |this, cx| {
                if let Ok((result, plain_cache)) = rx.recv().await {
                    let _ = this.update(cx, |this, cx| {
                        if let Some((att_url, plain)) = plain_cache {
                            let plain_key = (scoped_key.0.clone(), att_url);
                            if !this.decrypted_cache.contains_key(&plain_key) {
                                if this.decrypted_order.len() >= 128 {
                                    if let Some(evicted) = this.decrypted_order.pop_front() {
                                        this.decrypted_cache.remove(&evicted);
                                    }
                                }
                                this.decrypted_order.push_back(plain_key.clone());
                            }
                            this.decrypted_cache.insert(plain_key, plain);
                        }
                        let entry = match result {
                            Ok((image, w, h)) => MediaCacheEntry::Ready(Arc::new(image), w, h),
                            Err(err) => MediaCacheEntry::Failed(err),
                        };
                        this.insert_media_cache_entry(scoped_key, entry);
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        if scheduled {
            cx.notify();
        }
    }

    pub fn apply_appearance(&self, window: Option<&mut Window>, cx: &mut App) {
        let mode = match self.coordinator.settings.appearance {
            Appearance::Light => ThemeMode::Light,
            Appearance::Dark => ThemeMode::Dark,
            Appearance::System => self.last_system_theme,
        };
        init_polar_theme(mode, window, cx);
    }

    pub fn sync_scroller_counts(&mut self, cx: &mut Context<Self>) {
        let timeline_len = self
            .coordinator
            .active()
            .and_then(|acc| {
                acc.active_conversation
                    .as_deref()
                    .and_then(|k| acc.timelines.get(k))
                    .map(|tl| tl.items().len())
            })
            .unwrap_or(0);
        if timeline_len != self.last_timeline_count {
            self.last_timeline_count = timeline_len;
            self.timeline_scroller
                .update(cx, |s, cx| s.reset(timeline_len, cx));
        }
        let thread_len = self
            .active_thread
            .as_ref()
            .and_then(|t| {
                let acc = self.coordinator.active()?;
                let base = acc.active_conversation.as_deref()?;
                let tk = conversation_key(base, Some(t));
                acc.timelines.get(&tk).map(|tl| tl.items().len())
            })
            .unwrap_or(0);
        if thread_len != self.last_thread_count {
            self.last_thread_count = thread_len;
            self.thread_scroller
                .update(cx, |s, cx| s.reset(thread_len, cx));
        }
    }

    fn find_account_key(&self, key_str: &str) -> Option<AccountKey> {
        self.coordinator
            .accounts
            .keys()
            .find(|k| k.to_string() == key_str)
            .cloned()
    }

    fn mark_conversation_read_for(&mut self, key: &AccountKey, conv_key: &str) {
        if let Some(acc) = self.coordinator.accounts.get_mut(key) {
            if let Some(conv) = acc.conversations.iter_mut().find(|c| c.key() == conv_key) {
                conv.unread = 0;
                conv.mention_unread = 0;
            }
            let (partner_jid, thread_id) = match conv_key.split_once("#thread:") {
                Some((partner, tid)) => (partner.to_owned(), Some(tid.to_owned())),
                None => (conv_key.to_owned(), None),
            };
            acc.inbox
                .mark_read_local(&partner_jid, thread_id.as_deref());
            if let Some(notif_id) = acc.active_notification_ids.remove(conv_key) {
                runtime::spawn(async move {
                    portals::withdraw_notification(&notif_id).await;
                });
            }
            let conv_info = acc
                .conversations
                .iter()
                .find(|c| c.key() == conv_key || c.jid == partner_jid);
            let is_muc = conv_info.is_some_and(Conversation::is_muc);
            let own_bare = acc.own_bare_jid().to_string();
            let latest_sid = acc.timelines.get(conv_key).and_then(|tl| {
                tl.items()
                    .iter()
                    .rev()
                    .find_map(|it| it.reference_id.clone())
            });
            if let Some(sess) = &acc.session {
                let client = Arc::clone(&sess.client);
                let partner_c = partner_jid.clone();
                let thread_c = thread_id.clone();
                let authority = if is_muc { partner_jid } else { own_bare };
                runtime::spawn(async move {
                    let _ = client
                        .mark_inbox_read(partner_c.clone(), thread_c.clone())
                        .await;
                    if thread_c.is_none() {
                        if let Some(sid) = latest_sid {
                            let audience = if is_muc {
                                WaddleMessageAudience::Muc
                            } else {
                                WaddleMessageAudience::Direct
                            };
                            let _ = client
                                .send_displayed(partner_c.clone(), sid.clone(), audience)
                                .await;
                            let _ = client
                                .publish_mds_displayed(partner_c, sid, authority)
                                .await;
                        }
                    }
                });
            }
        }
    }
}

fn index_incoming_meta(
    acc: &mut crate::core::session::AccountState,
    conv_key: &str,
    keys: &[Option<&str>],
    markup_spans: &[waddle_xmpp_client_ffi::WaddleMarkupSpan],
    link_previews: &[waddle_xmpp_client_ffi::WaddleLinkPreview],
) {
    let spans: Vec<MarkupSpan> = if markup_spans.is_empty() {
        Vec::new()
    } else {
        markup_spans.iter().map(MarkupSpan::from).collect()
    };
    for key in keys.iter().flatten().filter(|s| !s.is_empty()) {
        if !spans.is_empty() {
            acc.markup_index.insert(conv_key, key, spans.clone());
        }
        if !link_previews.is_empty() {
            acc.media_index.insert(
                conv_key,
                key,
                MessageMediaMeta {
                    link_previews: link_previews.to_vec(),
                },
            );
        }
    }
}

fn outbox_entry_send_options(entry: &OutboxEntry) -> WaddleSendOptions {
    let reply = entry
        .reply_to_id
        .as_ref()
        .zip(
            entry
                .reply_to_sender
                .as_deref()
                .filter(|s| s.contains('@') && s.parse::<jid::Jid>().is_ok()),
        )
        .map(|(id, author_jid)| WaddleReplyTarget {
            author_jid: author_jid.to_owned(),
            message_id: id.clone(),
        });
    let fallback = reply
        .as_ref()
        .map(|_| WaddleFallbackRange { start: 0, end: 0 });
    WaddleSendOptions {
        stanza_id: Some(entry.origin_id.clone()),
        thread: entry.thread_id.as_ref().map(|tid| WaddleThreadTarget {
            id: tid.clone(),
            parent: entry.parent_thread_id.clone(),
        }),
        reply,
        fallback,
        ..Default::default()
    }
}

async fn upload_encrypted_file(
    client: &WaddleClient,
    http: &reqwest::Client,
    path: &std::path::Path,
) -> Result<WaddleSharedFile, String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| "Could not read selected file".to_owned())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment.bin")
        .to_owned();
    let media_type = guess_mime(&name);
    let sealed = media::seal(&bytes).map_err(|e| e.to_string())?;
    let service_jid = client
        .discover_upload_service()
        .await
        .ok_or_else(|| "Upload service unavailable".to_owned())?;
    let slot: WaddleUploadSlot = client
        .request_upload_slot(
            service_jid,
            format!("{name}.enc"),
            sealed.ciphertext.len() as u64,
            "application/octet-stream".into(),
        )
        .await
        .ok_or_else(|| "Upload service unavailable".to_owned())?;
    media::upload_to_slot(
        http,
        &slot.put_url,
        &slot.put_headers,
        sealed.ciphertext,
        Some("application/octet-stream"),
    )
    .await
    .map_err(|e| e.to_string())?;
    let get_url = url::Url::parse(&slot.get_url).map_err(|_| "Invalid get URL".to_owned())?;
    validate_transfer_url(&get_url).map_err(|_| "Blocked download URL".to_owned())?;

    Ok(WaddleSharedFile {
        url: slot.get_url.clone(),
        name: Some(name),
        media_type: Some(media_type.to_owned()),
        size: Some(bytes.len() as u64),
        width: None,
        height: None,
        desc: None,
        hashes: Vec::new(),
        disposition: if media_type.starts_with("image/") {
            "inline".into()
        } else {
            "attachment".into()
        },
        encrypted: Some(WaddleEncryptedFile {
            cipher: media::AES_256_GCM.to_owned(),
            key_b64: sealed.key_b64,
            iv_b64: sealed.iv_b64,
            hashes: vec![WaddleEncryptedFileHash {
                algo: "sha-256".into(),
                value_b64: sealed.ciphertext_sha256_b64,
            }],
            sources: vec![slot.get_url],
        }),
    })
}

fn guess_mime(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".txt") || lower.ends_with(".md") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}
