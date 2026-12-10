//! Several accounts at once: one runtime each, and the switcher.
//!
//! Every signed-in account owns an [`AccountRuntime`]: its session (one
//! `WaddleClient`), its own reconnect controller and its own badges. The
//! window keeps up to [`LIVE_CAP`] of them connected; the rest are paused
//! until selected. A failure in one (a server down, a rejected session)
//! touches only that runtime.
//!
//! The window's widgets and stores (timelines, rooms, the inbox, ...) show one
//! account at a time, the selected one. Selecting another account never
//! reconnects it: the account's session keeps running, the window drops what
//! it held for the account it leaves (keeping its unread counts, notification
//! modes, conversations and draft in the runtime) and loads the new account's
//! view over the session that is already up. While an account is not shown,
//! `handle_background` keeps its unread counts, connection state and
//! notifications current from its own event stream.
//!
//! The rules (keys, the cap, what to park, unread bookkeeping, notification
//! ids) are in `crate::accounts`; what is kept on disk per account is in
//! `crate::account_files`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::{gdk, gio, glib};

use super::composer_view::ComposerText;
use super::{a11y, avatar, WaddleWindow};
use crate::account_files::{AccountSettings, Paths};
use crate::accounts::{
    self, badge, describe, notification_id, AccountKey, Slot, Standing, Status, Unread,
};
use crate::auth::store::{CredentialStore, StoredAccount};
use crate::notify::Notifications;
use crate::read_sync::ReadMarks;
use crate::reconnect::{Action, Controller};
use crate::runtime;
use crate::session::{self, Conversation, Flavor, Kind, Session, SessionEvent};
use crate::threads::{self, Thread};

/// One account's running state.
pub(super) struct AccountRuntime {
    pub key: AccountKey,
    pub account: StoredAccount,
    /// `None` while paused or after the server rejected the session.
    pub session: RefCell<Option<Session>>,
    pub controller: RefCell<Controller>,
    pub standing: Cell<Standing>,
    /// Bumped whenever the session starts or stops. Events, timers and
    /// bootstraps of an earlier run carry the old number and are ignored.
    pub run: Cell<u64>,
    /// The window was closed and the account is not kept connected, so
    /// showing the window starts it again.
    parked_in_background: Cell<bool>,
    /// When it was last selected (larger is later), for choosing whom to
    /// park at the cap.
    touched: Cell<u64>,
    settings: RefCell<AccountSettings>,
    /// What the window held for this account while it was shown, and what
    /// a background account's own event stream keeps current.
    unread: RefCell<Unread>,
    notifications: RefCell<Notifications>,
    known: RefCell<Vec<Conversation>>,
    marks: RefCell<ReadMarks>,
    draft: RefCell<String>,
}

impl AccountRuntime {
    fn new(account: StoredAccount, settings: AccountSettings) -> Rc<Self> {
        Rc::new(Self {
            key: AccountKey::of(&account),
            account,
            session: RefCell::new(None),
            controller: RefCell::new(Controller::default()),
            standing: Cell::new(Standing::Paused),
            run: Cell::new(0),
            parked_in_background: Cell::new(false),
            touched: Cell::new(0),
            settings: RefCell::new(settings),
            unread: RefCell::new(Unread::default()),
            notifications: RefCell::new(Notifications::default()),
            known: RefCell::new(Vec::new()),
            marks: RefCell::new(ReadMarks::default()),
            draft: RefCell::new(String::new()),
        })
    }

    pub fn status(&self) -> Status {
        Status::of(self.standing.get(), self.controller.borrow().state())
    }

    /// The local part of the account's address.
    fn name(&self) -> String {
        let jid = self.account.session.jid.to_string();
        jid.split('@').next().unwrap_or(&jid).to_string()
    }

    /// The server's host, as a tile names it.
    fn server_label(&self) -> String {
        self.account
            .server
            .as_url()
            .host_str()
            .map_or_else(|| self.account.server.to_string(), str::to_string)
    }
}

/// What a rail tile shows. The rail is rebuilt only when this changes.
#[derive(Clone, PartialEq, Eq)]
struct Tile {
    key: AccountKey,
    name: String,
    server: String,
    status: Status,
    unread: u32,
    mentions: u32,
    selected: bool,
}

#[derive(Default)]
pub struct AccountsState {
    runtimes: RefCell<Vec<Rc<AccountRuntime>>>,
    tick: Cell<u64>,
    rail: RefCell<Vec<Tile>>,
    /// A tile's menu is open: the rail is not rebuilt under it.
    menu_open: Cell<bool>,
}

impl WaddleWindow {
    // ── Lookup ──────────────────────────────────────────────────────────

