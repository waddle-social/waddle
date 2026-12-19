//! Session adapter over `WaddleClient`, per-account state (`AccountState`),
//! global `CallCoordinator`, and `AppCoordinator`.
//!
//! All per-account state (timelines, outbox, media/markup indices, avatars,
//! remote names, presence, feed/stories/calendar/admin, remote spaces) lives
//! inside each account's `AccountState` — zero process-global mutable statics.

pub mod calls;
pub mod community;
pub mod media;
pub mod messaging;
pub mod presence;
pub mod rooms;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use jid::BareJid;
use waddle_client_session::{HistoryPage as SessionHistoryPage, Timeline};
use waddle_xmpp_client_ffi::{
    WaddleAccountServices, WaddleClient, WaddleClientEvent, WaddleConfig, WaddleExtensionCommand,
    WaddleMucAffiliation, WaddleNotifyMode, WaddleRemoteSpaceEvent, WaddleRemoteSpaceListener,
    WaddleRosterContact, WaddleStickerPack,
};

use crate::core::accounts::{
    lru_eviction_candidate, remove_account_files, AccountKey, AccountStatus, AccountsRegistry,
    Standing, LIVE_CAP,
};
use crate::core::auth::ServerUrl;
use crate::core::http::{api_client, slot_upload_client, transfer_client};
use crate::core::keyring::StoredAccount;
use crate::core::reconnect::{LinkState, ReconnectAction, ReconnectController};
use crate::core::runtime;
use crate::core::settings::Settings;

