//! Active conversation header bar: title/privacy pill, search, pins, notification
//! mode switcher, 1:1 Call trigger, and Room Details trigger.

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Subscription, Window,
};
use waddle_xmpp_client_ffi::WaddleNotifyMode;

use crate::core::session::Flavor;
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal};
use crate::ui::brand::{avatar_circle, icon};

pub struct ChatHeaderView {
    app: Entity<AppModel>,
    search_input: Entity<InputState>,
    _sub: Subscription,
}

impl ChatHeaderView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Search messages in conversation…"));
        let app_c = app.clone();
        let sub = cx.subscribe_in(
            &search_input,
            window,
            move |_, state, ev: &InputEvent, _, cx| match ev {
                InputEvent::Change | InputEvent::PressEnter { .. } => {
                    let q = state.read(cx).value().to_string();
                    app_c.update(cx, |app, cx| app.start_search(q, cx));
                }
                _ => {}
            },
        );
        Self {
            app,
            search_input,
            _sub: sub,
        }
    }
}

impl gpui_kit::Render for ChatHeaderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let (conv_opt, search_active, search_count, pinned_open, notify_mode, has_thread) = {
            let model = self.app.read(cx);
            let conv = model.coordinator.active().and_then(|acc| {
                acc.active_conversation
                    .as_deref()
                    .and_then(|k| acc.conversations.iter().find(|c| c.key() == k))
                    .cloned()
            });
            let mode = conv.as_ref().and_then(|c| {
                model
                    .coordinator
                    .active()?
                    .notify_modes
                    .get(&c.jid)
                    .copied()
            });
            (
                conv,
                model.search_active,
                model.search_results.len(),
                model.pinned_panel_open,
                mode,
                model.active_thread.is_some(),
            )
        };

        let Some(conv) = conv_opt else {
            return div()
                .id("chat-header-empty")
                .h(px(56.))
                .px(px(20.))
                .flex()
                .items_center()
                .gap(px(10.))
                .border_b_1()
                .border_color(tokens.border_soft)
                .bg(tokens.surface)
                .child(
                    div()
                        .w(px(32.))
                        .h(px(32.))
                        .rounded(px(10.))
                        .bg(tokens.surface_2)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::Hash, 15., tokens.fg_soft)),
                )
                .child(
                    Label::new("Select a room or direct message")
                        .text_sm()
                        .text_color(tokens.fg_muted),
                );
        };

        let is_dm = !conv.is_muc();
        let mode_label = match notify_mode {
            Some(WaddleNotifyMode::Always) => "All",
            Some(WaddleNotifyMode::Never) => "Muted",
            _ => "Mentions",
        };
        let notify_icon = match notify_mode {
            Some(WaddleNotifyMode::Never) => IconName::BellOff,
            _ => IconName::Bell,
        };
        let leading_badge: AnyElement = if is_dm {
            avatar_circle(&conv.name, 34., &tokens).into_any_element()
        } else {
            let room_icon = if conv.members_only == Some(true) {
                IconName::Lock
            } else if conv.flavor == Flavor::Forum {
                IconName::MessageSquare
            } else {
                IconName::Hash
            };
            div()
                .w(px(34.))
                .h(px(34.))
                .rounded(px(10.))
                .bg(tokens.surface_2)
                .border_1()
                .border_color(tokens.border_soft)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .child(icon(room_icon, 16., tokens.fg_muted))
                .into_any_element()
        };

        let app_notify = self.app.clone();
        let app_pins = self.app.clone();
        let app_search = self.app.clone();
        let app_search_close = self.app.clone();
        let app_details = self.app.clone();
        let app_call = self.app.clone();
        let app_thread = self.app.clone();
        let search_input = self.search_input.clone();
        let details_jid = conv.jid.clone();
        let call_jid = conv.jid.clone();

        let _ = window;

        div()
            .id("chat-header")
            .role(Role::Toolbar)
            .flex()
            .flex_col()
            .bg(tokens.surface)
            .border_b_1()
            .border_color(tokens.border_soft)
            .child(
                div()
                    .h(px(56.))
                    .px(px(20.))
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
                            .child(leading_badge)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .font_family(DISPLAY_FONT_FAMILY)
                                                    .text_size(px(17.))
                                                    .font_bold()
                                                    .text_color(tokens.fg)
                                                    .child(conv.name.clone()),
                                            )
                                            .when(conv.flavor == Flavor::Forum, |r| {
                                                r.child(pill(
                                                    "Forum",
                                                    tokens.surface_2,
                                                    tokens.fg_muted,
                                                ))
                                            })
                                            .when(conv.members_only == Some(true), |r| {
                                                r.child(pill(
                                                    "Private",
                                                    tokens.gold_subtle,
                                                    tokens.gold_text,
                                                ))
                                            }),
                                    )
                                    .child(
                                        Label::new(conv.jid).text_xs().text_color(tokens.fg_soft),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .when(is_dm, |row| {
                                row.child(
                                    Button::new("hdr-call")
                                        .primary()
                                        .with_size(Size::Small)
                                        .icon(IconName::Phone)
                                        .label("Call")
                                        .accessibility_label("Start voice call")
                                        .on_click(move |_, _, cx| {
                                            let peer = call_jid.clone();
                                            app_call.update(cx, |app, cx| {
                                                app.start_1on1_call(peer, cx);
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new("hdr-notify")
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(notify_icon)
                                    .label(mode_label)
                                    .tooltip(format!(
                                        "Notifications: {mode_label} (click to cycle)"
                                    ))
                                    .accessibility_label("Cycle notification preference")
                                    .on_click(move |_, _, cx| {
                                        app_notify.update(cx, |app, cx| {
                                            app.cycle_notification_mode(cx);
                                        });
                                    }),
                            )
                            .child({
                                let b = Button::new("hdr-pins")
                                    .with_size(Size::Small)
                                    .icon(IconName::Pin)
                                    .tooltip(if pinned_open {
                                        "Hide pinned messages"
                                    } else {
                                        "Pinned messages"
                                    })
                                    .accessibility_label("Toggle pinned messages");
                                let b = if pinned_open {
                                    b.secondary()
                                } else {
                                    b.ghost()
                                };
                                b.on_click(move |_, _, cx| {
                                    app_pins.update(cx, |app, cx| {
                                        app.pinned_panel_open = !app.pinned_panel_open;
                                        cx.notify();
                                    });
                                })
                            })
                            .child({
                                let b = Button::new("hdr-search")
                                    .with_size(Size::Small)
                                    .icon(IconName::Search)
                                    .tooltip("Search conversation (Ctrl+F)")
                                    .accessibility_label("Search conversation");
                                let b = if search_active {
                                    b.secondary()
                                } else {
                                    b.ghost()
                                };
                                b.on_click(move |_, window, cx| {
                                    let opening = !app_search.read(cx).search_active;
                                    app_search.update(cx, |app, cx| {
                                        app.search_active = opening;
                                        if !opening {
                                            app.search_results.clear();
                                            app.search_query.clear();
                                        }
                                        cx.notify();
                                    });
                                    if opening {
                                        search_input.focus_handle(cx).focus(window, cx);
                                    }
                                })
                            })
                            .when(!is_dm, |row| {
                                row.child(
                                    Button::new("hdr-details")
                                        .ghost()
                                        .with_size(Size::Small)
                                        .icon(IconName::Info)
                                        .tooltip("Room details & members")
                                        .accessibility_label("Room details and members")
                                        .on_click(move |_, _, cx| {
                                            let jid = details_jid.clone();
                                            app_details.update(cx, |app, cx| {
                                                app.modal = OverlayModal::RoomDetails(jid);
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .when(has_thread, |row| {
                                row.child(
                                    Button::new("hdr-close-thread")
                                        .secondary()
                                        .with_size(Size::Small)
                                        .icon(IconName::X)
                                        .label("Thread")
                                        .on_click(move |_, _, cx| {
                                            app_thread.update(cx, |app, cx| {
                                                app.active_thread = None;
                                                app.sync_scroller_counts(cx);
                                                cx.notify();
                                            });
                                        }),
                                )
                            }),
                    ),
            )
            .when(search_active, |col| {
                col.child(
                    div()
                        .id("chat-search-bar")
                        .px(px(20.))
                        .py(px(8.))
                        .bg(tokens.surface_2)
                        .border_t_1()
                        .border_color(tokens.border_soft)
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(icon(IconName::Search, 14., tokens.fg_soft))
                        .child(div().flex_1().child(Input::new(&self.search_input)))
                        .child(
                            div()
                                .px(px(8.))
                                .py(px(2.))
                                .rounded_full()
                                .bg(tokens.surface)
                                .border_1()
                                .border_color(tokens.border_soft)
                                .text_xs()
                                .text_color(tokens.fg_muted)
                                .child(format!("{search_count} matches")),
                        )
                        .child(
                            Button::new("hdr-search-close")
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::X)
                                .accessibility_label("Close search")
                                .on_click(move |_, _, cx| {
                                    app_search_close.update(cx, |app, cx| {
                                        app.search_active = false;
                                        app.search_results.clear();
                                        app.search_query.clear();
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
    }
}

fn pill(text: &'static str, bg: gpui_kit::Hsla, fg: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .px(px(7.))
        .py(px(2.))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(11.))
        .font_semibold()
        .child(text)
}