    pub(super) fn active_key(&self) -> Option<AccountKey> {
        self.imp().account.borrow().as_ref().map(AccountKey::of)
    }

    pub(super) fn all_runtimes(&self) -> Vec<Rc<AccountRuntime>> {
        self.imp().accounts.runtimes.borrow().clone()
    }

    pub(super) fn account_count(&self) -> usize {
        self.imp().accounts.runtimes.borrow().len()
    }

    fn runtime_for(&self, key: &AccountKey) -> Option<Rc<AccountRuntime>> {
        self.imp()
            .accounts
            .runtimes
            .borrow()
            .iter()
            .find(|rt| rt.key == *key)
            .cloned()
    }

    pub(super) fn active_runtime(&self) -> Option<Rc<AccountRuntime>> {
        self.runtime_for(&self.active_key()?)
    }

    /// Whether the window is showing this account.
    pub(super) fn shows(&self, rt: &AccountRuntime) -> bool {
        self.active_key().as_ref() == Some(&rt.key)
    }

    fn next_tick(&self) -> u64 {
        let tick = self.imp().accounts.tick.get().wrapping_add(1);
        self.imp().accounts.tick.set(tick);
        tick
    }

    /// Whether an account stays connected while the window is closed.
    fn keeps_connected(&self, rt: &AccountRuntime) -> bool {
        let first = self
            .imp()
            .accounts
            .runtimes
            .borrow()
            .first()
            .is_some_and(|first| first.key == rt.key);
        rt.settings.borrow().keeps_connected(first)
    }

    fn slots(&self) -> Vec<Slot> {
        self.all_runtimes()
            .iter()
            .map(|rt| Slot {
                key: rt.key.clone(),
                live: rt.standing.get() == Standing::Running,
                touched: rt.touched.get(),
                keep: self.keeps_connected(rt),
            })
            .collect()
    }

    // ── Actions and window-level triggers ───────────────────────────────

    /// Once per window: the switcher's actions, and what closing and
    /// showing the window does to accounts that are not kept connected.
    pub(super) fn setup_accounts(&self) {
        let switch = gio::ActionEntry::builder("switch-account")
            .parameter_type(Some(glib::VariantTy::INT32))
            .activate(|window: &WaddleWindow, _, target| {
                let at = target
                    .and_then(|target| target.get::<i32>())
                    .and_then(|at| usize::try_from(at).ok());
                if let Some(at) = at {
                    window.select_nth_account(at);
                }
            })
            .build();
        let next = gio::ActionEntry::builder("next-account")
            .activate(|window: &WaddleWindow, _, _| window.step_account(true))
            .build();
        let previous = gio::ActionEntry::builder("previous-account")
            .activate(|window: &WaddleWindow, _, _| window.step_account(false))
            .build();
        let add = gio::ActionEntry::builder("add-account")
            .activate(|window: &WaddleWindow, _, _| window.show_sign_in())
            .build();
        let mark_read = gio::ActionEntry::builder("account-mark-read")
            .parameter_type(Some(glib::VariantTy::STRING))
            .activate(|window: &WaddleWindow, _, target| {
                if let Some(key) = account_target(target) {
                    window.mark_account_read(&key);
                }
            })
            .build();
        let sign_out = gio::ActionEntry::builder("account-sign-out")
            .parameter_type(Some(glib::VariantTy::STRING))
            .activate(|window: &WaddleWindow, _, target| {
                if let Some(key) = account_target(target) {
                    let window = window.clone();
                    glib::spawn_future_local(async move { window.sign_out_account(&key).await });
                }
            })
            .build();
        let sign_in = gio::ActionEntry::builder("account-sign-in")
            .parameter_type(Some(glib::VariantTy::STRING))
            .activate(|window: &WaddleWindow, _, target| {
                if let Some(rt) = account_target(target).and_then(|key| window.runtime_for(&key)) {
                    window.begin_sign_in_again(&rt.account.server);
                }
            })
            .build();
        self.add_action_entries([switch, next, previous, add, mark_read, sign_out, sign_in]);

        self.connect_visible_notify(|window| {
            if window.is_visible() {
                window.resume_from_background();
            } else {
                window.pause_in_background();
            }
        });
    }

    fn select_nth_account(&self, at: usize) {
        let key = self
            .imp()
            .accounts
            .runtimes
            .borrow()
            .get(at)
            .map(|rt| rt.key.clone());
        if let Some(key) = key {
            self.select_account(&key, None);
        }
    }

    fn step_account(&self, forward: bool) {
        let order: Vec<AccountKey> = self
            .all_runtimes()
            .iter()
            .map(|rt| rt.key.clone())
            .collect();
        let Some(active) = self.active_key() else {
            return;
        };
        if let Some(next) = accounts::step(&order, &active, forward) {
            self.select_account(&next, None);
        }
    }