use self::calls::{AudioDevice, CallEffect, CallEngine, MediaEvent, MediaSession};
use self::community::{AdminState, CalendarState, FeedAndStoriesState, InboxState};
use self::media::MediaIndex;
use self::messaging::{MarkupIndex, Outbox, PinsState, TypingState};
use self::presence::PresenceState;
use self::rooms::FollowedSpaceFileStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversationKind {
    Room,
    Direct,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Flavor {
    #[default]
    Plain,
    Forum,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Thread {
    pub id: String,
    pub parent_id: Option<String>,
    pub title: Option<String>,
}

pub fn conversation_key(jid: &str, thread: Option<&Thread>) -> String {
    match thread {
        Some(t) => format!("{jid}#thread:{}", t.id),
        None => jid.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub jid: String,
    pub name: String,
    pub kind: ConversationKind,
    pub is_group_dm: bool,
    pub autojoin: bool,
    pub flavor: Flavor,
    pub members_only: Option<bool>,
    pub thread: Option<Thread>,
    pub unread: u32,
    pub mention_unread: u32,
    pub space_id: Option<String>,
    pub space_name: Option<String>,
    pub server_domain: Option<String>,
}

impl Conversation {
    pub fn key(&self) -> String {
        conversation_key(&self.jid, self.thread.as_ref())
    }

    pub fn is_muc(&self) -> bool {
        self.kind == ConversationKind::Room || self.is_group_dm
    }
}

/// Non-blocking bridge from `WaddleClient`'s Tokio event task to GPUI.
pub enum SessionSignal {
    Client(Box<WaddleClientEvent>),
    RemoteSpace(WaddleRemoteSpaceEvent),
}

struct EventBridge {
    tx: async_channel::Sender<SessionSignal>,
}

impl waddle_xmpp_client_ffi::WaddleEventListener for EventBridge {
    fn on_event(&self, event: WaddleClientEvent) {
        let _ = self.tx.try_send(SessionSignal::Client(Box::new(event)));
    }
}

struct RemoteSpaceBridge {
    tx: async_channel::Sender<SessionSignal>,
}

impl WaddleRemoteSpaceListener for RemoteSpaceBridge {
    fn on_remote_space_event(&self, event: WaddleRemoteSpaceEvent) {
        let _ = self.tx.try_send(SessionSignal::RemoteSpace(event));
    }
}

/// Live handle wrapping `Arc<WaddleClient>`.
pub struct SessionHandle {
    pub client: Arc<WaddleClient>,
    pub rx: async_channel::Receiver<SessionSignal>,
    pub connect_epoch: u64,
}

impl SessionHandle {
    pub fn connect(account: &StoredAccount, key: &AccountKey, connect_epoch: u64) -> Self {
        let (tx, rx) = async_channel::unbounded();
        let config = WaddleConfig {
            server_url: account.session.websocket_url.to_string(),
            jid: account.session.jid.to_string(),
            access_token: account.session.session_id.expose().to_owned(),
            resource: account.resource.clone(),
            resumable: true,
        };
        let client = WaddleClient::new(config, Box::new(EventBridge { tx: tx.clone() }));
        client.set_remote_space_listener(Box::new(RemoteSpaceBridge { tx }));
        runtime::register_client(&client);

        let store = FollowedSpaceFileStore::for_account(key);
        let client_for_connect = Arc::clone(&client);
        runtime::spawn(async move {
            client_for_connect
                .set_followed_space_store(Box::new(store))
                .await;
            client_for_connect.connect().await;
        });

        Self {
            client,
            rx,
            connect_epoch,
        }
    }

    pub fn disconnect(&self) {
        let client = Arc::clone(&self.client);
        runtime::unregister_client(&client);
        runtime::spawn(async move {
            client.disconnect().await;
        });
    }
}

/// All state owned strictly by one signed-in account.
pub struct AccountState {
    pub key: AccountKey,
    pub stored: StoredAccount,
    pub standing: Standing,
    pub reconnect: ReconnectController,
    pub session: Option<SessionHandle>,
    pub connect_epoch: u64,
    pub last_used_seq: u64,
    pub services: Option<WaddleAccountServices>,
    pub gif_proxy_origin: ServerUrl,
    pub conversations: Vec<Conversation>,
    pub active_conversation: Option<String>,
    pub timelines: HashMap<String, Timeline>,
    pub loading_history: HashSet<String>,
    pub outbox: Outbox,
    pub media_index: MediaIndex,
    pub markup_index: MarkupIndex,
    pub presence: PresenceState,
    pub roster: Vec<WaddleRosterContact>,
    pub inbox: InboxState,
    pub feed_stories: FeedAndStoriesState,
    pub calendar: CalendarState,
    pub admin: AdminState,
    pub pins: PinsState,
    pub room_affiliations: HashMap<String, WaddleMucAffiliation>,
    pub typing: TypingState,
    pub notify_modes: HashMap<String, WaddleNotifyMode>,
    pub extension_commands: Vec<WaddleExtensionCommand>,
    pub sticker_packs: Vec<WaddleStickerPack>,
    pub active_notification_ids: HashMap<String, String>,
    pub last_error: Option<String>,
}

impl AccountState {
    pub fn new(stored: StoredAccount) -> Self {
        let key = AccountKey::of(&stored);
        let outbox = Outbox::load_for(&key);
        let gif_proxy_origin = stored.server.clone();
        Self {
            key,
            stored,
            standing: Standing::Paused,
            reconnect: ReconnectController::new(),
            session: None,
            connect_epoch: 0,
            last_used_seq: 0,
            services: None,
            gif_proxy_origin,
            conversations: Vec::new(),
            active_conversation: None,
            timelines: HashMap::new(),
            loading_history: HashSet::new(),
            outbox,
            media_index: MediaIndex::default(),
            markup_index: MarkupIndex::default(),
            presence: PresenceState::default(),
            roster: Vec::new(),
            inbox: InboxState::default(),
            feed_stories: FeedAndStoriesState::default(),
            calendar: CalendarState::default(),
            admin: AdminState::default(),
            pins: PinsState::default(),
            room_affiliations: HashMap::new(),
            typing: TypingState::default(),
            notify_modes: HashMap::new(),
            extension_commands: Vec::new(),
            sticker_packs: Vec::new(),
            active_notification_ids: HashMap::new(),
            last_error: None,
        }
    }

    pub fn status(&self) -> AccountStatus {
        AccountStatus::of(self.standing, self.reconnect.state())
    }

    pub fn own_bare_jid(&self) -> BareJid {
        self.stored.session.jid.clone()
    }

    pub fn own_domain(&self) -> String {
        self.stored.session.jid.domain().to_string()
    }

    pub fn full_jid(&self) -> String {
        format!("{}/{}", self.stored.session.jid, self.stored.resource)
    }

    pub fn own_nick(&self) -> String {
        self.stored.session.jid.node().map_or_else(
            || self.stored.session.username.clone(),
            |n| n.as_str().to_owned(),
        )
    }

    pub fn total_unread(&self) -> u32 {
        self.inbox.total_unread
    }

    pub fn timeline_for_mut(
        &mut self,
        conv_key: &str,
        conv_jid: &str,
        is_muc: bool,
    ) -> &mut Timeline {
        let authority = if is_muc {
            conv_jid.parse::<BareJid>().ok()
        } else {
            Some(self.own_bare_jid())
        };
        let conv = conv_jid.parse::<BareJid>().ok();
        self.timelines
            .entry(conv_key.to_owned())
            .or_insert_with(|| match (conv, authority) {
                (Some(c), Some(a)) => Timeline::scoped(c, a),
                _ => Timeline::new(),
            })
    }

    pub fn start_session(&mut self) {
        self.standing = Standing::Running;
        match self.reconnect.begin_connect() {
            ReconnectAction::ConnectNow { .. } => {
                if let Some(old) = self.session.take() {
                    old.disconnect();
                }
                self.loading_history.clear();
                self.connect_epoch = self.connect_epoch.saturating_add(1);
                self.session = Some(SessionHandle::connect(
                    &self.stored,
                    &self.key,
                    self.connect_epoch,
                ));
            }
            ReconnectAction::None | ReconnectAction::ScheduleTimer { .. } => {}
        }
    }

    pub fn park_session(&mut self) {
        self.standing = Standing::Paused;
        self.loading_history.clear();
        self.reconnect.reset();
        if let Some(old) = self.session.take() {
            old.disconnect();
        }
    }

    pub fn mark_needs_sign_in(&mut self) {
        self.standing = Standing::NeedsSignIn;
        self.loading_history.clear();
        self.reconnect.reset();
        if let Some(old) = self.session.take() {
            old.disconnect();
        }
    }

    pub fn apply_history_page(
        &mut self,
        conv_key: &str,
        conv_jid: &str,
        is_muc: bool,
        messages: Vec<waddle_client_session::IncomingMessage>,
        first_id: Option<String>,
        complete: bool,
    ) {
        let page = if complete {
            SessionHistoryPage::Complete
        } else {
            SessionHistoryPage::Partial
        };
        let seen_origins: HashSet<String> = messages
            .iter()
            .filter_map(|m| m.origin_id.clone())
            .collect();
        let tl = self.timeline_for_mut(conv_key, conv_jid, is_muc);
        let _ = tl.apply_history_page(messages, first_id, page);
        if self.outbox.reconcile_archived(&seen_origins) {
            self.outbox.save_for(&self.key);
        }
    }
}

/// Global single-slot 1:1 audio call coordinator across all accounts.
#[derive(Default)]
pub struct CallCoordinator {
    pub engine: CallEngine,
    pub media: Option<MediaSession>,
    pub media_rx: Option<async_channel::Receiver<MediaEvent>>,
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
    pub selected_input: Option<String>,
    pub selected_output: Option<String>,
}

impl CallCoordinator {
    pub fn execute_effects(
        &mut self,
        effects: Vec<CallEffect>,
        accounts: &HashMap<AccountKey, AccountState>,
    ) {
        for effect in effects {
            match effect {
                CallEffect::SendPropose { peer_bare, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_propose(peer_bare, sid, true, false).await;
                        });
                    }
                }
                CallEffect::SendRinging { peer_full, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_ringing(peer_full, sid).await;
                        });
                    }
                }
                CallEffect::SendProceed { peer_full, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_proceed(peer_full, sid).await;
                        });
                    }
                }
                CallEffect::SendReject { peer_full, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_reject(peer_full, sid).await;
                        });
                    }
                }
                CallEffect::SendRejectTieBreak { peer_full, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_reject_tie_break(peer_full, sid).await;
                        });
                    }
                }
                CallEffect::SendRetract { peer_bare, sid } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client.send_call_retract(peer_bare, sid).await;
                        });
                    }
                }
                CallEffect::SendSessionInitiate { peer_full, sid } => {
                    if let Some((acc, self_full)) = self.slot_account_and_jid(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client
                                .send_call_session_initiate(peer_full, self_full, sid, true, false)
                                .await;
                        });
                    }
                }
                CallEffect::SendSessionAccept { peer_full, sid } => {
                    if let Some((acc, self_full)) = self.slot_account_and_jid(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let _ = client
                                .send_call_session_accept(peer_full, self_full, sid, true, false)
                                .await;
                        });
                    }
                }
                CallEffect::SendTerminateAndFinish {
                    peer_full,
                    sid,
                    reason,
                } => {
                    if let Some(acc) = self.slot_account(accounts) {
                        let client = Arc::clone(&acc.client);
                        runtime::spawn(async move {
                            let outcome = client
                                .send_call_session_terminate_with_outcome(
                                    peer_full.clone(),
                                    sid.clone(),
                                    Some(reason),
                                )
                                .await;
                            if matches!(
                                outcome,
                                waddle_xmpp_client_ffi::WaddleCallSessionTerminateOutcome::Ok
                                    | waddle_xmpp_client_ffi::WaddleCallSessionTerminateOutcome::Orphaned
                            ) {
                                let _ = client
                                    .send_call_finish_with_reason(peer_full, sid, reason)
                                    .await;
                            }
                        });
                    }
                }
                CallEffect::StartMedia { sid, join } => {
                    if let Some(prev) = self.media.take() {
                        prev.close();
                    }
                    let muted = self.engine.slot.as_ref().is_some_and(|s| s.muted);
                    let client_opt = self.slot_account(accounts).map(|s| Arc::clone(&s.client));
                    let (tx, rx) = async_channel::unbounded();
                    self.media_rx = Some(rx);
                    self.media = Some(MediaSession::start(sid, join, client_opt, muted, tx));
                }
                CallEffect::StopMedia => {
                    if let Some(media) = self.media.take() {
                        media.close();
                    }
                    self.media_rx = None;
                }
                CallEffect::ShowIncomingNotification {
                    account_key,
                    sid,
                    caller,
                } => {
                    let notif_id = format!("call-{account_key}-{sid}");
                    let kind = crate::platform::portals::NotificationKind::IncomingCall {
                        account_key: account_key.to_string(),
                        sid,
                        caller,
                    };
                    runtime::spawn(async move {
                        crate::platform::portals::post_notification(&notif_id, &kind).await;
                    });
                }
                CallEffect::ClearIncomingNotification { sid } => {
                    if let Some(slot) = &self.engine.slot {
                        let notif_id = format!("call-{}-{sid}", slot.account_key);
                        runtime::spawn(async move {
                            crate::platform::portals::withdraw_notification(&notif_id).await;
                        });
                    }
                }
            }
        }
    }

    fn slot_account<'a>(
        &self,
        accounts: &'a HashMap<AccountKey, AccountState>,
    ) -> Option<&'a SessionHandle> {
        let key = &self.engine.slot.as_ref()?.account_key;
        accounts.get(key).and_then(|acc| acc.session.as_ref())
    }

    fn slot_account_and_jid<'a>(
        &self,
        accounts: &'a HashMap<AccountKey, AccountState>,
    ) -> Option<(&'a SessionHandle, String)> {
        let key = &self.engine.slot.as_ref()?.account_key;
        let acc = accounts.get(key)?;
        Some((acc.session.as_ref()?, acc.full_jid()))
    }
}

