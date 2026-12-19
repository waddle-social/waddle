//! Application dialogs: Preferences (`PreferencesView`), Keyboard Shortcuts
//! (`ShortcutsView`), and Fuzzy Quick Switcher (`QuickSwitcherView`).

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        scroll::ScrollableElement,
        switch::Switch,
        Sizable, Size, StyledExt, ThemeMode,
    },
    div,
    prelude::{ParentElement, Styled},
    px, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Subscription, TestSupportExt, Window,
};

use crate::core::accounts::AccountKey;
use crate::core::keyring::CredentialStore;
use crate::core::runtime;
use crate::core::session::presence::display_name_for_jid;
use crate::core::settings::{Appearance, MessageOrder, ServersView};
use crate::platform::portals;
use crate::theme::{init_polar_theme, polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal, SurfaceTab};
use crate::ui::brand::{avatar_circle, icon, kbd_cap};
use crate::ui::shortcuts::SHORTCUTS;

pub struct PreferencesView {
    app: Entity<AppModel>,
}

impl PreferencesView {
    pub fn new(app: Entity<AppModel>, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { app }
    }

    fn forget_account(&mut self, key: AccountKey, window: &mut Window, cx: &mut Context<Self>) {
        let account_opt = self
            .app
            .read(cx)
            .coordinator
            .accounts
            .get(&key)
            .map(|a| a.stored.clone());
        if let Some(account) = account_opt {
            runtime::spawn(async move {
                if let Ok(store) = CredentialStore::open().await {
                    let _ = store.remove(&account).await;
                }
            });
        }
        let open_auth = self.app.update(cx, |app, _cx| {
            app.clear_account_media_cache(&key);
            app.coordinator.remove_account(&key);
            if app.coordinator.accounts.is_empty() {
                app.modal = OverlayModal::None;
                true
            } else {
                false
            }
        });
        if open_auth {
            self.app.update(cx, |app, cx| {
                app.open_auth_flow(None, false, window, cx);
            });
        } else {
            self.app.update(cx, |_, cx| cx.notify());
        }
    }
}