    // ── Starting and stopping ───────────────────────────────────────────

    /// Make a runtime for every stored account, start the first ones up to
    /// the cap, and show the one selected last.
    pub(super) fn begin_accounts(&self, stored: Vec<StoredAccount>) {
        let paths = Paths::system();
        let mut registry = paths.load_registry();
        let keyed = stored
            .into_iter()
            .map(|account| (AccountKey::of(&account), account))
            .collect();
        let arranged = registry.arrange(keyed);
        let order: Vec<AccountKey> = arranged.iter().map(|(key, _)| key.clone()).collect();
        let active = registry.active.clone().or_else(|| order.first().cloned());
        let runtimes: Vec<Rc<AccountRuntime>> = arranged
            .into_iter()
            .map(|(key, account)| AccountRuntime::new(account, paths.load_settings(&key)))
            .collect();
        self.imp().accounts.runtimes.replace(runtimes);
        let Some(active) = active else {
            self.show_sign_in();
            return;
        };
        registry.select(&active);
        if let Err(error) = paths.save_registry(&registry) {
            tracing::warn!(%error, "could not save the account order");
        }
        for key in accounts::startup_live(&order, &active) {
            if let Some(rt) = self.runtime_for(&key) {
                self.start_runtime(&rt);
            }
        }
        self.select_account(&active, None);
    }