/// Top-level application state coordinator shared with GPUI views.
pub struct AppCoordinator {
    pub settings: Settings,
    pub registry: AccountsRegistry,
    pub accounts: HashMap<AccountKey, AccountState>,
    pub active_account: Option<AccountKey>,
    pub calls: CallCoordinator,
    pub api_http: reqwest::Client,
    pub transfer_http: reqwest::Client,
    pub slot_upload_http: reqwest::Client,
    pub window_focused: bool,
    pub network_available: bool,
    seq_counter: u64,
}

impl Default for AppCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl AppCoordinator {
    pub fn new() -> Self {
        let settings = Settings::load();
        let registry = AccountsRegistry::default_path()
            .map(|p| AccountsRegistry::load_from(&p))
            .unwrap_or_default();
        Self {
            settings,
            registry,
            accounts: HashMap::new(),
            active_account: None,
            calls: CallCoordinator::default(),
            api_http: api_client(),
            transfer_http: transfer_client(),
            slot_upload_http: slot_upload_client(),
            window_focused: true,
            network_available: true,
            seq_counter: 1,
        }
    }

    pub fn load_accounts(&mut self, stored: Vec<StoredAccount>) {
        let mut keys = Vec::with_capacity(stored.len());
        for item in stored {
            let key = AccountKey::of(&item);
            keys.push(key.clone());
            self.accounts
                .entry(key)
                .or_insert_with(|| AccountState::new(item));
        }
        self.registry.reconcile(&keys);
        self.active_account = self.registry.selected.clone();
        if let Some(active) = self.active_account.clone() {
            self.select_account(&active);
        }
    }