impl gpui_kit::Render for PreferencesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let (settings, accounts) = {
            let m = self.app.read(cx);
            let list: Vec<(AccountKey, String, String)> = m
                .coordinator
                .registry
                .order
                .iter()
                .filter_map(|k| {
                    let acc = m.coordinator.accounts.get(k)?;
                    Some((
                        k.clone(),
                        acc.stored.session.jid.to_string(),
                        acc.status().label().to_owned(),
                    ))
                })
                .collect();
            (m.coordinator.settings.clone(), list)
        };

        let app_close = self.app.clone();
        let app_sys = self.app.clone();
        let app_lgt = self.app.clone();
        let app_drk = self.app.clone();
        let app_chat = self.app.clone();
        let app_soc = self.app.clone();
        let app_tog = self.app.clone();
        let app_iso = self.app.clone();
        let app_notif = self.app.clone();
        let app_ment = self.app.clone();
        let app_col = self.app.clone();
        let app_add = self.app.clone();

        let mut acc_col = div().flex().flex_col().gap(px(6.));
        for (ix, (key, jid, status)) in accounts.into_iter().enumerate() {
            let ent_rm = cx.entity().clone();
            acc_col = acc_col.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(10.))
                    .bg(tokens.surface_2)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(avatar_circle(&jid, 26., &tokens))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(Label::new(jid).text_xs().font_semibold())
                                    .child(Label::new(status).text_xs().text_color(tokens.fg_soft)),
                            ),
                    )
                    .child(
                        Button::new(("pref-signout", ix))
                            .danger()
                            .with_size(Size::XSmall)
                            .icon(IconName::LogOut)
                            .label("Sign Out")
                            .on_click(move |_, window, cx| {
                                ent_rm
                                    .update(cx, |v, cx| v.forget_account(key.clone(), window, cx));
                            }),
                    ),
            );
        }

        div()
            .id("preferences-dialog")
            .role(Role::Dialog)
            .test_support()
            .w(px(520.))
            .max_w_full()
            .p(px(22.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(20.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(IconName::Settings, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Preferences"),
                            ),
                    )
                    .child(
                        Button::new("pref-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close preferences")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_bold()
                            .text_color(tokens.fg_soft)
                            .child("APPEARANCE"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("ap-sys")
                                    .with_size(Size::XSmall)
                                    .label("System")
                                    .with_variant(if settings.appearance == Appearance::System {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .on_click(move |_, window, cx| {
                                        app_sys.update(cx, |app, cx| {
                                            app.coordinator.settings.appearance =
                                                Appearance::System;
                                            let _ = app.coordinator.settings.save();
                                            cx.notify();
                                        });
                                        let app_c = app_sys.clone();
                                        let win = window.window_handle();
                                        cx.spawn(async move |cx| {
                                            let mode = portals::read_system_theme_mode().await;
                                            let _ = cx.update_window(win, |_, w, cx| {
                                                init_polar_theme(mode, Some(w), cx);
                                            });
                                            app_c.update(cx, |app, cx| {
                                                app.last_system_theme = mode;
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    }),
                            )
                            .child(
                                Button::new("ap-light")
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Sun)
                                    .label("Daylight")
                                    .with_variant(if settings.appearance == Appearance::Light {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .on_click(move |_, window, cx| {
                                        app_lgt.update(cx, |app, cx| {
                                            app.coordinator.settings.appearance = Appearance::Light;
                                            let _ = app.coordinator.settings.save();
                                            app.apply_appearance(Some(window), cx);
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("ap-dark")
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Moon)
                                    .label("Night")
                                    .with_variant(if settings.appearance == Appearance::Dark {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .on_click(move |_, window, cx| {
                                        app_drk.update(cx, |app, cx| {
                                            app.coordinator.settings.appearance = Appearance::Dark;
                                            let _ = app.coordinator.settings.save();
                                            init_polar_theme(ThemeMode::Dark, Some(window), cx);
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_bold()
                            .text_color(tokens.fg_soft)
                            .child("TIMELINE & SERVERS"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("mo-chat")
                                    .with_size(Size::XSmall)
                                    .label("Chat (Bottom)")
                                    .with_variant(if settings.message_order == MessageOrder::Chat {
                                        gpui_kit::component::button::ButtonVariant::Primary
                                    } else {
                                        gpui_kit::component::button::ButtonVariant::Secondary
                                    })
                                    .on_click(move |_, _, cx| {
                                        app_chat.update(cx, |app, cx| {
                                            app.coordinator.settings.message_order =
                                                MessageOrder::Chat;
                                            let _ = app.coordinator.settings.save();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("mo-social")
                                    .with_size(Size::XSmall)
                                    .label("Social (Top)")
                                    .with_variant(
                                        if settings.message_order == MessageOrder::Social {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        },
                                    )
                                    .on_click(move |_, _, cx| {
                                        app_soc.update(cx, |app, cx| {
                                            app.coordinator.settings.message_order =
                                                MessageOrder::Social;
                                            let _ = app.coordinator.settings.save();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("sv-tog")
                                    .with_size(Size::XSmall)
                                    .label("Together")
                                    .with_variant(
                                        if settings.servers_view == ServersView::Together {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        },
                                    )
                                    .on_click(move |_, _, cx| {
                                        app_tog.update(cx, |app, cx| {
                                            app.coordinator.settings.servers_view =
                                                ServersView::Together;
                                            let _ = app.coordinator.settings.save();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("sv-iso")
                                    .with_size(Size::XSmall)
                                    .label("Isolated")
                                    .with_variant(
                                        if settings.servers_view == ServersView::Isolated {
                                            gpui_kit::component::button::ButtonVariant::Primary
                                        } else {
                                            gpui_kit::component::button::ButtonVariant::Secondary
                                        },
                                    )
                                    .on_click(move |_, _, cx| {
                                        app_iso.update(cx, |app, cx| {
                                            app.coordinator.settings.servers_view =
                                                ServersView::Isolated;
                                            let _ = app.coordinator.settings.save();
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_bold()
                            .text_color(tokens.fg_soft)
                            .child("NOTIFICATIONS & PRIVACY"),
                    )
                    .child(
                        Switch::new("pref-notifs")
                            .checked(settings.notifications)
                            .label("Enable desktop notifications")
                            .on_change(move |c, _, cx| {
                                let v = *c;
                                app_notif.update(cx, |app, cx| {
                                    app.coordinator.settings.notifications = v;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Switch::new("pref-mentions-only")
                            .checked(settings.rooms_mentions_only)
                            .label("Default rooms to @mentions only")
                            .on_change(move |c, _, cx| {
                                let v = *c;
                                app_ment.update(cx, |app, cx| {
                                    app.coordinator.settings.rooms_mentions_only = v;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Switch::new("pref-colorize")
                            .checked(settings.colorize_names)
                            .label("XEP-0392 consistent nickname colors")
                            .on_change(move |c, _, cx| {
                                let v = *c;
                                app_col.update(cx, |app, cx| {
                                    app.coordinator.settings.colorize_names = v;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_bold()
                                    .text_color(tokens.fg_soft)
                                    .child("ACCOUNTS"),
                            )
                            .child(
                                Button::new("pref-add-acc")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Plus)
                                    .label("Add Account")
                                    .on_click(move |_, window, cx| {
                                        app_add.update(cx, |app, cx| {
                                            app.modal = OverlayModal::None;
                                            app.open_auth_flow(None, true, window, cx);
                                        });
                                    }),
                            ),
                    )
                    .child(acc_col),
            )
    }
}

pub struct ShortcutsView {
    app: Entity<AppModel>,
}

impl ShortcutsView {
    pub fn new(app: Entity<AppModel>, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { app }
    }
}

impl gpui_kit::Render for ShortcutsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let app_close = self.app.clone();

        let mut list = div()
            .id("sc-list")
            .max_h(px(420.))
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap(px(4.));
        for (ix, item) in SHORTCUTS.iter().enumerate() {
            list = list.child(
                div()
                    .id(("sc-row", ix))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .hover(|s| s.bg(tokens.state_hover))
                    .child(Label::new(item.description).text_xs().text_color(tokens.fg))
                    .child(kbd_cap(item.display, &tokens)),
            );
        }

        div()
            .id("shortcuts-dialog")
            .role(Role::Dialog)
            .test_support()
            .w(px(520.))
            .max_w_full()
            .p(px(22.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(20.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(IconName::Keyboard, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Keyboard Shortcuts"),
                            ),
                    )
                    .child(
                        Button::new("sc-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close shortcuts")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(list)
    }
}

enum SwitchTarget {
    Conversation(String),
    Surface(SurfaceTab),
}

pub struct QuickSwitcherView {
    app: Entity<AppModel>,
    query_input: Entity<InputState>,
    _sub: Subscription,
}

impl QuickSwitcherView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Jump to room, person, or view…"));
        let app_c = app.clone();
        let sub = cx.subscribe_in(
            &query_input,
            window,
            move |_, state, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    let q = state.read(cx).value().to_string();
                    let matches = matching_targets(&app_c, &q, cx);
                    if let Some((_, target)) = matches.into_iter().next() {
                        activate_switch_target(&app_c, target, window, cx);
                    }
                }
            },
        );
        Self {
            app,
            query_input,
            _sub: sub,
        }
    }

    pub fn focus_query(&self, cx: &gpui_kit::App) -> gpui_kit::FocusHandle {
        self.query_input.focus_handle(cx)
    }
}

impl gpui_kit::Render for QuickSwitcherView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let q = self.query_input.read(cx).value().to_string();
        let items = matching_targets(&self.app, &q, cx);
        let app_close = self.app.clone();

        let mut list = div()
            .id("qs-list")
            .max_h(px(340.))
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap(px(2.));
        for (ix, (label, target)) in items.into_iter().take(12).enumerate() {
            let app_go = self.app.clone();
            let icon_name = match &target {
                SwitchTarget::Surface(SurfaceTab::Inbox) => IconName::Inbox,
                SwitchTarget::Surface(SurfaceTab::People) => IconName::Users,
                SwitchTarget::Surface(SurfaceTab::Feed) => IconName::Compass,
                SwitchTarget::Surface(SurfaceTab::Calendar) => IconName::Calendar,
                SwitchTarget::Surface(SurfaceTab::Chat) => IconName::Hash,
                SwitchTarget::Conversation(s) if s.contains("@muc") || s.contains("conference") => {
                    IconName::Hash
                }
                SwitchTarget::Conversation(_) => IconName::User,
            };
            list = list.child(
                div()
                    .id(("qs-item", ix))
                    .h(px(36.))
                    .px(px(10.))
                    .rounded(px(10.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.state_hover))
                    .on_click(move |_, window, cx| {
                        let t = match &target {
                            SwitchTarget::Conversation(s) => SwitchTarget::Conversation(s.clone()),
                            SwitchTarget::Surface(tab) => SwitchTarget::Surface(*tab),
                        };
                        activate_switch_target(&app_go, t, window, cx);
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .min_w_0()
                            .child(icon(icon_name, 14., tokens.fg_muted))
                            .child(div().text_sm().text_color(tokens.fg).child(label)),
                    )
                    .child(icon(IconName::CornerDownLeft, 12., tokens.fg_soft)),
            );
        }

        div()
            .id("quick-switcher-dialog")
            .role(Role::Dialog)
            .test_support()
            .w(px(520.))
            .max_w_full()
            .p(px(16.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(20.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon(IconName::Search, 16., tokens.fg_soft))
                    .child(div().flex_1().child(Input::new(&self.query_input)))
                    .child(kbd_cap("Esc", &tokens))
                    .child(
                        Button::new("qs-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close quick switcher")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(div().h(px(1.)).w_full().bg(tokens.border_soft))
            .child(list)
    }
}

fn matching_targets(
    app: &Entity<AppModel>,
    query: &str,
    cx: &gpui_kit::App,
) -> Vec<(String, SwitchTarget)> {
    let q = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    for (label, tab) in [
        ("Inbox", SurfaceTab::Inbox),
        ("People & Directory", SurfaceTab::People),
        ("Feed & Stories", SurfaceTab::Feed),
        ("Calendar", SurfaceTab::Calendar),
    ] {
        if q.is_empty() || label.to_ascii_lowercase().contains(&q) {
            out.push((format!("View: {label}"), SwitchTarget::Surface(tab)));
        }
    }
    if let Some(acc) = app.read(cx).coordinator.active() {
        for conv in &acc.conversations {
            if q.is_empty()
                || conv.name.to_ascii_lowercase().contains(&q)
                || conv.jid.to_ascii_lowercase().contains(&q)
            {
                out.push((
                    format!("{} ({})", conv.name, conv.jid),
                    SwitchTarget::Conversation(conv.key()),
                ));
            }
        }
        for c in &acc.roster {
            let label = c
                .name
                .clone()
                .unwrap_or_else(|| display_name_for_jid(&c.jid));
            if q.is_empty()
                || label.to_ascii_lowercase().contains(&q)
                || c.jid.to_ascii_lowercase().contains(&q)
            {
                out.push((
                    format!("Person: {label} ({})", c.jid),
                    SwitchTarget::Conversation(c.jid.clone()),
                ));
            }
        }
    }
    out
}

fn activate_switch_target(
    app: &Entity<AppModel>,
    target: SwitchTarget,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    app.update(cx, |app, cx| {
        app.modal = OverlayModal::None;
        match target {
            SwitchTarget::Conversation(ck) => app.select_conversation(&ck, Some(window), cx),
            SwitchTarget::Surface(tab) => {
                app.surface = tab;
                cx.notify();
            }
        }
    });
}