    /// Connect an account: a new session with its own event stream and a
    /// fresh controller. Nothing else is touched.
    fn start_runtime(&self, rt: &Rc<AccountRuntime>) {
        let transfers = match crate::attachments::Transfers::try_new(rt.account.server.as_url()) {
            Ok(transfers) => transfers,
            Err(error) => {
                tracing::warn!(%error, account = %rt.key, "could not set up HTTP for file sharing");
                rt.standing.set(Standing::Paused);
                self.toast(&format!(
                    "Could not start the session for {}.",
                    rt.account.session.jid
                ));
                return;
            }
        };
        let (session, events) = Session::start(&rt.account, transfers);
        let run = rt.run.get().wrapping_add(1);
        rt.run.set(run);
        rt.session.replace(Some(session));
        rt.standing.set(Standing::Running);
        rt.parked_in_background.set(false);
        {
            let mut controller = rt.controller.borrow_mut();
            *controller = Controller::default();
            if !gio::NetworkMonitor::default().is_network_available() {
                controller.network_changed(false);
            }
        }
        let actions = rt.controller.borrow_mut().start();
        // `Session::start` already made the first attempt.
        self.link_perform(
            rt,
            run,
            actions
                .into_iter()
                .filter(|action| *action != Action::Connect)
                .collect(),
        );

        let window = self.clone();
        let rt = rt.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                if rt.run.get() != run {
                    break;
                }
                window.route(&rt, event).await;
            }
        });
    }

    /// Stop an account's session on purpose. The runtime keeps its data;
    /// the session, when there was one, is returned to disconnect.
    fn halt_runtime(&self, rt: &Rc<AccountRuntime>, standing: Standing) -> Option<Session> {
        rt.run.set(rt.run.get().wrapping_add(1));
        rt.controller.borrow_mut().stop();
        rt.standing.set(standing);
        let session = rt.session.take();
        self.refresh_rail();
        session
    }

    fn halt_in_background(&self, rt: &Rc<AccountRuntime>, standing: Standing) {
        if let Some(session) = self.halt_runtime(rt, standing) {
            glib::spawn_future_local(async move { session.disconnect().await });
        }
    }

    /// An account's session event: its connection first (whichever account
    /// the window shows), then the view or the background bookkeeping.
    async fn route(&self, rt: &Rc<AccountRuntime>, event: SessionEvent) {
        match &event {
            SessionEvent::Connected => rt.controller.borrow_mut().connected(),
            SessionEvent::Disconnected => {
                let actions = rt
                    .controller
                    .borrow_mut()
                    .disconnected(glib::random_double());
                self.link_perform(rt, rt.run.get(), actions);
            }
            SessionEvent::AuthenticationFailed => {
                self.needs_sign_in(rt).await;
                return;
            }
            _ => {}
        }
        if self.shows(rt) {
            let generation = self.imp().generation.get();
            self.handle(event, generation).await;
        } else {
            self.handle_background(rt, event);
        }
        self.refresh_banner();
        self.refresh_rail();
    }

    /// The server rejected this account's session. Only this account stops;
    /// its credential and data stay until the user signs in again or
    /// signs out.
    async fn needs_sign_in(&self, rt: &Rc<AccountRuntime>) {
        if rt.standing.get() == Standing::NeedsSignIn {
            return;
        }
        let shown = self.shows(rt);
        let session = self.halt_runtime(rt, Standing::NeedsSignIn);
        if let Some(session) = session {
            session.disconnect().await;
        }
        let jid = rt.account.session.jid.to_string();
        self.toast(&format!(
            "Your session for {jid} has expired. Sign in again."
        ));
        if shown {
            self.reset_view();
            let imp = self.imp();
            imp.account_status.set_title("Session expired");
            imp.account_status
                .set_description(Some("Sign in again to keep using this account."));
            imp.content_stack.set_visible_child_name("empty");
            if self.account_count() == 1 {
                self.begin_sign_in_again(&rt.account.server);
            }
        }
        self.refresh_rail();
    }

    // ── Selecting ───────────────────────────────────────────────────────

    /// Show an account, starting it first when it is paused. A live account
    /// is not reconnected.
    pub(super) fn select_account(&self, key: &AccountKey, open: Option<String>) {
        let Some(rt) = self.runtime_for(key) else {
            return;
        };
        let same = self.active_key().as_ref() == Some(key);
        if !same && self.call_live() {
            self.toast("Finish the call before switching accounts.");
            return;
        }
        match rt.standing.get() {
            Standing::NeedsSignIn => return self.begin_sign_in_again(&rt.account.server),
            Standing::Paused => {
                if let Some(victim) = accounts::park_for(&self.slots(), key)
                    .and_then(|victim| self.runtime_for(&victim))
                {
                    self.halt_in_background(&victim, Standing::Paused);
                }
                self.start_runtime(&rt);
                if rt.standing.get() != Standing::Running {
                    return;
                }
            }
            Standing::Running => {}
        }
        if !same {
            if let Some(previous) = self.active_runtime() {
                self.leave_account(&previous);
            }
            self.enter_account(&rt);
        }
        rt.touched.set(self.next_tick());
        let paths = Paths::system();
        let mut registry = paths.load_registry();
        registry.select(key);
        if let Err(error) = paths.save_registry(&registry) {
            tracing::warn!(%error, "could not save the selected account");
        }
        if let Some(open) = open {
            self.open_conversation(&open);
        }
        self.refresh_rail();
    }

    /// A notification's default action: show that conversation of that
    /// account.
    pub fn open_account_conversation(&self, account: &AccountKey, key: &str) {
        self.present();
        self.select_account(account, Some(key.to_string()));
    }

    /// Put the window's view away, keeping what the account needs to come
    /// back quickly and to keep its badges while it is in the background.
    fn leave_account(&self, rt: &Rc<AccountRuntime>) {
        let imp = self.imp();
        let counts: Vec<(String, u32)> = imp
            .unread
            .borrow()
            .iter()
            .map(|(key, count)| (key.clone(), *count))
            .collect();
        rt.unread.replace(Unread::snapshot(counts));
        rt.notifications
            .replace(std::mem::take(&mut *imp.notifications.borrow_mut()));
        rt.known.replace(imp.conversations.take());
        rt.marks.replace(imp.link.marks.take());
        rt.draft.replace(imp.composer_entry.text());
        self.reset_view();
        imp.composer_entry.set_text("");
        imp.account.replace(None);
    }

    /// Show an account that already has a session (or is starting one).
    fn enter_account(&self, rt: &Rc<AccountRuntime>) {
        let imp = self.imp();
        let account = rt.account.clone();
        let jid = account.session.jid.to_string();
        let name = jid.split('@').next().unwrap_or(&jid);
        avatar::set_name(&imp.account_avatar, name);
        imp.account_name.set_label(name);
        imp.account_label.set_label(&jid);
        imp.account.replace(Some(account));
        imp.profile.reset();
        imp.generation.set(imp.generation.get().wrapping_add(1));
        let generation = imp.generation.get();
        imp.connected.set(false);
        self.clear_membership();
        self.clear_directory_search();

        // What the account held when it was last shown, so the sidebar is
        // there at once. The connection's bootstrap replaces it.
        imp.conversations.replace(rt.known.take());
        imp.unread.replace(rt.unread.borrow().counts().clone());
        {
            let mut notifications = imp.notifications.borrow_mut();
            *notifications = rt.notifications.take();
            notifications.set_rooms_mentions_only(crate::settings::get().rooms_mentions_only);
        }
        imp.link.marks.replace(rt.marks.take());
        imp.composer_entry.set_text(&rt.draft.take());

        imp.stack.set_visible_child_name("shell");
        imp.account_status.set_title("Connecting…");
        imp.account_status.set_description(None);
        imp.content_stack.set_visible_child_name("empty");
        self.render_conversations();

        let session = rt.session.borrow().clone();
        if let Some(session) = session {
            imp.session.replace(Some(session.clone()));
            self.begin_calls(&session, generation);
            self.link_load_outbox();
            self.refresh_banner();
            if rt.controller.borrow().is_online() {
                self.view_connected(generation);
            }
        }
        self.refresh_account_row();
    }

    // ── Adding and removing ─────────────────────────────────────────────

    /// A sign-in finished: add the account (or renew the one it replaces)
    /// and show it.
    pub(super) fn add_signed_in(&self, mut account: StoredAccount) {
        let key = AccountKey::of(&account);
        let paths = Paths::system();
        let existing = self.runtime_for(&key);
        if let Some(old) = &existing {
            // The same install keeps its resource for the account (no
            // ghost room occupants).
            account.resource = old.account.resource.clone();
            if self.shows(old) {
                self.leave_account(old);
            }
            self.halt_in_background(old, Standing::Paused);
        }
        let fresh = AccountRuntime::new(account, paths.load_settings(&key));
        {
            let mut runtimes = self.imp().accounts.runtimes.borrow_mut();
            match runtimes.iter().position(|rt| rt.key == key) {
                Some(at) => runtimes[at] = fresh,
                None => runtimes.push(fresh),
            }
        }
        let mut registry = paths.load_registry();
        registry.add(&key);
        if let Err(error) = paths.save_registry(&registry) {
            tracing::warn!(%error, "could not save the account order");
        }
        self.select_account(&key, None);
    }

    /// Cancel or finish the sign-in steps: back to the accounts.
    pub(super) fn leave_sign_in(&self) {
        if self.active_key().is_some() {
            self.imp().stack.set_visible_child_name("shell");
        }
    }

    /// Sign out of one account: its session stops, its credential and
    /// its files go, and every other account carries on.
    pub(super) async fn sign_out_account(&self, key: &AccountKey) {
        let Some(rt) = self.runtime_for(key) else {
            return;
        };
        let was_shown = self.shows(&rt);
        self.withdraw_shown(&rt);
        self.imp()
            .accounts
            .runtimes
            .borrow_mut()
            .retain(|held| held.key != *key);
        let session = self.halt_runtime(&rt, Standing::Paused);
        if let Some(session) = session {
            session.disconnect().await;
        }
        let account = rt.account.clone();
        let removed = runtime::spawn(async move {
            let store = CredentialStore::open().await?;
            store.remove(&account).await
        })
        .await;
        if let Ok(Err(error)) = removed {
            tracing::warn!(%error, "could not remove the stored session");
            self.toast(&error.to_string());
        }
        let paths = Paths::system();
        paths.wipe(key);
        let mut registry = paths.load_registry();
        registry.remove(key);
        if let Err(error) = paths.save_registry(&registry) {
            tracing::warn!(%error, "could not save the account order");
        }
        if was_shown {
            self.reset_view();
            self.imp().account.replace(None);
            let next = registry
                .active
                .clone()
                .filter(|next| self.runtime_for(next).is_some())
                .or_else(|| self.all_runtimes().first().map(|rt| rt.key.clone()));
            match next {
                Some(next) => self.select_account(&next, None),
                None => self.show_sign_in(),
            }
        }
        self.refresh_rail();
    }

    // ── Policy: the window closed or shown ──────────────────────────────

    /// The window was closed (it hides, and keeps running for
    /// notifications): accounts the user did not ask to keep connected
    /// disconnect.
    fn pause_in_background(&self) {
        for key in accounts::background_parks(&self.slots()) {
            if let Some(rt) = self.runtime_for(&key) {
                rt.parked_in_background.set(true);
                self.halt_in_background(&rt, Standing::Paused);
            }
        }
    }

    /// The window is shown again: reconnect what closing it paused.
    fn resume_from_background(&self) {
        for rt in self.all_runtimes() {
            if !rt.parked_in_background.replace(false) {
                continue;
            }
            self.start_runtime(&rt);
            if rt.standing.get() == Standing::Running && self.shows(&rt) {
                self.leave_account(&rt);
                self.enter_account(&rt);
            }
        }
        self.refresh_rail();
    }

    /// Preferences: keep an account connected while the window is closed.
    pub(super) fn set_stay_connected(&self, key: &AccountKey, on: bool) {
        let Some(rt) = self.runtime_for(key) else {
            return;
        };
        rt.settings.borrow_mut().stay_connected = Some(on);
        let settings = rt.settings.borrow().clone();
        if let Err(error) = Paths::system().save_settings(key, &settings) {
            tracing::warn!(%error, "could not save the account setting");
        }
    }

    // ── Accounts that are not shown ─────────────────────────────────────

    /// What a background account's own events change: its connection (the
    /// controller is already told), its unread counts and notifications.
    fn handle_background(&self, rt: &Rc<AccountRuntime>, event: SessionEvent) {
        match event {
            SessionEvent::Connected => self.bootstrap_background(rt),
            SessionEvent::Message(message) => self.background_message(rt, *message),
            SessionEvent::Inbox(entry) => {
                let thread = entry
                    .thread_id
                    .clone()
                    .map(|id| Thread { id, parent: None });
                let key = threads::conversation_key(&entry.partner, thread.as_ref());
                rt.unread.borrow_mut().set(&key, entry.unread);
                self.withdraw_background_read(rt);
            }
            // Calls ring only for the account on screen (a gap, see
            // FEATURE_PARITY.md).
            SessionEvent::Call(_) => {
                tracing::debug!(account = %rt.key, "call event for an account that is not shown");
            }
            _ => {}
        }
    }

    /// After a background account connects: rooms to join, unread counts
    /// and notification modes, so its tile and notifications are right
    /// without it being shown.
    fn bootstrap_background(&self, rt: &Rc<AccountRuntime>) {
        let Some(session) = rt.session.borrow().clone() else {
            return;
        };
        let (window, rt, run) = (self.clone(), rt.clone(), rt.run.get());
        glib::spawn_future_local(async move {
            let ((rooms, members_only, _), inbox, (bookmarks, directs)) =
                tokio::join!(session.rooms(), session.inbox(), session.notify_bookmarks());
            // Shown meanwhile: the view's own bootstrap covers it.
            if rt.run.get() != run || window.shows(&rt) {
                return;
            }
            for room in rooms.iter().filter(|room| room.autojoin) {
                session.join(room);
            }
            let mut known = rooms;
            for direct in session::direct_from(&inbox) {
                if !known.iter().any(|held| held.jid == direct.jid) {
                    known.push(direct);
                }
            }
            rt.known.replace(known);
            {
                let mut notifications = rt.notifications.borrow_mut();
                notifications.set_rooms_mentions_only(crate::settings::get().rooms_mentions_only);
                notifications.load(&bookmarks, &directs, members_only);
            }
            let counts = inbox.iter().map(|entry| {
                let thread = entry
                    .thread_id
                    .clone()
                    .map(|id| Thread { id, parent: None });
                (
                    threads::conversation_key(&entry.partner, thread.as_ref()),
                    entry.unread,
                )
            });
            rt.unread.replace(Unread::snapshot(counts));
            window.withdraw_background_read(&rt);
            window.refresh_rail();
        });
    }

    /// A live message for an account that is not shown: count it and, when
    /// its conversation's mode says so, announce it.
    fn background_message(
        &self,
        rt: &Rc<AccountRuntime>,
        message: waddle_xmpp_client_ffi::WaddleMessage,
    ) {
        let Some(me) = rt
            .session
            .borrow()
            .as_ref()
            .map(|session| session.me.clone())
        else {
            return;
        };
        if crate::read_sync::is_receipt_only(&message)
            || crate::typing::is_state_only(&message)
            || crate::session_tools::pin_update(&message, &me).is_some()
        {
            return;
        }
        let Some(arrival) = session::arrival(message, &me) else {
            return;
        };
        // A message held while away is already in the inbox's count.
        if arrival.delayed
            || arrival.message.own
            || super::conversation::is_fastening(&arrival.message)
        {
            return;
        }
        let base = rt
            .known
            .borrow()
            .iter()
            .find(|held| held.jid == arrival.conversation && held.thread.is_none())
            .cloned()
            .or_else(|| {
                (arrival.kind == Kind::Direct)
                    .then(|| session::direct_conversation(&arrival.conversation))
                    .flatten()
            });
        let Some(base) = base else {
            return;
        };
        let destination = Conversation {
            thread: arrival.thread.clone(),
            ..base.clone()
        };
        let key = destination.key();
        rt.unread.borrow_mut().arrival(&key, arrival.mentions_me);
        let sender = arrival.message.sender.clone();
        let body = arrival
            .message
            .body
            .clone()
            .filter(|body| !body.is_empty())
            .or_else(|| {
                (!arrival.message.attachments.is_empty()).then(|| "Sent a file".to_string())
            });
        let session = rt.session.borrow().clone();
        let body = body.map(|body| {
            super::notifications::notification_text(
                session.as_ref(),
                &arrival.conversation,
                &arrival.message,
                &body,
            )
        });
        if let Some(body) = body {
            if crate::settings::get().notifications
                && rt.notifications.borrow().wants(
                    destination.kind,
                    &destination.jid,
                    arrival.mentions_me,
                )
            {
                self.post_notification(&rt.account, &destination, &base.name, &sender, &body);
                rt.notifications.borrow_mut().shown(&key);
            }
        }
        self.refresh_rail();
    }

    /// Withdraw a background account's notifications for conversations
    /// that are read (here or on another device).
    fn withdraw_background_read(&self, rt: &Rc<AccountRuntime>) {
        let read = {
            let unread = rt.unread.borrow();
            rt.notifications
                .borrow_mut()
                .take_read(|key| unread.has(key))
        };
        if let Some(app) = self.application() {
            for key in read {
                app.withdraw_notification(&notification_id(&rt.key, &key));
            }
        }
    }

    /// The account's shown notifications, withdrawn and forgotten.
    fn withdraw_shown(&self, rt: &Rc<AccountRuntime>) {
        let shown = if self.shows(rt) {
            self.imp().notifications.borrow_mut().take_shown()
        } else {
            rt.notifications.borrow_mut().take_shown()
        };
        if let Some(app) = self.application() {
            for key in shown {
                app.withdraw_notification(&notification_id(&rt.key, &key));
            }
        }
    }

    /// Notifications are turned off: no account's stay on screen.
    pub(super) fn withdraw_background_notifications(&self) {
        for rt in self.all_runtimes() {
            if !self.shows(&rt) {
                self.withdraw_shown(&rt);
            }
        }
    }

    /// A notification's "Mark as Read" for an account that is not shown.
    pub(super) fn mark_background_read(&self, account: &AccountKey, key: &str) {
        let Some(rt) = self.runtime_for(account) else {
            return;
        };
        rt.unread.borrow_mut().read(key);
        rt.notifications.borrow_mut().dismissed(key);
        if let Some(app) = self.application() {
            app.withdraw_notification(&notification_id(account, key));
        }
        let session = rt.session.borrow().clone();
        if let Some(session) = session {
            session.mark_read(&conversation_for(&rt, key));
        }
        self.refresh_rail();
    }

    /// The tile menu's "Mark All Read".
    fn mark_account_read(&self, key: &AccountKey) {
        let Some(rt) = self.runtime_for(key) else {
            return;
        };
        if self.shows(&rt) {
            self.mark_all_inbox_read();
            return;
        }
        let keys: Vec<String> = rt.unread.borrow().counts().keys().cloned().collect();
        for conversation in keys {
            self.mark_background_read(key, &conversation);
        }
    }

    // ── The rail ────────────────────────────────────────────────────────

    /// Redraw the switcher if anything it shows changed. Hidden with one
    /// account (identical to a single-account app), and shown at two, or
    /// when an account needs signing in again.
    pub(super) fn refresh_rail(&self) {
        let imp = self.imp();
        let runtimes = self.all_runtimes();
        let active = self.active_key();
        let tiles: Vec<Tile> = runtimes
            .iter()
            .map(|rt| {
                let selected = active.as_ref() == Some(&rt.key);
                let (unread, mentions) = if selected {
                    let total = imp
                        .unread
                        .borrow()
                        .values()
                        .fold(0u32, |sum, count| sum.saturating_add(*count));
                    (total, 0)
                } else {
                    let held = rt.unread.borrow();
                    (held.total(), held.mentions())
                };
                Tile {
                    key: rt.key.clone(),
                    name: rt.name(),
                    server: rt.server_label(),
                    status: rt.status(),
                    unread,
                    mentions,
                    selected,
                }
            })
            .collect();
        let attention = tiles.iter().any(|tile| tile.status == Status::NeedsSignIn);
        imp.account_rail
            .set_visible(tiles.len() >= 2 || (attention && !tiles.is_empty()));
        if *imp.accounts.rail.borrow() == tiles || imp.accounts.menu_open.get() {
            return;
        }
        while let Some(child) = imp.account_tiles.first_child() {
            imp.account_tiles.remove(&child);
        }
        for tile in &tiles {
            imp.account_tiles.append(&self.tile_widget(tile));
        }
        imp.accounts.rail.replace(tiles);
    }

    fn tile_widget(&self, tile: &Tile) -> gtk::Widget {
        let image = adw::Avatar::new(40, Some(&tile.server), true);
        avatar::set_name(&image, &tile.server);
        let button = gtk::Button::builder().child(&image).build();
        for class in ["flat", "account-tile", tile.status.css_class()] {
            button.add_css_class(class);
        }
        if tile.selected {
            button.add_css_class("account-selected");
        }
        let description = describe(
            &tile.name,
            &tile.server,
            tile.status,
            tile.unread,
            tile.mentions,
        );
        button.set_tooltip_text(Some(&description));
        a11y::label(&button, &description);

        let (window, key) = (self.downgrade(), tile.key.clone());
        button.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.select_account(&key, None);
            }
        });
        for gesture in tile_menu_gestures() {
            let (window, key, status) = (self.downgrade(), tile.key.clone(), tile.status);
            let target = button.downgrade();
            gesture.connect(move |x, y| {
                if let (Some(window), Some(button)) = (window.upgrade(), target.upgrade()) {
                    window.show_tile_menu(&button, &key, status, x, y);
                }
            });
            button.add_controller(gesture.controller());
        }

        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&button));
        if let Some(text) = badge(tile.unread) {
            let count = gtk::Label::builder()
                .label(text)
                .halign(gtk::Align::End)
                .valign(gtk::Align::Start)
                .can_target(false)
                .build();
            count.add_css_class("unread-badge");
            if tile.mentions > 0 {
                count.add_css_class("account-mentioned");
            }
            overlay.add_overlay(&count);
        }
        overlay.upcast()
    }

    /// Right-click or long-press on a tile: the account's menu.
    fn show_tile_menu(
        &self,
        button: &gtk::Button,
        key: &AccountKey,
        status: Status,
        x: f64,
        y: f64,
    ) {
        let menu = gio::Menu::new();
        let target = key.as_str().to_variant();
        let add = |label: &str, action: &str| {
            let item = gio::MenuItem::new(Some(label), None);
            item.set_action_and_target_value(Some(action), Some(&target));
            menu.append_item(&item);
        };
        if status == Status::NeedsSignIn {
            add("Sign In Again", "win.account-sign-in");
        } else {
            add("Mark All Read", "win.account-mark-read");
        }
        add("Sign Out", "win.account-sign-out");

        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(button);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        let imp = self.imp();
        imp.accounts.menu_open.set(true);
        let window = self.downgrade();
        popover.connect_closed(move |popover| {
            let (popover, window) = (popover.clone(), window.clone());
            glib::idle_add_local_once(move || {
                popover.unparent();
                if let Some(window) = window.upgrade() {
                    window.imp().accounts.menu_open.set(false);
                    window.refresh_rail();
                }
            });
        });
        popover.popup();
    }

    /// The account rows of Preferences: every account with its state.
    pub(super) fn account_summaries(&self) -> Vec<AccountSummary> {
        let active = self.active_key();
        self.all_runtimes()
            .iter()
            .map(|rt| AccountSummary {
                key: rt.key.clone(),
                jid: rt.account.session.jid.to_string(),
                server: rt.account.server.to_string(),
                name: rt.name(),
                status: rt.status(),
                selected: active.as_ref() == Some(&rt.key),
                stays_connected: self.keeps_connected(rt),
            })
            .collect()
    }
}

