//! Headless `#[gpui_kit::test]` UI integration tests exercising key surfaces:
//! Sign-in discovery, multi-account rail, sidebar toggle, Inbox/Feed/Calendar/
//! People surfaces, chat timeline (Chat & Social), thread drawer, composer
//! IME guard, Quick Switcher, Preferences, Shortcuts, and Calls HUD.

use std::time::Instant;

use gpui_kit::component::Root;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{px, size, AppContext, Entity, Role, TestAppContext};
use jid::BareJid;
use waddle_client_session::IncomingMessage;
use waddle_xmpp_client_ffi::WaddleInboxEntry;

use crate::core::auth::{ServerUrl, SignedInSession};
use crate::core::keyring::StoredAccount;
use crate::core::session::{Conversation, ConversationKind, Flavor};
use crate::core::settings::MessageOrder;
use crate::platform::portals::PortalEvent;
use crate::ui::app::{AppModel, OverlayModal, SurfaceTab};
use crate::ui::shell::WaddleWindow;

fn dummy_account(user: &str, domain: &str) -> StoredAccount {
    let server = ServerUrl::parse(&format!("https://{domain}")).unwrap();
    let jid: BareJid = format!("{user}@{domain}").parse().unwrap();
    let session_json = serde_json::json!({
        "session_id": "tok_test",
        "username": user,
        "jid": jid.to_string(),
        "websocket_url": format!("wss://{domain}/ws"),
    });
    let session: SignedInSession = serde_json::from_value(session_json).unwrap();
    StoredAccount {
        server,
        session,
        resource: "waddle-test".into(),
    }
}

fn open_test_shell(
    accounts: Vec<StoredAccount>,
    cx: &mut TestAppContext,
) -> (gpui_kit::WindowHandle<Root>, Entity<AppModel>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init_polar_theme(gpui_kit::component::ThemeMode::Dark, None, cx);
    });
    let mut app_holder: Option<Entity<AppModel>> = None;
    let window = cx.open_window(size(px(1200.), px(800.)), |window, cx| {
        let (_tx, rx) = async_channel::unbounded::<PortalEvent>();
        let app_model = cx.new(|cx| AppModel::new(rx, None, false, window, cx));
        if accounts.is_empty() {
            app_model.update(cx, |app, cx| app.open_auth_flow(None, false, window, cx));
        } else {
            app_model.update(cx, |app, cx| {
                app.accounts_loaded = true;
                let keys: Vec<_> = accounts
                    .iter()
                    .map(crate::core::accounts::AccountKey::of)
                    .collect();
                for acc in accounts {
                    let key = crate::core::accounts::AccountKey::of(&acc);
                    app.coordinator
                        .accounts
                        .entry(key)
                        .or_insert_with(|| crate::core::session::AccountState::new(acc));
                }
                app.coordinator.registry.reconcile(&keys);
                app.coordinator.active_account = app.coordinator.registry.selected.clone();
                if let Some(acc) = app.coordinator.active_mut() {
                    acc.conversations.push(Conversation {
                        jid: "general@muc.example.com".into(),
                        name: "General".into(),
                        kind: ConversationKind::Room,
                        is_group_dm: false,
                        autojoin: true,
                        flavor: Flavor::Plain,
                        members_only: Some(false),
                        thread: None,
                        unread: 2,
                        mention_unread: 1,
                        space_id: None,
                        space_name: None,
                        server_domain: Some("example.com".into()),
                    });
                    acc.active_conversation = Some("general@muc.example.com".into());
                    let tl = acc.timeline_for_mut(
                        "general@muc.example.com",
                        "general@muc.example.com",
                        true,
                    );
                    let _ = tl.apply_live(IncomingMessage {
                        stanza_id: Some("sid-1".into()),
                        origin_id: None,
                        message_id: Some("id-1".into()),
                        reference_id: Some("sid-1".into()),
                        sender: "alice".into(),
                        author_id: Some("alice@example.com".into()),
                        own: false,
                        body: Some("**Hello** Waddle!".into()),
                        timestamp_ms: 1_700_000_000_000,
                        replaces_id: None,
                        retracts_id: None,
                        moderates_id: None,
                        tombstone: false,
                        reply_to: None,
                        reaction: None,
                        score_target: None,
                        safety_scores: None,
                        attachments: Vec::new(),
                    });
                    acc.inbox.apply_push(WaddleInboxEntry {
                        partner: "general@muc.example.com".into(),
                        kind: "muc".into(),
                        last_stanza_id: Some("sid-1".into()),
                        last_updated: Some(1_700_000_000_000),
                        unread: 2,
                        preview: Some("Hello Waddle!".into()),
                        thread_id: None,
                        thread_title: None,
                        reply_count: None,
                        author: None,
                    });
                }
                app.sync_scroller_counts(cx);
            });
        }
        app_holder = Some(app_model.clone());
        let shell = cx.new(|cx| WaddleWindow::new(app_model, window, cx));
        Root::new(shell, window, cx)
    });
    (window, app_holder.expect("app model initialized"))
}

