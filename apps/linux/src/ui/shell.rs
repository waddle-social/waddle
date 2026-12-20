//! Main adaptive desktop shell: account rail, collapsible sidebar, reconnect
//! banner, compact active-call HUD, surface switcher, and modal overlay layer.

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        label::Label,
        scroll::ScrollableElement,
        Sizable, Size, StyledExt,
    },
    div, img,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AnyElement, App, AppContext, ClickEvent, Context, Entity, ImageSource, InteractiveElement,
    IntoElement, MouseButton, ObjectFit, Role, StatefulInteractiveElement, StyledImage,
    TestSupportExt, Window,
};

use crate::core::accounts::AccountStatus;
use crate::core::runtime;
use crate::core::session::calls::CallPhase;
use crate::core::session::presence::PresenceMode;
use crate::core::session::{connection_banner_text, ConversationKind, Flavor};
use crate::core::settings::ServersView;
use crate::platform::portals;
use crate::theme::{chrome_tokens, polar_tokens, PolarTokens, DISPLAY_FONT_FAMILY};
use crate::ui::admin::AdminView;
use crate::ui::app::{AppModel, MediaCacheEntry, MediaLightboxState, OverlayModal, SurfaceTab};
use crate::ui::brand::{
    avatar_circle, icon, kbd_cap, presence_dot, unread_pill, waddle_home_tile, PresenceKind,
};
use crate::ui::calendar::CalendarView;
use crate::ui::calls::CallsView;
use crate::ui::chat::ChatWorkspaceView;
use crate::ui::dialogs::{PreferencesView, QuickSwitcherView, ShortcutsView};
use crate::ui::feed::FeedView;
use crate::ui::inbox::InboxView;
use crate::ui::media::{GifPickerView, StickerPickerView};
use crate::ui::people::{PeopleView, PersonSheetView, ProfileDialogView};
use crate::ui::rooms::{CreateRoomView, RemoteServersView, RoomDetailsView};
use crate::ui::shortcuts::{
    EscapeOverlay, FocusComposer, NextAccount, NextConversation, OpenPreferences, PrevAccount,
    PrevConversation, QuickSwitcher, ShowShortcuts, SwitchAccount1, SwitchAccount2, SwitchAccount3,
    SwitchAccount4, SwitchAccount5, SwitchAccount6, SwitchAccount7, SwitchAccount8, SwitchAccount9,
    ToggleSearch, ToggleSidebar,
};

pub struct WaddleWindow {
    pub app: Entity<AppModel>,
    chat: Entity<ChatWorkspaceView>,
    inbox: Entity<InboxView>,
    feed: Entity<FeedView>,
    calendar: Entity<CalendarView>,
    people: Entity<PeopleView>,
    gif_picker: Entity<GifPickerView>,
    sticker_picker: Entity<StickerPickerView>,
    profile_dialog: Entity<ProfileDialogView>,
    create_room: Entity<CreateRoomView>,
    remote_servers: Entity<RemoteServersView>,
    admin_view: Entity<AdminView>,
    calls_view: Entity<CallsView>,
    preferences: Entity<PreferencesView>,
    shortcuts: Entity<ShortcutsView>,
    quick_switcher: Entity<QuickSwitcherView>,
    room_details: Option<(String, Entity<RoomDetailsView>)>,
    person_sheet: Option<(String, Entity<PersonSheetView>)>,
    show_plus_menu: bool,
}

impl WaddleWindow {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let chat = cx.new(|cx| ChatWorkspaceView::new(app.clone(), window, cx));
        let inbox = cx.new(|cx| InboxView::new(app.clone(), window, cx));
        let feed = cx.new(|cx| FeedView::new(app.clone(), window, cx));
        let calendar = cx.new(|cx| CalendarView::new(app.clone(), window, cx));
        let people = cx.new(|cx| PeopleView::new(app.clone(), window, cx));
        let gif_picker = cx.new(|cx| GifPickerView::new(app.clone(), window, cx));
        let sticker_picker = cx.new(|cx| StickerPickerView::new(app.clone(), window, cx));
        let profile_dialog = cx.new(|cx| ProfileDialogView::new(app.clone(), window, cx));
        let create_room = cx.new(|cx| CreateRoomView::new(app.clone(), window, cx));
        let remote_servers = cx.new(|cx| RemoteServersView::new(app.clone(), window, cx));
        let admin_view = cx.new(|cx| AdminView::new(app.clone(), window, cx));
        let calls_view = cx.new(|cx| CallsView::new(app.clone(), window, cx));
        let preferences = cx.new(|cx| PreferencesView::new(app.clone(), window, cx));
        let shortcuts = cx.new(|cx| ShortcutsView::new(app.clone(), window, cx));
        let quick_switcher = cx.new(|cx| QuickSwitcherView::new(app.clone(), window, cx));
        Self {
            app,
            chat,
            inbox,
            feed,
            calendar,
            people,
            gif_picker,
            sticker_picker,
            profile_dialog,
            create_room,
            remote_servers,
            admin_view,
            calls_view,
            preferences,
            shortcuts,
            quick_switcher,
            room_details: None,
            person_sheet: None,
            show_plus_menu: false,
        }
    }

    fn switch_account_slot(&mut self, slot: usize, cx: &mut Context<Self>) {
        self.app.update(cx, |app, cx| {
            app.select_account_by_index(slot, cx);
        });
    }

    fn step_account(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.app.update(cx, |app, cx| {
            let order = &app.coordinator.registry.order;
            if order.is_empty() {
                return;
            }
            let cur = app
                .coordinator
                .active_account
                .as_ref()
                .and_then(|k| order.iter().position(|x| x == k))
                .unwrap_or(0);
            let len = order.len() as isize;
            let next = ((cur as isize + delta).rem_euclid(len)) as usize;
            let next_key = order[next].clone();
            app.select_account(&next_key, cx);
        });
    }

    fn step_conversation(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.app.update(cx, |app, cx| {
            let Some(acc) = app.coordinator.active() else {
                return;
            };
            if acc.conversations.is_empty() {
                return;
            }
            let cur = acc
                .active_conversation
                .as_deref()
                .and_then(|k| acc.conversations.iter().position(|c| c.key() == k))
                .unwrap_or(0);
            let len = acc.conversations.len() as isize;
            let next = ((cur as isize + delta).rem_euclid(len)) as usize;
            let next_key = acc.conversations[next].key();
            app.select_conversation(&next_key, Some(window), cx);
        });
    }
}