/// One account as Preferences lists it.
pub(super) struct AccountSummary {
    pub key: AccountKey,
    pub jid: String,
    pub server: String,
    pub name: String,
    pub status: Status,
    pub selected: bool,
    pub stays_connected: bool,
}

/// An account key carried by a window action's string target.
fn account_target(target: Option<&glib::Variant>) -> Option<AccountKey> {
    AccountKey::parse(&target?.get::<String>()?)
}

/// A conversation to mark read, from its key, for an account whose
/// conversations the window is not holding.
fn conversation_for(rt: &AccountRuntime, key: &str) -> Conversation {
    let (jid, thread) = match key.split_once('\n') {
        Some((jid, id)) => (
            jid,
            Some(Thread {
                id: id.to_string(),
                parent: None,
            }),
        ),
        None => (key, None),
    };
    rt.known
        .borrow()
        .iter()
        .find(|held| held.jid == jid)
        .map(|held| Conversation {
            thread: thread.clone(),
            ..held.clone()
        })
        .unwrap_or_else(|| Conversation {
            jid: jid.to_string(),
            name: jid.to_string(),
            kind: Kind::Room,
            autojoin: false,
            flavor: Flavor::Plain,
            thread,
        })
}

/// Right-click and long-press, both opening a tile's menu at the pointer.
enum MenuGesture {
    Click(gtk::GestureClick),
    Press(gtk::GestureLongPress),
}

impl MenuGesture {
    fn connect(&self, open: impl Fn(f64, f64) + 'static) {
        match self {
            Self::Click(click) => {
                click.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    open(x, y);
                });
            }
            Self::Press(press) => {
                press.connect_pressed(move |gesture, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    open(x, y);
                });
            }
        }
    }

    fn controller(&self) -> gtk::EventController {
        match self {
            Self::Click(click) => click.clone().upcast(),
            Self::Press(press) => press.clone().upcast(),
        }
    }
}

fn tile_menu_gestures() -> [MenuGesture; 2] {
    [
        MenuGesture::Click(
            gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .build(),
        ),
        MenuGesture::Press(gtk::GestureLongPress::new()),
    ]
}
