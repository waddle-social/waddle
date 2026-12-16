//! Application dialogs: Preferences (`PreferencesView`), Keyboard Shortcuts
//! (`ShortcutsView`), and Fuzzy Quick Switcher (`QuickSwitcherView`).

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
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
use crate::theme::{init_polar_theme, polar_tokens, MONO_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal, SurfaceTab};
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

        let mut acc_col = div().flex().flex_col().gap(px(4.));
        for (ix, (key, jid, status)) in accounts.into_iter().enumerate() {
            let ent_rm = cx.entity().clone();
            acc_col = acc_col.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(format!("{jid} ({status})"))
                    .child(
                        Button::new(("pref-signout", ix))
                            .danger()
                            .with_size(Size::XSmall)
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
            .p(px(16.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(10.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("Preferences").text_sm().font_bold())
                    .child(
                        Button::new("pref-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Close")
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
                    .items_center()
                    .gap(px(6.))
                    .child(Label::new("Appearance:").text_xs().font_semibold())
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
                                    app.coordinator.settings.appearance = Appearance::System;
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
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(Label::new("Timeline Order:").text_xs().font_semibold())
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
                                    app.coordinator.settings.message_order = MessageOrder::Chat;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("mo-social")
                            .with_size(Size::XSmall)
                            .label("Social (Top)")
                            .with_variant(if settings.message_order == MessageOrder::Social {
                                gpui_kit::component::button::ButtonVariant::Primary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            })
                            .on_click(move |_, _, cx| {
                                app_soc.update(cx, |app, cx| {
                                    app.coordinator.settings.message_order = MessageOrder::Social;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(Label::new("Servers List:").text_xs().font_semibold())
                    .child(
                        Button::new("sv-tog")
                            .with_size(Size::XSmall)
                            .label("Together")
                            .with_variant(if settings.servers_view == ServersView::Together {
                                gpui_kit::component::button::ButtonVariant::Primary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            })
                            .on_click(move |_, _, cx| {
                                app_tog.update(cx, |app, cx| {
                                    app.coordinator.settings.servers_view = ServersView::Together;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("sv-iso")
                            .with_size(Size::XSmall)
                            .label("Isolated")
                            .with_variant(if settings.servers_view == ServersView::Isolated {
                                gpui_kit::component::button::ButtonVariant::Primary
                            } else {
                                gpui_kit::component::button::ButtonVariant::Secondary
                            })
                            .on_click(move |_, _, cx| {
                                app_iso.update(cx, |app, cx| {
                                    app.coordinator.settings.servers_view = ServersView::Isolated;
                                    let _ = app.coordinator.settings.save();
                                    cx.notify();
                                });
                            }),
                    ),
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
            )
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(Label::new("Signed-In Accounts").text_xs().font_semibold())
                            .child(
                                Button::new("pref-add-acc")
                                    .secondary()
                                    .with_size(Size::XSmall)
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

        let mut list = div().flex().flex_col().gap(px(6.));
        for (ix, item) in SHORTCUTS.iter().enumerate() {
            list = list.child(
                div()
                    .id(("sc-row", ix))
                    .flex()
                    .items_center()
                    .justify_between()
                    .py(px(4.))
                    .border_b_1()
                    .border_color(tokens.border_soft)
                    .child(Label::new(item.description).text_xs())
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(tokens.surface_code)
                            .font_family(MONO_FONT_FAMILY)
                            .text_xs()
                            .child(item.display),
                    ),
            );
        }

        div()
            .id("shortcuts-dialog")
            .role(Role::Dialog)
            .test_support()
            .p(px(16.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(10.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("Keyboard Shortcuts").text_sm().font_bold())
                    .child(
                        Button::new("sc-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Close")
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

        let mut list = div().flex().flex_col().gap(px(4.));
        for (ix, (label, target)) in items.into_iter().take(10).enumerate() {
            let app_go = self.app.clone();
            list = list.child(
                Button::new(("qs-item", ix))
                    .ghost()
                    .with_size(Size::Small)
                    .label(label)
                    .on_click(move |_, window, cx| {
                        let t = match &target {
                            SwitchTarget::Conversation(s) => SwitchTarget::Conversation(s.clone()),
                            SwitchTarget::Surface(tab) => SwitchTarget::Surface(*tab),
                        };
                        activate_switch_target(&app_go, t, window, cx);
                    }),
            );
        }

        div()
            .id("quick-switcher-dialog")
            .role(Role::Dialog)
            .test_support()
            .p(px(16.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .rounded(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("Quick Switcher").text_sm().font_bold())
                    .child(
                        Button::new("qs-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Close")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(Input::new(&self.query_input))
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
