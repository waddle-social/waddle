//! Main adaptive desktop shell: account rail, collapsible sidebar, reconnect
//! banner, compact active-call HUD, surface switcher, and modal overlay layer.

use gpui_kit::{
    component::{
        avatar::Avatar,
        badge::Badge,
        button::{Button, ButtonVariants},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, TestSupportExt, Window,
};

use crate::core::accounts::AccountStatus;
use crate::core::session::calls::CallPhase;
use crate::core::session::{connection_banner_text, ConversationKind};
use crate::core::settings::ServersView;
use crate::theme::{avatar_tint_index, polar_tokens};
use crate::ui::app::{AppModel, OverlayModal, SurfaceTab};
use crate::ui::chat::ChatWorkspaceView;
use crate::ui::media::{GifPickerView, StickerPickerView};
use crate::ui::people::{PeopleView, PersonSheetView, ProfileDialogView};
use crate::ui::rooms::{CreateRoomView, RemoteServersView, RoomDetailsView};
use crate::ui::shortcuts::{
    EscapeOverlay, FocusComposer, QuickSwitcher, ShowShortcuts, SwitchAccount1, SwitchAccount2,
    SwitchAccount3, SwitchAccount4, SwitchAccount5, SwitchAccount6, SwitchAccount7, SwitchAccount8,
    SwitchAccount9, ToggleSidebar,
};

pub struct WaddleWindow {
    pub app: Entity<AppModel>,
    chat: Entity<ChatWorkspaceView>,
    people: Entity<PeopleView>,
    gif_picker: Entity<GifPickerView>,
    sticker_picker: Entity<StickerPickerView>,
    profile_dialog: Entity<ProfileDialogView>,
    create_room: Entity<CreateRoomView>,
    remote_servers: Entity<RemoteServersView>,
    room_details: Option<(String, Entity<RoomDetailsView>)>,
    person_sheet: Option<(String, Entity<PersonSheetView>)>,
    show_plus_menu: bool,
}

impl WaddleWindow {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let chat = cx.new(|cx| ChatWorkspaceView::new(app.clone(), window, cx));
        let people = cx.new(|cx| PeopleView::new(app.clone(), window, cx));
        let gif_picker = cx.new(|cx| GifPickerView::new(app.clone(), window, cx));
        let sticker_picker = cx.new(|cx| StickerPickerView::new(app.clone(), window, cx));
        let profile_dialog = cx.new(|cx| ProfileDialogView::new(app.clone(), window, cx));
        let create_room = cx.new(|cx| CreateRoomView::new(app.clone(), window, cx));
        let remote_servers = cx.new(|cx| RemoteServersView::new(app.clone(), window, cx));
        Self {
            app,
            chat,
            people,
            gif_picker,
            sticker_picker,
            profile_dialog,
            create_room,
            remote_servers,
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
            modal_fallback_title,
            room_details_target,
            person_sheet_target,
            modal_kind_tag,
        ) = {
            let model = self.app.read(cx);
            let banner = model.coordinator.active().and_then(|acc| {
                connection_banner_text(acc.status(), acc.reconnect.state()).map(str::to_owned)
            });
            let slot = model.coordinator.calls.engine.slot.clone();
            let (mtitle, rd_jid, ps_jid, kind_tag) = match &model.modal {
                OverlayModal::None => (None, None, None, 0),
                OverlayModal::GifPicker => (None, None, None, 1),
                OverlayModal::StickerPicker => (None, None, None, 2),
                OverlayModal::Profile => (None, None, None, 3),
                OverlayModal::CreateRoom => (None, None, None, 4),
                OverlayModal::RemoteServers => (None, None, None, 5),
                OverlayModal::RoomDetails(j) => (None, Some(j.clone()), None, 6),
                OverlayModal::PersonSheet(j) => (None, None, Some(j.clone()), 7),
                OverlayModal::QuickSwitcher => (Some("Quick Switcher (Ctrl+K)"), None, None, 8),
                OverlayModal::Preferences => (Some("Preferences"), None, None, 8),
                OverlayModal::Shortcuts => (Some("Keyboard Shortcuts"), None, None, 8),
                OverlayModal::Admin => (Some("Admin Console"), None, None, 8),
                OverlayModal::Calls => (Some("Voice Call"), None, None, 8),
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
                mtitle,
                rd_jid,
                ps_jid,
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
        let show_rail = accounts_len >= 2;
        let app_for_rail = self.app.clone();
        let app_add_acc = self.app.clone();
        let chat_focus = self.chat.clone();

        let mut shell = div()
            .id("waddle-root")
            .role(Role::Main)
            .test_support()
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
            .on_action(cx.listener(|this, _: &QuickSwitcher, _, cx| {
                this.app.update(cx, |app, cx| {
                    app.modal = OverlayModal::QuickSwitcher;
                    cx.notify();
                });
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
            .on_action(cx.listener(|t, _: &SwitchAccount1, _, cx| t.switch_account_slot(0, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount2, _, cx| t.switch_account_slot(1, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount3, _, cx| t.switch_account_slot(2, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount4, _, cx| t.switch_account_slot(3, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount5, _, cx| t.switch_account_slot(4, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount6, _, cx| t.switch_account_slot(5, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount7, _, cx| t.switch_account_slot(6, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount8, _, cx| t.switch_account_slot(7, cx)))
            .on_action(cx.listener(|t, _: &SwitchAccount9, _, cx| t.switch_account_slot(8, cx)));

        // 1. Multi-account rail (shown automatically when >= 2 accounts exist).
        if show_rail {
            let model = self.app.read(cx);
            let mut rail = div()
                .id("account-rail")
                .role(Role::Navigation)
                .w(px(56.))
                .h_full()
                .py(px(10.))
                .bg(tokens.bg_rail)
                .border_r_1()
                .border_color(tokens.border_soft)
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.));

            for (ix, key) in account_keys.iter().enumerate() {
                if let Some(acc) = model.coordinator.accounts.get(key) {
                    let selected = active_key.as_ref() == Some(key);
                    let ring_color = match acc.status() {
                        AccountStatus::Connected => tokens.presence_available,
                        AccountStatus::Offline => tokens.warning,
                        AccountStatus::NeedsSignIn => tokens.danger,
                        _ => tokens.border,
                    };
                    let tint = tokens.avatar_tints[avatar_tint_index(&acc.own_nick())];
                    let unread = acc.total_unread() as usize;
                    let key_c = key.clone();
                    let app_sw = app_for_rail.clone();
                    rail =
                        rail.child(
                            div()
                                .id(("acc-rail", ix))
                                .p(px(2.))
                                .rounded(px(999.))
                                .border_2()
                                .border_color(if selected { ring_color } else { tint })
                                .cursor_pointer()
                                .on_click(move |_, _, cx| {
                                    app_sw.update(cx, |app, cx| app.select_account(&key_c, cx));
                                })
                                .child(Badge::new().count(unread).child(
                                    Avatar::new().name(acc.own_nick()).with_size(Size::Small),
                                )),
                        );
                }
            }
            rail = rail.child(
                Button::new("rail-add-account")
                    .ghost()
                    .with_size(Size::Small)
                    .label("+")
                    .accessibility_label("Add another account")
                    .on_click(move |_, window, cx| {
                        app_add_acc.update(cx, |app, cx| {
                            app.open_auth_flow(None, true, window, cx);
                        });
                    }),
            );
            shell = shell.child(rail);
        }

        // 2. Collapsible sidebar.
        if !sidebar_collapsed {
            shell = shell.child(self.render_sidebar(servers_view, active_server, surface, cx));
        }

        // 3. Main workspace column (banners, active call HUD, active surface, overlay modal).
        let app_retry = self.app.clone();
        let app_dismiss_err = self.app.clone();
        let app_close_modal = self.app.clone();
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
                        .p(px(6.))
                        .border_b_1()
                        .border_color(tokens.border_soft)
                        .bg(tokens.surface)
                        .child(
                            Button::new("expand-sidebar")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Show Sidebar")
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
                        .px(px(14.))
                        .py(px(8.))
                        .bg(tokens.action_subtle)
                        .border_b_1()
                        .border_color(tokens.border_soft)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new(msg).text_xs().text_color(tokens.action_text))
                        .child(
                            Button::new("banner-retry")
                                .secondary()
                                .with_size(Size::XSmall)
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
                        .px(px(14.))
                        .py(px(6.))
                        .bg(tokens.danger_subtle)
                        .border_b_1()
                        .border_color(tokens.danger)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new(msg).text_xs().text_color(tokens.danger_text))
                        .child(
                            Button::new("dismiss-status-banner")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Dismiss")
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
                    .px(px(14.))
                    .py(px(8.))
                    .bg(tokens.live_subtle)
                    .border_b_1()
                    .border_color(tokens.live)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new(format!("Call with {} · {:?}", slot.peer_jid, slot.phase))
                            .text_xs()
                            .font_semibold()
                            .text_color(tokens.live_text),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(
                                Button::new("hud-mute")
                                    .secondary()
                                    .with_size(Size::XSmall)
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
            SurfaceTab::Inbox => {
                surface_placeholder("Inbox", "Unread conversations sorted by recency", cx)
            }
            SurfaceTab::Feed => surface_placeholder(
                "Community Feed & Stories",
                "Updates and active stories across your spaces",
                cx,
            ),
            SurfaceTab::Calendar => {
                surface_placeholder("Calendar", "90-day community agenda and RSVP manager", cx)
            }
            SurfaceTab::People => self.people.clone().into_any_element(),
        });

        match modal_kind_tag {
            1 => main_col = main_col.child(self.gif_picker.clone()),
            2 => main_col = main_col.child(self.sticker_picker.clone()),
            3 => main_col = main_col.child(self.profile_dialog.clone()),
            4 => main_col = main_col.child(self.create_room.clone()),
            5 => main_col = main_col.child(self.remote_servers.clone()),
            6 => {
                if let Some((_, rd)) = &self.room_details {
                    main_col = main_col.child(rd.clone());
                }
            }
            7 => {
                if let Some((_, ps)) = &self.person_sheet {
                    main_col = main_col.child(ps.clone());
                }
            }
            _ => {
                if let Some(title) = modal_fallback_title {
                    main_col = main_col.child(
                        div()
                            .id("modal-overlay-bar")
                            .px(px(16.))
                            .py(px(12.))
                            .bg(tokens.surface_2)
                            .border_t_1()
                            .border_color(tokens.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(Label::new(title).text_sm().font_semibold())
                            .child(
                                Button::new("modal-close")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .label("Close (Esc)")
                                    .on_click(move |_, _, cx| {
                                        app_close_modal.update(cx, |app, cx| {
                                            app.modal = OverlayModal::None;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    );
                }
            }
        }

        shell.child(main_col).into_any_element()
    }
}

impl WaddleWindow {
    fn render_sidebar(
        &mut self,
        servers_view: ServersView,
        active_server: Option<String>,
        surface: SurfaceTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let model = self.app.read(cx);
        let acc = model.coordinator.active();
        let header_title = acc
            .map(|a| a.own_domain())
            .unwrap_or_else(|| "Waddle".into());
        let inbox_unread = acc.map_or(0, |a| a.inbox.total_unread as usize);
        let own_nick = acc.map(|a| a.own_nick()).unwrap_or_else(|| "Me".into());
        let status_label = acc
            .map(|a| match a.presence.mode {
                crate::core::session::presence::PresenceMode::Automatic => "Online (Auto)",
                crate::core::session::presence::PresenceMode::Online => "Online",
                crate::core::session::presence::PresenceMode::Away => "Away",
                crate::core::session::presence::PresenceMode::Dnd => "Do not disturb",
            })
            .unwrap_or("Offline");
        let convs = acc.map(|a| a.conversations.clone()).unwrap_or_default();
        let active_conv = acc.and_then(|a| a.active_conversation.clone());

        let app_plus = cx.entity().clone();
        let app_collapse = self.app.clone();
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

        let mut rooms_col = div().flex().flex_col().gap(px(2.));
        let mut dms_col = div().flex().flex_col().gap(px(2.));

        for (ix, conv) in convs.iter().enumerate() {
            if servers_view == ServersView::Isolated {
                if let Some(target_srv) = &active_server {
                    if conv.server_domain.as_ref() != Some(target_srv) {
                        continue;
                    }
                }
            }
            let selected = active_conv.as_deref() == Some(conv.key().as_str());
            let app_pick = self.app.clone();
            let ckey = conv.key();
            let prefix = if conv.kind == ConversationKind::Room {
                "# "
            } else {
                "@ "
            };
            let btn =
                Button::new(("conv-item", ix))
                    .with_size(Size::Small)
                    .label(if conv.unread > 0 {
                        format!("{prefix}{} ({})", conv.name, conv.unread)
                    } else {
                        format!("{prefix}{}", conv.name)
                    });
            let btn = if selected && surface == SurfaceTab::Chat {
                btn.secondary()
            } else {
                btn.ghost()
            }
            .on_click(move |_, window, cx| {
                app_pick.update(cx, |app, cx| {
                    app.select_conversation(&ckey, Some(window), cx);
                });
            });

            if conv.kind == ConversationKind::Room {
                rooms_col = rooms_col.child(btn);
            } else {
                dms_col = dms_col.child(btn);
            }
        }

        div()
            .id("waddle-sidebar")
            .role(Role::Navigation)
            .w(px(264.))
            .h_full()
            .bg(tokens.surface)
            .border_r_1()
            .border_color(tokens.border_soft)
            .flex()
            .flex_col()
            .child(
                div()
                    .p(px(12.))
                    .border_b_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new(header_title).font_semibold())
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(
                                Button::new("sb-plus")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("+")
                                    .accessibility_label("Workspace menu")
                                    .on_click(move |_, _, cx| {
                                        app_plus.update(cx, |w, cx| {
                                            w.show_plus_menu = !w.show_plus_menu;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("sb-collapse")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("‹")
                                    .accessibility_label("Collapse sidebar")
                                    .on_click(move |_, _, cx| {
                                        app_collapse.update(cx, |app, cx| {
                                            app.sidebar_collapsed = true;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
            .when(self.show_plus_menu, |col| {
                col.child(
                    div()
                        .p(px(8.))
                        .bg(tokens.surface_2)
                        .border_b_1()
                        .border_color(tokens.border_soft)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            Button::new("menu-new-room")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("New Room")
                                .on_click(move |_, _, cx| {
                                    app_new_room.update(cx, |app, cx| {
                                        app.modal = OverlayModal::CreateRoom;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("menu-remote-servers")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Remote Servers")
                                .on_click(move |_, _, cx| {
                                    app_remote.update(cx, |app, cx| {
                                        app.modal = OverlayModal::RemoteServers;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("menu-add-account")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Add Account")
                                .on_click(move |_, window, cx| {
                                    app_add_acc.update(cx, |app, cx| {
                                        app.open_auth_flow(None, true, window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("menu-shortcuts")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Shortcuts")
                                .on_click(move |_, _, cx| {
                                    app_shortcuts.update(cx, |app, cx| {
                                        app.modal = OverlayModal::Shortcuts;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            // Primary navigation tabs
            .child(
                div()
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .border_b_1()
                    .border_color(tokens.border_soft)
                    .child(
                        Button::new("nav-inbox")
                            .with_size(Size::Small)
                            .label(if inbox_unread > 0 {
                                format!("Inbox ({inbox_unread})")
                            } else {
                                "Inbox".into()
                            })
                            .with_variant(if surface == SurfaceTab::Inbox {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .on_click(move |_, _, cx| {
                                app_inbox.update(cx, |app, cx| {
                                    app.surface = SurfaceTab::Inbox;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("nav-people")
                            .with_size(Size::Small)
                            .label("People")
                            .with_variant(if surface == SurfaceTab::People {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .on_click(move |_, _, cx| {
                                app_people.update(cx, |app, cx| {
                                    app.surface = SurfaceTab::People;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("nav-feed")
                            .with_size(Size::Small)
                            .label("Feed & Stories")
                            .with_variant(if surface == SurfaceTab::Feed {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .on_click(move |_, _, cx| {
                                app_feed.update(cx, |app, cx| {
                                    app.surface = SurfaceTab::Feed;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("nav-calendar")
                            .with_size(Size::Small)
                            .label("Calendar")
                            .with_variant(if surface == SurfaceTab::Calendar {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Ghost
                            })
                            .on_click(move |_, _, cx| {
                                app_cal.update(cx, |app, cx| {
                                    app.surface = SurfaceTab::Calendar;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("nav-servers-mode")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label(match servers_view {
                                ServersView::Together => "Servers: Together",
                                ServersView::Isolated => "Servers: Isolated",
                            })
                            .on_click(move |_, _, cx| {
                                app_toggle_srv.update(cx, |app, cx| {
                                    app.coordinator.settings.servers_view =
                                        match app.coordinator.settings.servers_view {
                                            ServersView::Together => ServersView::Isolated,
                                            ServersView::Isolated => ServersView::Together,
                                        };
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    ),
            )
            // Rooms & Direct Messages
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                Label::new("ROOMS")
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(tokens.fg_soft),
                            )
                            .child(rooms_col),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                Label::new("DIRECT MESSAGES")
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(tokens.fg_soft),
                            )
                            .child(dms_col),
                    ),
            )
            // Bottom profile / settings footer
            .child(
                div()
                    .p(px(10.))
                    .border_t_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("sb-profile")
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                app_prof.update(cx, |app, cx| {
                                    app.modal = OverlayModal::Profile;
                                    cx.notify();
                                });
                            })
                            .child(Avatar::new().name(own_nick.clone()).with_size(Size::Small))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(Label::new(own_nick).text_xs().font_semibold())
                                    .child(
                                        Label::new(status_label)
                                            .text_xs()
                                            .text_color(tokens.fg_soft),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("sb-prefs")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Prefs")
                            .accessibility_label("Open preferences")
                            .on_click(move |_, _, cx| {
                                app_prefs.update(cx, |app, cx| {
                                    app.modal = OverlayModal::Preferences;
                                    cx.notify();
                                });
                            }),
                    ),
            )
    }
}

fn surface_placeholder(
    title: &'static str,
    subtitle: &'static str,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let tokens = polar_tokens(cx);
    div()
        .id("surface-placeholder")
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .child(Label::new(title).text_lg().font_bold())
        .child(Label::new(subtitle).text_sm().text_color(tokens.fg_muted))
        .into_any_element()
}
