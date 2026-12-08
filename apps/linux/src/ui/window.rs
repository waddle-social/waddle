use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use adw::prelude::{ActionRowExt, EditableExt, IsA, ListBoxRowExt, WidgetExt};
use adw::subclass::prelude::{
    AdwApplicationWindowImpl, ApplicationWindowImpl, CompositeTemplateClass,
    CompositeTemplateInitializingExt, CompositeTemplateInstanceCallbacksClass, ObjectImpl,
    ObjectImplExt, ObjectSubclass, ObjectSubclassExt, ObjectSubclassIsExt, TemplateChild,
    WidgetClassExt, WidgetImpl, WindowImpl,
};
use gtk::{gio, glib};

use crate::auth::device::{
    DeviceAuthClient, DeviceAuthError, DeviceAuthorization, Provider, ServerUrl,
};
use crate::auth::store::{CredentialStore, StoredAccount};
use crate::composer::Suggestion;
use crate::runtime;
use crate::session::{Conversation, Session};
use waddle_client_session::Timeline;

use super::actions::Compose;
use super::directory::DirectorySearch;
use super::membership::{Membership, OutboundSends};

mod imp {
    #[cfg_attr(
        not(test),
        expect(
            clippy::wildcard_imports,
            reason = "inline subclass parent imports are an explicit Rust style exception"
        )
    )]
    use super::*;

    #[derive(Default, gtk::CompositeTemplate)]
    #[template(file = "data/ui/window.blp")]
    pub struct WaddleWindow {
        #[template_child]
        pub toast_overlay: TemplateChild<adw::ToastOverlay>,
        #[template_child]
        pub stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub server_entry: TemplateChild<adw::EntryRow>,
        #[template_child]
        pub server_continue: TemplateChild<gtk::Button>,
        #[template_child]
        pub providers_status: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub provider_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub user_code_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub account_status: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub account_rail: TemplateChild<gtk::Box>,
        #[template_child]
        pub account_tiles: TemplateChild<gtk::Box>,
        #[template_child]
        pub cancel_add: TemplateChild<gtk::Button>,
        #[template_child]
        pub account_avatar: TemplateChild<adw::Avatar>,
        #[template_child]
        pub account_name: TemplateChild<gtk::Label>,
        #[template_child]
        pub account_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub split_view: TemplateChild<adw::NavigationSplitView>,
        #[template_child]
        pub room_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub server_switcher: TemplateChild<gtk::Box>,
        #[template_child]
        pub inbox_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub admin_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub admin_page: TemplateChild<gtk::Box>,
        #[template_child]
        pub inbox_cards: TemplateChild<gtk::Box>,
        #[template_child]
        pub inbox_mark_all: TemplateChild<gtk::Button>,
        #[template_child]
        pub calendar_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub calendar_page: TemplateChild<gtk::Box>,
        #[template_child]
        pub room_page: TemplateChild<adw::NavigationPage>,
        #[template_child]
        pub room_title: TemplateChild<adw::WindowTitle>,
        #[template_child]
        pub thread_back: TemplateChild<gtk::Button>,
        #[template_child]
        pub thread_context: TemplateChild<gtk::Box>,
        #[template_child]
        pub load_earlier: TemplateChild<gtk::Button>,
        #[template_child]
        pub notify_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub call_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub details_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub content_stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub timeline_scroller: TemplateChild<gtk::ScrolledWindow>,
        #[template_child]
        pub timeline_view: TemplateChild<gtk::ListView>,
        #[template_child]
        pub pins_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub search_button: TemplateChild<gtk::ToggleButton>,
        #[template_child]
        pub search_bar: TemplateChild<gtk::SearchBar>,
        #[template_child]
        pub search_entry: TemplateChild<gtk::SearchEntry>,
        #[template_child]
        pub search_results_scroller: TemplateChild<gtk::ScrolledWindow>,
        #[template_child]
        pub search_results: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub composer: TemplateChild<gtk::Box>,
        #[template_child]
        pub composer_entry: TemplateChild<gtk::TextView>,
        #[template_child]
        pub composer_placeholder: TemplateChild<gtk::Label>,
        #[template_child]
        pub format_bar: TemplateChild<gtk::Box>,
        #[template_child]
        pub format_toggle: TemplateChild<gtk::ToggleButton>,
        #[template_child]
        pub composer_context: TemplateChild<gtk::Box>,
        #[template_child]
        pub composer_context_label: TemplateChild<gtk::Label>,

        pub auth_client: RefCell<Option<DeviceAuthClient>>,
        pub providers: RefCell<Vec<Provider>>,
        pub authorization: RefCell<Option<DeviceAuthorization>>,
        /// The selected account (see ui/accounts.rs for the others).
        pub account: RefCell<Option<StoredAccount>>,
        /// Each account's GIF proxy origin, by (server, JID), once its
        /// session has named it (see `gifs::session_proxy_origin`).
        pub gif_origins: RefCell<HashMap<(String, String), url::Url>>,
        /// Every account's runtime: its session, connection and badges.
        pub accounts: crate::ui::accounts::AccountsState,
        /// Bumped whenever a sign-in attempt is abandoned, so a poll that
        /// completes late cannot sign in a flow the user cancelled.
        pub attempt: Cell<u64>,

        // The signed-in session (see ui/conversation.rs).
        pub session: RefCell<Option<Session>>,
        /// Bumped on sign-out so events from an old session are ignored.
        pub generation: Cell<u64>,
        /// Bumped on every `Connected` and `Disconnected` so a spawned
        /// bootstrap from an earlier connection cannot overwrite a reconnect.
        pub connect_epoch: Cell<u64>,
        pub connected: Cell<bool>,
        pub membership: RefCell<Membership>,
        pub outbound: RefCell<OutboundSends>,
        /// XEP-0055 lookups for mentioning people not in a room.
        pub directory_search: RefCell<DirectorySearch>,
        /// Reconnecting, the unsent queue, typing and read markers (see
        /// ui/connection.rs).
        pub link: crate::ui::connection::LinkState,
        /// Rooms in catalogue order, then DMs.
        pub conversations: RefCell<Vec<Conversation>>,
        pub unread: RefCell<HashMap<String, u32>>,
        /// XEP-0492 modes and the desktop notifications on screen.
        pub notifications: RefCell<crate::notify::Notifications>,
        /// Conversation keys whose unread count was modified by live events
        /// since the current connection's bootstrap started.
        pub live_unread_keys: RefCell<HashSet<String>>,
        /// One timeline per conversation, by bare JID.
        pub timelines: RefCell<HashMap<String, Timeline>>,
        /// Original messages retained as context when opening an implicit-root thread.
        pub thread_roots:
            RefCell<HashMap<(String, String), waddle_client_session::IncomingMessage>>,
        pub thread_updates: RefCell<HashMap<String, crate::thread_updates::ThreadUpdates>>,
        /// The open conversation's bare JID.
        pub current: RefCell<Option<String>>,
        /// A conversation asked for (from a notification) before the
        /// session had loaded it.
        pub pending_open: RefCell<Option<String>>,
        /// Conversations to mark read on the server shortly.
        pub read_pending: RefCell<HashSet<String>>,
        pub compose: RefCell<Compose>,
        /// What the composer's popover offers, in its order.
        pub suggestions: RefCell<Vec<Suggestion>>,
        pub suggestion_popover: RefCell<Option<(gtk::Popover, gtk::ListBox)>>,
        /// The server's XEP-0050 extension commands (see ui/commands.rs).
        pub extension_commands: RefCell<Vec<waddle_xmpp_client_ffi::WaddleExtensionCommand>>,
        /// Presence, pictures and profiles (see ui/identity.rs).
        pub profile: crate::ui::identity::ProfileState,
        /// Shared images by URL: loading (`None`), shown, or failed.
        pub images: RefCell<crate::ui::images::ImageCache>,
        /// Files are uploading; the composer waits.
        pub uploading: Cell<bool>,
        /// Conversations with a history page in flight.
        pub loading_history: RefCell<HashSet<String>>,
        pub rows: RefCell<Option<gio::ListStore>>,
        /// Pins, search and jumps (see ui/message_tools.rs).
        pub tools: RefCell<crate::ui::message_tools::ToolsState>,
        /// The Spaces followed on other servers (see ui/remote_servers.rs).
        pub remote: RefCell<crate::ui::remote_servers::RemoteState>,
        /// Room rosters and the account's standing (see ui/rooms.rs).
        pub rooms: RefCell<crate::ui::rooms::RoomsState>,
        /// The unread overview (see ui/inbox.rs).
        pub inbox: RefCell<crate::ui::inbox::InboxState>,
        /// The call slot, its media and window (see ui/calls.rs).
        pub calls: RefCell<crate::ui::calls::CallsState>,
        /// The community feed and stories (see ui/feed.rs).
        pub feed: RefCell<crate::ui::feed::FeedState>,
        /// Community events (see ui/events.rs).
        pub calendar: RefCell<crate::ui::events::CalendarState>,
        /// The owner-only admin console (see ui/admin.rs).
        pub admin: RefCell<crate::ui::admin::AdminState>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for WaddleWindow {
        const NAME: &'static str = "WaddleWindow";
        type Type = super::WaddleWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
            klass.bind_template_instance_callbacks();
            // Signs the selected account out.
            klass.install_action_async("win.sign-out", None, |window, _, _| async move {
                if let Some(key) = window.active_key() {
                    window.sign_out_account(&key).await;
                }
            });
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for WaddleWindow {
        fn constructed(&self) {
            self.parent_constructed();
            let window = self.obj().clone();
            window.setup_timeline();
            window.setup_inbox();
            window.setup_feed();
            window.setup_calendar();
            window.setup_admin();
            window.setup_accounts();
            glib::spawn_future_local(async move { window.restore().await });
        }

        fn dispose(&self) {
            if let Some((popover, _)) = self.suggestion_popover.take() {
                popover.unparent();
            }
        }
    }

    impl WidgetImpl for WaddleWindow {}
    impl WindowImpl for WaddleWindow {}
    impl ApplicationWindowImpl for WaddleWindow {}
    impl AdwApplicationWindowImpl for WaddleWindow {}
}

glib::wrapper! {
    pub struct WaddleWindow(ObjectSubclass<imp::WaddleWindow>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
            gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

#[gtk::template_callbacks]
impl WaddleWindow {
    pub fn new(app: &impl IsA<gtk::Application>) -> Self {
        glib::Object::builder().property("application", app).build()
    }

    #[template_callback]
    fn on_server_continue(&self) {
        let imp = self.imp();
        let input = imp.server_entry.text().to_string();
        let http = match http_client() {
            Ok(http) => http,
            Err(error) => return self.toast(&error.to_string()),
        };
        imp.server_continue.set_sensitive(false);
        let window = self.clone();
        glib::spawn_future_local(async move {
            let result = runtime::spawn(async move {
                let server = ServerUrl::discover(&http, &input).await?;
                let client = DeviceAuthClient::new(http, server);
                let providers = client.providers().await?;
                Ok::<_, DeviceAuthError>((client, providers))
            })
            .await;
            window.imp().server_continue.set_sensitive(true);
            match result {
                Ok(Ok((_, providers))) if providers.is_empty() => {
                    window.toast("This server offers no way to sign in.")
                }
                Ok(Ok((client, providers))) => window.show_providers(client, providers),
                Ok(Err(error)) => window.toast(&error.to_string()),
                Err(_) => window.toast("Sign-in stopped unexpectedly."),
            }
        });
    }

    #[template_callback]
    fn on_back_to_server(&self) {
        self.show_sign_in();
    }

    /// Cancel adding an account: back to the accounts already signed in.
    #[template_callback]
    fn on_cancel_add(&self) {
        let imp = self.imp();
        imp.attempt.set(imp.attempt.get().wrapping_add(1));
        imp.authorization.replace(None);
        self.leave_sign_in();
    }

    #[template_callback]
    fn on_add_account(&self) {
        self.show_sign_in();
    }

    #[template_callback]
    fn on_provider_activated(&self, row: &gtk::ListBoxRow) {
        let imp = self.imp();
        let Ok(index) = usize::try_from(row.index()) else {
            return;
        };
        let (Some(provider), Some(client)) = (
            imp.providers.borrow().get(index).cloned(),
            imp.auth_client.borrow().clone(),
        ) else {
            return;
        };
        imp.attempt.set(imp.attempt.get().wrapping_add(1));
        let attempt = imp.attempt.get();
        let window = self.clone();
        glib::spawn_future_local(async move {
            let starter = client.clone();
            let started = runtime::spawn(async move { starter.start(&provider).await }).await;
            let authorization = match started {
                Ok(Ok(authorization)) => authorization,
                Ok(Err(error)) => return window.toast(&error.to_string()),
                Err(_) => return window.toast("Sign-in stopped unexpectedly."),
            };
            if window.imp().attempt.get() != attempt {
                return;
            }
            window.show_code(&authorization);

            let poller = client.clone();
            let pending = authorization.clone();
            let approved =
                runtime::spawn(async move { poller.wait_for_approval(&pending).await }).await;
            if window.imp().attempt.get() != attempt {
                return;
            }
            match approved {
                Ok(Ok(session)) => {
                    let account = StoredAccount::new(client.server().clone(), session);
                    window.save_and_enter(account).await;
                }
                Ok(Err(error)) => {
                    window.toast(&error.to_string());
                    window.imp().stack.set_visible_child_name("server");
                }
                Err(_) => window.toast("Sign-in stopped unexpectedly."),
            }
        });
    }

    #[template_callback]
    fn on_room_activated(&self, row: &gtk::ListBoxRow) {
        if let Some(conversation) = self.conversation_at(row.index()) {
            self.open_conversation(&conversation.key());
        }
    }

    #[template_callback]
    fn on_inbox_activated(&self, row: &gtk::ListBoxRow) {
        if self.is_feed_row(row) {
            self.show_feed();
        } else {
            self.show_inbox();
        }
    }

    #[template_callback]
    fn on_calendar_activated(&self) {
        self.show_calendar();
    }

    #[template_callback]
    fn on_admin_activated(&self) {
        self.show_admin();
    }

    #[template_callback]
    fn on_inbox_mark_all(&self) {
        self.mark_all_inbox_read();
    }

    #[template_callback]
    fn on_thread_back(&self) {
        if let Some(conversation) = self.current_conversation() {
            self.open_conversation(&conversation.jid);
        }
    }

    #[template_callback]
    fn on_load_earlier(&self) {
        self.load_older();
    }

    #[template_callback]
    fn on_cancel_compose(&self) {
        self.cancel_compose();
    }

    #[template_callback]
    fn on_attach(&self) {
        self.show_plus_menu();
    }

    #[template_callback]
    fn on_toggle_format(&self) {
        use gtk::prelude::ToggleButtonExt;
        self.show_format_bar(self.imp().format_toggle.is_active());
    }

    #[template_callback]
    fn on_send(&self) {
        self.send_current();
    }

    #[template_callback]
    fn on_account(&self) {
        self.open_profile();
    }

    #[template_callback]
    fn on_people(&self) {
        self.open_people();
    }

    #[template_callback]
    fn on_open_verification(&self) {
        if let Some(authorization) = self.imp().authorization.borrow().as_ref() {
            self.open_verification(authorization);
        }
    }

    /// Start every stored account (up to the live cap) and show the one
    /// selected last, or the sign-in steps when there is none.
    async fn restore(&self) {
        let stored = runtime::spawn(async {
            let store = CredentialStore::open().await?;
            store.accounts().await
        })
        .await;
        match stored {
            Ok(Ok(accounts)) if !accounts.is_empty() => self.begin_accounts(accounts),
            Ok(Ok(_)) => self.imp().stack.set_visible_child_name("server"),
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not read stored accounts");
                self.toast(&error.to_string());
                self.imp().stack.set_visible_child_name("server");
            }
            Err(_) => self.imp().stack.set_visible_child_name("server"),
        }
    }

    /// The sign-in steps, from the server address. With accounts already
    /// signed in they stay connected behind it, and Cancel returns to them.
    pub(super) fn show_sign_in(&self) {
        let imp = self.imp();
        imp.attempt.set(imp.attempt.get().wrapping_add(1));
        imp.authorization.replace(None);
        imp.cancel_add.set_visible(self.account_count() > 0);
        imp.stack.set_visible_child_name("server");
    }

    /// Sign in again to an account the server rejected: the same steps,
    /// with its server already entered.
    pub(super) fn begin_sign_in_again(&self, server: &ServerUrl) {
        self.imp().server_entry.set_text(&server.to_string());
        self.show_sign_in();
        self.on_server_continue();
    }

    fn show_providers(&self, client: DeviceAuthClient, providers: Vec<Provider>) {
        let imp = self.imp();
        while let Some(row) = imp.provider_list.first_child() {
            imp.provider_list.remove(&row);
        }
        for provider in &providers {
            let row = adw::ActionRow::builder()
                .title(provider.display_name.as_str())
                .activatable(true)
                .build();
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            imp.provider_list.append(&row);
        }
        imp.providers_status
            .set_description(Some(&format!("Signing in to {}", client.server())));
        imp.providers.replace(providers);
        imp.auth_client.replace(Some(client));
        imp.stack.set_visible_child_name("providers");
    }

    fn show_code(&self, authorization: &DeviceAuthorization) {
        let imp = self.imp();
        imp.user_code_label.set_label(&authorization.user_code);
        imp.authorization.replace(Some(authorization.clone()));
        imp.stack.set_visible_child_name("code");
        self.open_verification(authorization);
    }

    fn open_verification(&self, authorization: &DeviceAuthorization) {
        let window = self.clone();
        gtk::UriLauncher::new(authorization.verification_url.as_str()).launch(
            Some(self),
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(error) = result {
                    tracing::warn!(%error, "could not open the sign-in page");
                    window.toast(
                        "Could not open the browser. Open the sign-in page from this window.",
                    );
                }
            },
        );
    }

    async fn save_and_enter(&self, account: StoredAccount) {
        let to_store = account.clone();
        let saved = runtime::spawn(async move {
            let store = CredentialStore::open().await?;
            store.save(&to_store).await
        })
        .await;
        if let Ok(Err(error)) = saved {
            // Signed in for this run; it will ask again next time.
            tracing::warn!(%error, "could not save the session");
            self.toast("Signed in, but the session could not be saved to the keyring.");
        }
        self.add_signed_in(account);
    }

    pub(super) fn toast(&self, message: &str) {
        self.imp().toast_overlay.add_toast(adw::Toast::new(message));
    }
}

fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(concat!("Waddle-Linux/", env!("CARGO_PKG_VERSION")))
        .build()
}