    pub fn add_or_replace_account(&mut self, stored: StoredAccount) -> AccountKey {
        let key = AccountKey::of(&stored);
        if let Some(existing) = self.accounts.get_mut(&key) {
            existing.park_session();
            existing.stored = stored;
        } else {
            self.accounts.insert(key.clone(), AccountState::new(stored));
        }
        let keys: Vec<AccountKey> = self.accounts.keys().cloned().collect();
        self.registry.reconcile(&keys);
        self.select_account(&key);
        self.save_registry();
        key
    }

    pub fn remove_account(&mut self, key: &AccountKey) {
        if let Some(mut state) = self.accounts.remove(key) {
            state.park_session();
        }
        remove_account_files(key);
        let keys: Vec<AccountKey> = self.accounts.keys().cloned().collect();
        self.registry.reconcile(&keys);
        if self.active_account.as_ref() == Some(key) {
            self.active_account = self.registry.selected.clone();
            if let Some(next) = self.active_account.clone() {
                self.select_account(&next);
            }
        }
        self.save_registry();
    }

    pub fn select_account(&mut self, key: &AccountKey) {
        if !self.accounts.contains_key(key) {
            return;
        }
        self.seq_counter = self.seq_counter.saturating_add(1);
        let seq = self.seq_counter;
        self.active_account = Some(key.clone());
        self.registry.selected = Some(key.clone());

        let live_keys: Vec<AccountKey> = self
            .accounts
            .iter()
            .filter(|(_, s)| s.standing == Standing::Running)
            .map(|(k, _)| k.clone())
            .collect();
        if !live_keys.contains(key) && live_keys.len() >= LIVE_CAP {
            let last_used: HashMap<AccountKey, u64> = self
                .accounts
                .iter()
                .map(|(k, s)| (k.clone(), s.last_used_seq))
                .collect();
            if let Some(evict) = lru_eviction_candidate(&live_keys, Some(key), &last_used) {
                if let Some(victim) = self.accounts.get_mut(&evict) {
                    victim.park_session();
                }
            }
        }

        if let Some(acc) = self.accounts.get_mut(key) {
            acc.last_used_seq = seq;
            if acc.standing != Standing::NeedsSignIn && acc.session.is_none() {
                acc.start_session();
            }
        }
        self.save_registry();
    }