impl gpui_kit::Render for WaddleWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let auth_view = self.app.read(cx).auth_view.clone();

        if let Some(auth) = auth_view {
            return div()
                .id("waddle-root")
                .role(Role::Main)
                .test_support()
                .size_full()
                .child(auth)
                .into_any_element();
        }

        let (
            account_keys,
            active_key,
            accounts_len,
            sidebar_collapsed,
            surface,
            servers_view,
            active_server,
            active_banner,
            status_banner,
            call_slot,
            room_details_target,
            person_sheet_target,
            lightbox_target,
            modal_kind_tag,
        ) = {
            let model = self.app.read(cx);
            let banner = model.coordinator.active().and_then(|acc| {
                connection_banner_text(acc.status(), acc.reconnect.state()).map(str::to_owned)
            });
            let slot = model.coordinator.calls.engine.slot.clone();
            let (rd_jid, ps_jid, lightbox_data, kind_tag) = match &model.modal {
                OverlayModal::None => (None, None, None, 0),
                OverlayModal::GifPicker => (None, None, None, 1),
                OverlayModal::StickerPicker => (None, None, None, 2),
                OverlayModal::Profile => (None, None, None, 3),
                OverlayModal::CreateRoom => (None, None, None, 4),
                OverlayModal::RemoteServers => (None, None, None, 5),
                OverlayModal::RoomDetails(j) => (Some(j.clone()), None, None, 6),
                OverlayModal::PersonSheet(j) => (None, Some(j.clone()), None, 7),
                OverlayModal::QuickSwitcher => (None, None, None, 8),
                OverlayModal::Preferences => (None, None, None, 9),
                OverlayModal::Shortcuts => (None, None, None, 10),
                OverlayModal::Admin => (None, None, None, 11),
                OverlayModal::Calls => (None, None, None, 12),
                OverlayModal::MediaLightbox(lb) => {
                    let entry = model.media_cache_get(&lb.key).cloned();
                    (None, None, Some((lb.clone(), entry)), 13)
                }
            };
            (
                model.coordinator.registry.order.clone(),
                model.coordinator.active_account.clone(),
                model.coordinator.accounts.len(),
                model.sidebar_collapsed,
                model.surface,
                model.coordinator.settings.servers_view,
                model.coordinator.settings.active_server.clone(),
                banner,
                model.status_banner.clone(),
                slot,
                rd_jid,
                ps_jid,
                lightbox_data,
                kind_tag,
            )
        };

        if let Some(rjid) = room_details_target {
            if self
                .room_details
                .as_ref()
                .is_none_or(|(cur, _)| *cur != rjid)
            {
                let app_c = self.app.clone();
                let r = rjid.clone();
                let v = cx.new(|cx| RoomDetailsView::new(app_c, r, window, cx));
                self.room_details = Some((rjid, v));
            }
        }
        if let Some(pjid) = person_sheet_target {
            if self
                .person_sheet
                .as_ref()
                .is_none_or(|(cur, _)| *cur != pjid)
            {
                let app_c = self.app.clone();
                let p = pjid.clone();
                let v = cx.new(|cx| PersonSheetView::new(app_c, p, window, cx));
                self.person_sheet = Some((pjid, v));
            }
        }

        let _ = window;
        let chrome = chrome_tokens();
        let show_rail = accounts_len >= 2;
        let app_for_rail = self.app.clone();
        let app_add_acc = self.app.clone();
        let chat_focus = self.chat.clone();

        let mut shell = div()
            .id("waddle-root")
            .role(Role::Main)
            .test_support()
            .relative()
            .size_full()
            .flex()
            .bg(tokens.bg)
            .text_color(tokens.fg)
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.app.update(cx, |app, cx| {
                    app.sidebar_collapsed = !app.sidebar_collapsed;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &QuickSwitcher, window, cx| {
                this.app.update(cx, |app, cx| {
                    app.modal = OverlayModal::QuickSwitcher;
                    cx.notify();
                });
                let h = this.quick_switcher.read(cx).focus_query(cx);
                h.focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowShortcuts, _, cx| {
                this.app.update(cx, |app, cx| {
                    app.modal = OverlayModal::Shortcuts;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|this, _: &EscapeOverlay, _, cx| {
                this.app.update(cx, |app, cx| {
                    if !matches!(app.modal, OverlayModal::None) {
                        app.modal = OverlayModal::None;
                    } else if app.search_active {
                        app.search_active = false;
                        app.search_results.clear();
                    } else if app.active_thread.is_some() {
                        app.active_thread = None;
                        app.sync_scroller_counts(cx);
                    } else if app.pinned_panel_open {
                        app.pinned_panel_open = false;
                    }
                    cx.notify();
                });
            }))
            .on_action(cx.listener(move |_, _: &FocusComposer, window, cx| {
                let handle = chat_focus.read(cx).composer_focus_handle(cx);
                handle.focus(window, cx);
            }))
            .on_action(cx.listener(|t, _: &ToggleSearch, _, cx| {
                t.app.update(cx, |app, cx| {
                    app.search_active = !app.search_active;
                    if !app.search_active {
                        app.search_results.clear();
                    }
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|t, _: &OpenPreferences, _, cx| {
                t.app.update(cx, |app, cx| {
                    app.modal = OverlayModal::Preferences;
                    cx.notify();
                });
            }))
            .on_action(cx.listener(|t, _: &PrevConversation, window, cx| {
                t.step_conversation(-1, window, cx);
            }))
            .on_action(cx.listener(|t, _: &NextConversation, window, cx| {
                t.step_conversation(1, window, cx);
            }))
            .on_action(cx.listener(|t, _: &PrevAccount, _, cx| t.step_account(-1, cx)))
            .on_action(cx.listener(|t, _: &NextAccount, _, cx| t.step_account(1, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount1, _, cx| t.switch_account_slot(0, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount2, _, cx| t.switch_account_slot(1, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount3, _, cx| t.switch_account_slot(2, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount4, _, cx| t.switch_account_slot(3, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount5, _, cx| t.switch_account_slot(4, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount6, _, cx| t.switch_account_slot(5, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount7, _, cx| t.switch_account_slot(6, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount8, _, cx| t.switch_account_slot(7, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount9, _, cx| t.switch_account_slot(8, cx)));

        // 1. Multi-account rail (shown automatically when >= 2 accounts exist; always Night).
        if show_rail {
            let model = self.app.read(cx);
            let mut rail = div()
                .id("account-rail")
                .role(Role::Navigation)
                .test_support()
                .w(px(64.))
                .h_full()
                .py(px(12.))
                .bg(chrome.bg)
                .border_r_1()
                .border_color(chrome.border_soft)
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .child(waddle_home_tile(40., &chrome))
                .child(div().w(px(28.)).h(px(1.)).bg(chrome.border_soft));

            for (ix, key) in account_keys.iter().enumerate() {
                if let Some(acc) = model.coordinator.accounts.get(key) {
                    let selected = active_key.as_ref() == Some(key);
                    let status_color = match acc.status() {
                        AccountStatus::Connected => chrome.presence_available,
                        AccountStatus::Offline => chrome.warning,
                        AccountStatus::NeedsSignIn => chrome.danger,
                        _ => chrome.border_strong,
                    };
                    let nick = acc.own_nick();
                    let unread = acc.total_unread() as usize;
                    let key_c = key.clone();
                    let app_sw = app_for_rail.clone();
                    let tile = avatar_tile(&nick, 42., selected, &chrome);

                    rail = rail.child(
                        div()
                            .id(("acc-rail", ix))
                            .relative()
                            .w(px(64.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                app_sw.update(cx, |app, cx| app.select_account(&key_c, cx));
                            })
                            .when(selected || unread > 0, |row| {
                                row.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(if selected { 8. } else { 14. }))
                                        .bottom(px(if selected { 8. } else { 14. }))
                                        .w(px(3.))
                                        .rounded_r(px(3.))
                                        .bg(chrome.fg),
                                )
                            })
                            .child(
                                div()
                                    .relative()
                                    .child(tile)
                                    .child(
                                        div()
                                            .absolute()
                                            .right(px(-3.))
                                            .bottom(px(-3.))
                                            .w(px(13.))
                                            .h(px(13.))
                                            .rounded_full()
                                            .bg(chrome.bg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .w(px(8.))
                                                    .h(px(8.))
                                                    .rounded_full()
                                                    .bg(status_color),
                                            ),
                                    )
                                    .when(unread > 0, |box_el| {
                                        box_el.child(
                                            div()
                                                .absolute()
                                                .top(px(-5.))
                                                .right(px(-6.))
                                                .rounded_full()
                                                .border_2()
                                                .border_color(chrome.bg)
                                                .child(unread_pill(unread, false, &chrome)),
                                        )
                                    }),
                            ),
                    );
                }
            }
            rail = rail.child(
                div()
                    .id("rail-add-account")
                    .w(px(42.))
                    .h(px(42.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(chrome.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(chrome.state_hover).border_color(chrome.border_strong))
                    .on_click(move |_, window, cx| {
                        app_add_acc.update(cx, |app, cx| {
                            app.open_auth_flow(None, true, window, cx);
                        });
                    })
                    .child(icon(IconName::Plus, 18., chrome.fg_muted)),
            );
            shell = shell.child(rail);
        }

        // 2. Collapsible sidebar (permanent Night chrome).
        if !sidebar_collapsed {
            shell = shell.child(self.render_sidebar(servers_view, active_server, surface, cx));
        }

        // 3. Main workspace column (banners, active call HUD, active surface).
        let app_retry = self.app.clone();
        let app_dismiss_err = self.app.clone();
        let sidebar_btn_app = self.app.clone();

        let mut main_col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .when(sidebar_collapsed, |col| {
                col.child(
                    div()
                        .h(px(40.))
                        .px(px(12.))
                        .border_b_1()
                        .border_color(tokens.border_soft)
                        .bg(tokens.surface)
                        .flex()
                        .items_center()
                        .child(
                            Button::new("expand-sidebar")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::PanelLeft)
                                .label("Sidebar")
                                .accessibility_label("Show sidebar")
                                .on_click(move |_, _, cx| {
                                    sidebar_btn_app.update(cx, |app, cx| {
                                        app.sidebar_collapsed = false;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .when_some(active_banner, |col, msg| {
                col.child(
                    div()
                        .id("reconnect-banner")
                        .px(px(16.))
                        .py(px(8.))
                        .bg(tokens.warning_subtle)
                        .border_b_1()
                        .border_color(tokens.warning)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon(IconName::WifiOff, 14., tokens.warning_text))
                                .child(Label::new(msg).text_xs().text_color(tokens.warning_text)),
                        )
                        .child(
                            Button::new("banner-retry")
                                .secondary()
                                .with_size(Size::XSmall)
                                .icon(IconName::RefreshCw)
                                .label("Retry Now")
                                .on_click(move |_, _, cx| {
                                    app_retry.update(cx, |app, cx| app.retry_active_connection(cx));
                                }),
                        ),
                )
            })
            .when_some(status_banner, |col, msg| {
                col.child(
                    div()
                        .id("status-banner")
                        .px(px(16.))
                        .py(px(8.))
                        .bg(tokens.danger_subtle)
                        .border_b_1()
                        .border_color(tokens.danger)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon(IconName::Info, 14., tokens.danger_text))
                                .child(Label::new(msg).text_xs().text_color(tokens.danger_text)),
                        )
                        .child(
                            Button::new("dismiss-status-banner")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::X)
                                .accessibility_label("Dismiss error")
                                .on_click(move |_, _, cx| {
                                    app_dismiss_err.update(cx, |app, cx| {
                                        app.status_banner = None;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            });

        if let Some(slot) =
            call_slot.filter(|s| s.phase != CallPhase::Idle && s.phase != CallPhase::Ended)
        {
            let app_mute = self.app.clone();
            let app_hangup = self.app.clone();
            let app_expand = self.app.clone();
            main_col = main_col.child(
                div()
                    .id("active-call-hud")
                    .role(Role::Status)
                    .test_support()
                    .px(px(16.))
                    .py(px(8.))
                    .bg(tokens.live_subtle)
                    .border_b_1()
                    .border_color(tokens.live)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(tokens.live))
                            .child(
                                Label::new(format!(
                                    "Huddle with {} · {:?}",
                                    slot.peer_jid, slot.phase
                                ))
                                .text_xs()
                                .font_semibold()
                                .text_color(tokens.live_text),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("hud-mute")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .icon(if slot.muted {
                                        IconName::MicOff
                                    } else {
                                        IconName::Mic
                                    })
                                    .label(if slot.muted { "Unmute" } else { "Mute" })
                                    .on_click(move |_, _, cx| {
                                        app_mute.update(cx, |app, cx| {
                                            app.coordinator.calls.engine.toggle_mute();
                                            let m = app
                                                .coordinator
                                                .calls
                                                .engine
                                                .slot
                                                .as_ref()
                                                .is_some_and(|s| s.muted);
                                            if let Some(media) = &app.coordinator.calls.media {
                                                media.set_muted(m);
                                            }
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("hud-expand")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Headphones)
                                    .label("Details")
                                    .on_click(move |_, _, cx| {
                                        app_expand.update(cx, |app, cx| {
                                            app.modal = OverlayModal::Calls;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("hud-hangup")
                                    .danger()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::PhoneOff)
                                    .label("Hang Up")
                                    .on_click(move |_, _, cx| {
                                        app_hangup.update(cx, |app, cx| {
                                            let fx = app
                                                .coordinator
                                                .calls
                                                .engine
                                                .hangup(std::time::Instant::now());
                                            app.coordinator
                                                .calls
                                                .execute_effects(fx, &app.coordinator.accounts);
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            );
        }

        main_col = main_col.child(match surface {
            SurfaceTab::Chat => self.chat.clone().into_any_element(),
            SurfaceTab::Inbox => self.inbox.clone().into_any_element(),
            SurfaceTab::Feed => self.feed.clone().into_any_element(),
            SurfaceTab::Calendar => self.calendar.clone().into_any_element(),
            SurfaceTab::People => self.people.clone().into_any_element(),
        });

        shell = shell.child(main_col);

        let modal_elem: Option<AnyElement> = match modal_kind_tag {
            1 => Some(self.gif_picker.clone().into_any_element()),
            2 => Some(self.sticker_picker.clone().into_any_element()),
            3 => Some(self.profile_dialog.clone().into_any_element()),
            4 => Some(self.create_room.clone().into_any_element()),
            5 => Some(self.remote_servers.clone().into_any_element()),
            6 => self
                .room_details
                .as_ref()
                .map(|(_, rd)| rd.clone().into_any_element()),
            7 => self
                .person_sheet
                .as_ref()
                .map(|(_, ps)| ps.clone().into_any_element()),
            8 => Some(self.quick_switcher.clone().into_any_element()),
            9 => Some(self.preferences.clone().into_any_element()),
            10 => Some(self.shortcuts.clone().into_any_element()),
            11 => Some(self.admin_view.clone().into_any_element()),
            12 => Some(self.calls_view.clone().into_any_element()),
            13 => lightbox_target.map(|(state, entry)| {
                render_media_lightbox(&self.app, state, entry, &tokens).into_any_element()
            }),
            _ => None,
        };

        if let Some(modal_view) = modal_elem {
            let app_dismiss_modal = self.app.clone();
            shell = shell.child(
                div()
                    .id("modal-scrim")
                    .absolute()
                    .inset_0()
                    .bg(tokens.scrim)
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(24.))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        app_dismiss_modal.update(cx, |app, cx| {
                            app.modal = OverlayModal::None;
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .max_w_full()
                            .max_h_full()
                            .rounded(px(20.))
                            .shadow(tokens.elev_3())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(modal_view),
                    ),
            );
        }

        shell.into_any_element()
    }
}

fn avatar_tile(name: &str, size_px: f32, selected: bool, chrome: &PolarTokens) -> gpui_kit::Div {
    let mut tile = avatar_circle(name, size_px, chrome)
        .rounded(px(12.))
        .border_2()
        .border_color(if selected {
            chrome.action
        } else {
            chrome.border_soft
        });
    if selected {
        tile = tile.shadow(chrome.elev_1());
    }
    tile
}

fn sidebar_nav_row(
    id: &'static str,
    icon_name: IconName,
    label: impl Into<gpui_kit::SharedString>,
    selected: bool,
    badge: Option<(usize, bool)>,
    chrome: &PolarTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let mut row = div()
        .id(id)
        .role(Role::Button)
        .relative()
        .h(px(34.))
        .w_full()
        .px(px(10.))
        .rounded(px(10.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .cursor_pointer()
        .hover(|s| s.bg(chrome.state_hover))
        .on_click(on_click);

    if selected {
        row = row.bg(chrome.state_selected).child(
            div()
                .absolute()
                .left_0()
                .top(px(7.))
                .bottom(px(7.))
                .w(px(3.))
                .rounded_r(px(3.))
                .bg(chrome.action),
        );
    }

    let ink = if selected { chrome.fg } else { chrome.fg_muted };
    let icon_ink = if selected {
        chrome.action
    } else {
        chrome.fg_soft
    };

    row.child(
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .min_w_0()
            .child(icon(icon_name, 15., icon_ink))
            .child(
                div()
                    .text_sm()
                    .text_color(ink)
                    .when(selected, |d| d.font_semibold())
                    .child(label.into()),
            ),
    )
    .when_some(badge, |r, (count, mention)| {
        r.when(count > 0, |r2| {
            r2.child(unread_pill(count, mention, chrome))
        })
    })
    .test_support()
}

impl WaddleWindow {
    fn render_sidebar(
        &mut self,
        servers_view: ServersView,
        active_server: Option<String>,
        surface: SurfaceTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chrome = chrome_tokens();
        let model = self.app.read(cx);
        let acc = model.coordinator.active();
        let header_title = acc
            .map(|a| a.own_domain())
            .unwrap_or_else(|| "Waddle".into());
        let is_connected = acc.is_some_and(|a| a.status() == AccountStatus::Connected);
        let inbox_unread = acc.map_or(0, |a| a.inbox.total_unread as usize);
        let own_nick = acc.map(|a| a.own_nick()).unwrap_or_else(|| "Me".into());
        let presence_kind = match acc.map(|a| a.presence.mode) {
            Some(PresenceMode::Automatic) | Some(PresenceMode::Online) => {
                if is_connected {
                    PresenceKind::Available
                } else {
                    PresenceKind::Offline
                }
            }
            Some(PresenceMode::Away) => PresenceKind::Away,
            Some(PresenceMode::Dnd) => PresenceKind::Dnd,
            None => PresenceKind::Offline,
        };
        let status_label = acc
            .map(|a| match a.presence.mode {
                PresenceMode::Automatic => "Online (Auto)",
                PresenceMode::Online => "Online",
                PresenceMode::Away => "Away",
                PresenceMode::Dnd => "Do not disturb",
            })
            .unwrap_or("Offline");
        let convs = acc.map(|a| a.conversations.clone()).unwrap_or_default();
        let active_conv = acc.and_then(|a| a.active_conversation.clone());

        let app_plus = cx.entity().clone();
        let app_collapse = self.app.clone();
        let app_jump = self.app.clone();
        let qs_focus = self.quick_switcher.clone();
        let app_inbox = self.app.clone();
        let app_people = self.app.clone();
        let app_feed = self.app.clone();
        let app_cal = self.app.clone();
        let app_toggle_srv = self.app.clone();
        let app_prefs = self.app.clone();
        let app_prof = self.app.clone();
        let app_new_room = self.app.clone();
        let app_remote = self.app.clone();
        let app_shortcuts = self.app.clone();
        let app_add_acc = self.app.clone();

        let mut server_domains: Vec<String> = convs
            .iter()
            .filter_map(|c| c.server_domain.clone())
            .collect();
        server_domains.sort();
        server_domains.dedup();
        let selected_server = if servers_view == ServersView::Isolated {
            active_server
                .clone()
                .filter(|s| server_domains.contains(s))
                .or_else(|| server_domains.first().cloned())
        } else {
            None
        };

        let mut rooms_col = div().flex().flex_col().gap(px(2.));
        let mut dms_col = div().flex().flex_col().gap(px(2.));

        for (ix, conv) in convs.iter().enumerate() {
            if let Some(target_srv) = &selected_server {
                if conv.server_domain.as_ref() != Some(target_srv) {
                    continue;
                }
            }
            let selected =
                active_conv.as_deref() == Some(conv.key().as_str()) && surface == SurfaceTab::Chat;
            let unread = conv.unread as usize;
            let mention = conv.mention_unread > 0;
            let app_pick = self.app.clone();
            let ckey = conv.key();

            let mut row = div()
                .id(("conv-item", ix))
                .relative()
                .h(px(34.))
                .w_full()
                .px(px(10.))
                .rounded(px(10.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .cursor_pointer()
                .hover(|s| s.bg(chrome.state_hover))
                .on_click(move |_, window, cx| {
                    app_pick.update(cx, |app, cx| {
                        app.select_conversation(&ckey, Some(window), cx);
                    });
                });

            if selected {
                row = row.bg(chrome.state_selected).child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(7.))
                        .bottom(px(7.))
                        .w(px(3.))
                        .rounded_r(px(3.))
                        .bg(chrome.action),
                );
            }

            let leading: AnyElement = if conv.kind == ConversationKind::Room {
                let icon_name = if conv.members_only == Some(true) {
                    IconName::Lock
                } else if conv.flavor == Flavor::Forum {
                    IconName::MessageSquare
                } else {
                    IconName::Hash
                };
                icon(
                    icon_name,
                    15.,
                    if selected {
                        chrome.action
                    } else {
                        chrome.fg_soft
                    },
                )
                .into_any_element()
            } else {
                avatar_circle(&conv.name, 22., &chrome).into_any_element()
            };

            let name_color = if selected || unread > 0 {
                chrome.fg
            } else {
                chrome.fg_muted
            };

            let row = row
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .child(leading)
                        .child(
                            div()
                                .text_sm()
                                .text_color(name_color)
                                .when(selected || unread > 0, |d| d.font_semibold())
                                .child(conv.name.clone()),
                        ),
                )
                .when(unread > 0, |r| {
                    r.child(unread_pill(unread, mention, &chrome))
                });

            if conv.kind == ConversationKind::Room {
                rooms_col = rooms_col.child(row);
            } else {
                dms_col = dms_col.child(row);
            }
        }

        div()
            .id("waddle-sidebar")
            .role(Role::Navigation)
            .test_support()
            .w(px(272.))
            .h_full()
            .bg(chrome.bg_rail)
            .border_r_1()
            .border_color(chrome.border_soft)
            .text_color(chrome.fg)
            .flex()
            .flex_col()
            // Top workspace header (56px)
            .child(
                div()
                    .h(px(56.))
                    .px(px(14.))
                    .border_b_1()
                    .border_color(chrome.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .min_w_0()
                            .child(waddle_home_tile(28., &chrome))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(16.))
                                    .font_bold()
                                    .text_color(chrome.fg)
                                    .child(header_title),
                            )
                            .when(is_connected, |r| {
                                r.child(div().w(px(7.)).h(px(7.)).rounded_full().bg(chrome.live))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(chrome_icon_btn(
                                "sb-plus",
                                IconName::Plus,
                                &chrome,
                                move |_, _, cx| {
                                    app_plus.update(cx, |w, cx| {
                                        w.show_plus_menu = !w.show_plus_menu;
                                        cx.notify();
                                    });
                                },
                            ))
                            .child(chrome_icon_btn(
                                "sb-collapse",
                                IconName::PanelLeft,
                                &chrome,
                                move |_, _, cx| {
                                    app_collapse.update(cx, |app, cx| {
                                        app.sidebar_collapsed = true;
                                        cx.notify();
                                    });
                                },
                            )),
                    ),
            )
            // Quick Jump Trigger (Ctrl+K)
            .child(
                div().px(px(10.)).pt(px(10.)).pb(px(4.)).child(
                    div()
                        .id("sb-quick-jump")
                        .h(px(36.))
                        .px(px(10.))
                        .rounded(px(10.))
                        .bg(chrome.surface)
                        .border_1()
                        .border_color(chrome.border_soft)
                        .flex()
                        .items_center()
                        .justify_between()
                        .cursor_pointer()
                        .hover(|s| s.bg(chrome.surface_2).border_color(chrome.border))
                        .on_click(move |_, window, cx| {
                            app_jump.update(cx, |app, cx| {
                                app.modal = OverlayModal::QuickSwitcher;
                                cx.notify();
                            });
                            qs_focus.read(cx).focus_query(cx).focus(window, cx);
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon(IconName::Search, 14., chrome.fg_soft))
                                .child(
                                    div().text_xs().text_color(chrome.fg_soft).child("Jump to…"),
                                ),
                        )
                        .child(kbd_cap("Ctrl K", &chrome)),
                ),
            )
            .when(self.show_plus_menu, |col| {
                col.child(
                    div()
                        .mx(px(10.))
                        .mb(px(6.))
                        .p(px(6.))
                        .rounded(px(12.))
                        .bg(chrome.surface)
                        .border_1()
                        .border_color(chrome.border)
                        .shadow(chrome.elev_2())
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(chrome_menu_row(
                            "menu-new-room",
                            IconName::Hash,
                            "New Room",
                            &chrome,
                            {
                                let sh = cx.entity().clone();
                                move |_, _, cx| {
                                    sh.update(cx, |w, _| w.show_plus_menu = false);
                                    app_new_room.update(cx, |app, cx| {
                                        app.modal = OverlayModal::CreateRoom;
                                        cx.notify();
                                    });
                                }
                            },
                        ))
                        .child(chrome_menu_row(
                            "menu-remote-servers",
                            IconName::Globe,
                            "Remote Servers",
                            &chrome,
                            {
                                let sh = cx.entity().clone();
                                move |_, _, cx| {
                                    sh.update(cx, |w, _| w.show_plus_menu = false);
                                    app_remote.update(cx, |app, cx| {
                                        app.modal = OverlayModal::RemoteServers;
                                        cx.notify();
                                    });
                                }
                            },
                        ))
                        .child(chrome_menu_row(
                            "menu-add-account",
                            IconName::User,
                            "Add Account",
                            &chrome,
                            {
                                let sh = cx.entity().clone();
                                move |_, window, cx| {
                                    sh.update(cx, |w, _| w.show_plus_menu = false);
                                    app_add_acc.update(cx, |app, cx| {
                                        app.open_auth_flow(None, true, window, cx);
                                    });
                                }
                            },
                        ))
                        .child(chrome_menu_row(
                            "menu-shortcuts",
                            IconName::Keyboard,
                            "Keyboard Shortcuts",
                            &chrome,
                            {
                                let sh = cx.entity().clone();
                                move |_, _, cx| {
                                    sh.update(cx, |w, _| w.show_plus_menu = false);
                                    app_shortcuts.update(cx, |app, cx| {
                                        app.modal = OverlayModal::Shortcuts;
                                        cx.notify();
                                    });
                                }
                            },
                        )),
                )
            })
            // Primary navigation tabs
            .child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .border_b_1()
                    .border_color(chrome.border_soft)
                    .child(sidebar_nav_row(
                        "nav-inbox",
                        IconName::Inbox,
                        "Inbox",
                        surface == SurfaceTab::Inbox,
                        Some((inbox_unread, false)),
                        &chrome,
                        move |_, _, cx| {
                            app_inbox.update(cx, |app, cx| {
                                app.surface = SurfaceTab::Inbox;
                                cx.notify();
                            });
                        },
                    ))
                    .child(sidebar_nav_row(
                        "nav-people",
                        IconName::Users,
                        "People",
                        surface == SurfaceTab::People,
                        None,
                        &chrome,
                        move |_, _, cx| {
                            app_people.update(cx, |app, cx| {
                                app.surface = SurfaceTab::People;
                                cx.notify();
                            });
                        },
                    ))
                    .child(sidebar_nav_row(
                        "nav-feed",
                        IconName::Compass,
                        "Feed & Stories",
                        surface == SurfaceTab::Feed,
                        None,
                        &chrome,
                        move |_, _, cx| {
                            app_feed.update(cx, |app, cx| {
                                app.surface = SurfaceTab::Feed;
                                cx.notify();
                            });
                        },
                    ))
                    .child(sidebar_nav_row(
                        "nav-calendar",
                        IconName::Calendar,
                        "Calendar",
                        surface == SurfaceTab::Calendar,
                        None,
                        &chrome,
                        move |_, _, cx| {
                            app_cal.update(cx, |app, cx| {
                                app.surface = SurfaceTab::Calendar;
                                cx.notify();
                            });
                        },
                    )),
            )
            // Scrollable Rooms & Direct Messages
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .px(px(6.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_bold()
                                            .text_color(chrome.fg_soft)
                                            .child("ROOMS"),
                                    )
                                    .child(
                                        div()
                                            .id("nav-servers-mode")
                                            .px(px(8.))
                                            .py(px(3.))
                                            .rounded(px(6.))
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .text_size(px(11.))
                                            .text_color(chrome.fg_muted)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(chrome.state_hover).text_color(chrome.fg)
                                            })
                                            .on_click(move |_, _, cx| {
                                                app_toggle_srv.update(cx, |app, cx| {
                                                    app.coordinator.settings.servers_view =
                                                        match app.coordinator.settings.servers_view
                                                        {
                                                            ServersView::Together => {
                                                                ServersView::Isolated
                                                            }
                                                            ServersView::Isolated => {
                                                                ServersView::Together
                                                            }
                                                        };
                                                    let _ = app.coordinator.settings.save();
                                                    cx.notify();
                                                });
                                            })
                                            .child(icon(IconName::Server, 11., chrome.fg_soft))
                                            .child(match servers_view {
                                                ServersView::Together => "Together",
                                                ServersView::Isolated => "By server",
                                            }),
                                    ),
                            )
                            .when(
                                servers_view == ServersView::Isolated && !server_domains.is_empty(),
                                |col| {
                                    let mut row = div().px(px(4.)).flex().flex_wrap().gap(px(4.));
                                    for (s_ix, domain) in server_domains.iter().enumerate() {
                                        let app_srv = self.app.clone();
                                        let d = domain.clone();
                                        let is_sel = selected_server.as_ref() == Some(domain);
                                        let chip = div()
                                            .id(("srv-filter", s_ix))
                                            .px(px(8.))
                                            .py(px(3.))
                                            .rounded_full()
                                            .border_1()
                                            .text_size(px(11.))
                                            .font_semibold()
                                            .cursor_pointer()
                                            .on_click(move |_, _, cx| {
                                                app_srv.update(cx, |app, cx| {
                                                    app.coordinator.settings.active_server =
                                                        Some(d.clone());
                                                    let _ = app.coordinator.settings.save();
                                                    cx.notify();
                                                });
                                            });
                                        let chip = if is_sel {
                                            chip.bg(chrome.action)
                                                .border_color(chrome.action)
                                                .text_color(chrome.action_fg)
                                        } else {
                                            chip.bg(chrome.surface)
                                                .border_color(chrome.border_soft)
                                                .text_color(chrome.fg_muted)
                                                .hover(|s| s.bg(chrome.state_hover))
                                        };
                                        row = row.child(chip.child(domain.clone()));
                                    }
                                    col.child(row)
                                },
                            )
                            .child(rooms_col),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .px(px(6.))
                                    .text_size(px(11.))
                                    .font_bold()
                                    .text_color(chrome.fg_soft)
                                    .child("DIRECT MESSAGES"),
                            )
                            .child(dms_col),
                    ),
            )
            // Bottom profile / settings footer (60px)
            .child(
                div()
                    .h(px(60.))
                    .px(px(10.))
                    .border_t_1()
                    .border_color(chrome.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("sb-profile")
                            .flex_1()
                            .min_w_0()
                            .p(px(6.))
                            .rounded(px(10.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .cursor_pointer()
                            .hover(|s| s.bg(chrome.state_hover))
                            .on_click(move |_, _, cx| {
                                app_prof.update(cx, |app, cx| {
                                    app.modal = OverlayModal::Profile;
                                    cx.notify();
                                });
                            })
                            .child(
                                div()
                                    .relative()
                                    .child(avatar_circle(&own_nick, 32., &chrome))
                                    .child(div().absolute().right(px(-2.)).bottom(px(-2.)).child(
                                        presence_dot(presence_kind, 9., chrome.bg_rail, &chrome),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(chrome.fg)
                                            .child(own_nick),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(chrome.fg_soft)
                                            .child(status_label),
                                    ),
                            ),
                    )
                    .child(chrome_icon_btn(
                        "sb-prefs",
                        IconName::Settings,
                        &chrome,
                        move |_, _, cx| {
                            app_prefs.update(cx, |app, cx| {
                                app.modal = OverlayModal::Preferences;
                                cx.notify();
                            });
                        },
                    )),
            )
    }
}

fn chrome_icon_btn(
    id: &'static str,
    icon_name: IconName,
    chrome: &PolarTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Button)
        .w(px(28.))
        .h(px(28.))
        .rounded(px(8.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(chrome.state_hover))
        .on_click(on_click)
        .child(icon(icon_name, 15., chrome.fg_muted))
        .test_support()
}

fn chrome_menu_row(
    id: &'static str,
    icon_name: IconName,
    label: &'static str,
    chrome: &PolarTokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Button)
        .h(px(30.))
        .px(px(8.))
        .rounded(px(8.))
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .text_xs()
        .font_semibold()
        .text_color(chrome.fg)
        .hover(|s| s.bg(chrome.state_hover))
        .on_click(on_click)
        .child(icon(icon_name, 13., chrome.fg_muted))
        .child(label)
        .test_support()
}

fn render_media_lightbox(
    app: &Entity<AppModel>,
    state: MediaLightboxState,
    entry: Option<MediaCacheEntry>,
    tokens: &PolarTokens,
) -> impl IntoElement {
    let app_close = app.clone();
    let dims_label = match &entry {
        Some(MediaCacheEntry::Ready(_, w, h)) => Some(format!("{w}×{h}")),
        _ => None,
    };

    let body: AnyElement = match entry {
        Some(MediaCacheEntry::Ready(image, _, _)) => div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                img(ImageSource::Image(image))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element(),
        Some(MediaCacheEntry::Loading) => div()
            .text_sm()
            .text_color(tokens.fg_muted)
            .child("Loading media…")
            .into_any_element(),
        Some(MediaCacheEntry::Failed(err)) => div()
            .text_sm()
            .text_color(tokens.danger_text)
            .child(format!("Unable to display media: {err}"))
            .into_any_element(),
        None => div()
            .text_sm()
            .text_color(tokens.fg_muted)
            .child("Media unavailable")
            .into_any_element(),
    };

    div()
        .id("media-lightbox")
        .w(px(880.))
        .max_w_full()
        .rounded(px(20.))
        .bg(tokens.surface)
        .border_1()
        .border_color(tokens.border_soft)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(18.))
                .py(px(14.))
                .border_b_1()
                .border_color(tokens.border_soft)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .min_w_0()
                        .child(icon(IconName::Image, 16., tokens.action))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(tokens.fg)
                                .truncate()
                                .child(state.title),
                        )
                        .when_some(dims_label, |row, dims| {
                            row.child(
                                div()
                                    .px(px(8.))
                                    .py(px(2.))
                                    .rounded_full()
                                    .bg(tokens.surface)
                                    .border_1()
                                    .border_color(tokens.border_soft)
                                    .text_size(px(11.))
                                    .font_semibold()
                                    .text_color(tokens.fg_muted)
                                    .child(dims),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .when_some(state.open_url, |actions, url| {
                            actions.child(
                                Button::new("lightbox-open-browser")
                                    .secondary()
                                    .with_size(Size::Small)
                                    .icon(IconName::ExternalLink)
                                    .label("Open in Browser")
                                    .on_click(move |_, _, _| {
                                        let u = url.clone();
                                        runtime::spawn(async move {
                                            let _ = portals::open_external_url(&u).await;
                                        });
                                    }),
                            )
                        })
                        .child(chrome_icon_btn(
                            "lightbox-close",
                            IconName::X,
                            tokens,
                            move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            },
                        )),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(580.))
                .p(px(16.))
                .bg(tokens.bg)
                .flex()
                .items_center()
                .justify_center()
                .child(body),
        )
}