#[gpui_kit::test]
fn auth_screen_renders_and_validates_empty_domain(cx: &mut TestAppContext) {
    let (window, _) = open_test_shell(Vec::new(), cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("auth-screen").visible());
        window.click("auth-continue", cx);
        window.render_frame(cx);
        assert!(window.find("auth-error").visible());
    })
    .unwrap();
}

#[gpui_kit::test]
fn multi_account_rail_sidebar_toggle_and_surfaces_render(cx: &mut TestAppContext) {
    let accounts = vec![
        dummy_account("alice", "example.com"),
        dummy_account("bob", "chat.example.org"),
    ];
    let (window, app) = open_test_shell(accounts, cx);

    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("waddle-root").visible());
        assert_eq!(window.find("waddle-root").role(), Some(Role::Main));
        // Multi-account rail renders when >= 2 accounts exist.
        assert!(window.find("account-rail").visible());
        assert!(window.find("waddle-sidebar").visible());
        assert!(window.find("chat-workspace").visible());

        // Collapse sidebar via button.
        window.click("sb-collapse", cx);
        window.render_frame(cx);
        assert!(window.find("expand-sidebar").visible());

        // Expand sidebar and switch across surfaces (Inbox, Feed, Calendar, People).
        window.click("expand-sidebar", cx);
        window.render_frame(cx);
        window.click("nav-inbox", cx);
        window.render_frame(cx);
        assert!(window.find("inbox-view").visible());

        window.click("nav-feed", cx);
        window.render_frame(cx);
        assert!(window.find("feed-view").visible());

        window.click("nav-calendar", cx);
        window.render_frame(cx);
        assert!(window.find("calendar-view").visible());

        window.click("nav-people", cx);
        window.render_frame(cx);
        assert!(window.find("people-view").visible());

        // Back to Chat and open Thread drawer + Social order.
        app.update(cx, |m, cx| {
            m.surface = SurfaceTab::Chat;
            m.coordinator.settings.message_order = MessageOrder::Social;
            m.open_thread("th-1".into(), Some("Topic".into()), cx);
        });
        window.render_frame(cx);
        assert!(window.find("thread-drawer").visible());

        // Modals: Quick Switcher, Preferences, Shortcuts, Calls HUD/Dialog.
        app.update(cx, |m, cx| {
            m.modal = OverlayModal::QuickSwitcher;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("quick-switcher-dialog").visible());

        app.update(cx, |m, cx| {
            m.modal = OverlayModal::Preferences;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("preferences-dialog").visible());

        app.update(cx, |m, cx| {
            m.modal = OverlayModal::Shortcuts;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("shortcuts-dialog").visible());

        app.update(cx, |m, cx| {
            let _ = m.coordinator.calls.engine.start_outgoing(
                m.coordinator.active_account.clone().unwrap(),
                "carol@example.com".into(),
                "sid-call".into(),
                Instant::now(),
            );
            m.modal = OverlayModal::Calls;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.find("active-call-hud").visible());
        assert!(window.find("calls-dialog").visible());
    })
    .unwrap();
}