    pub fn save_registry(&self) {
        if let Ok(path) = AccountsRegistry::default_path() {
            let _ = self.registry.save_to(&path);
        }
    }

    pub fn active(&self) -> Option<&AccountState> {
        self.active_account
            .as_ref()
            .and_then(|k| self.accounts.get(k))
    }

    pub fn active_mut(&mut self) -> Option<&mut AccountState> {
        let key = self.active_account.clone()?;
        self.accounts.get_mut(&key)
    }

    pub fn on_window_focus_changed(&mut self, focused: bool) {
        self.window_focused = focused;
        if focused {
            if let Some(acc) = self.active_mut() {
                acc.presence.record_input(Instant::now());
                if matches!(
                    acc.reconnect.on_window_focused(),
                    ReconnectAction::ConnectNow { .. }
                ) {
                    acc.start_session();
                }
            }
        }
    }

    pub fn on_network_changed(&mut self, available: bool) {
        self.network_available = available;
        for acc in self.accounts.values_mut() {
            if acc.standing == Standing::Running
                && matches!(
                    acc.reconnect.on_network_changed(available),
                    ReconnectAction::ConnectNow { .. }
                )
            {
                acc.start_session();
            }
        }
    }

    /// Ensure at least `LIVE_CAP` accounts stay connected in priority order.
    pub fn connect_up_to_cap(&mut self) {
        let mut live_count = self
            .accounts
            .values()
            .filter(|a| a.standing == Standing::Running)
            .count();
        for key in self.registry.order.clone() {
            if live_count >= LIVE_CAP {
                break;
            }
            if let Some(acc) = self.accounts.get_mut(&key) {
                if acc.standing == Standing::Paused {
                    acc.start_session();
                    live_count += 1;
                }
            }
        }
    }
}

/// Convert `LinkState` helper for banner display.
pub fn connection_banner_text(status: AccountStatus, link: LinkState) -> Option<&'static str> {
    match status {
        AccountStatus::NeedsSignIn => Some("Session expired — please sign in again."),
        AccountStatus::Offline => Some(match link {
            LinkState::Offline => "You are offline. Reconnecting when network returns…",
            _ => "Connection lost. Reconnecting…",
        }),
        _ => None,
    }
}
