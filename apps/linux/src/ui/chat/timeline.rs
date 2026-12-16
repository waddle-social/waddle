//! Virtualized chat timeline (`MessageScroller`) with Chat & Social ordering,
//! XEP-0394 markup + clickable verified URLs, XEP-0444 reactions, XEP-0448
//! attachment decrypt/save, XEP-0424/0425 markers, Jev safety scores,
//! pins drawer, and thread / sub-thread drawer.

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{InputEvent, Textarea, TextareaState},
        label::Label,
        message_scroller::MessageScroller,
        ActiveTheme, Sizable, Size, StyledExt, ThemeMode,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AnyElement, App, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Subscription, TestSupportExt, Window,
};
use waddle_client_session::{Delivery, TimelineItem};
use waddle_xmpp_client_ffi::WaddleMucAffiliation;

use crate::core::session::messaging::{
    available_message_actions, format_display_body, MarkupSpan, MarkupSpanKind, MessageAction,
    MessageActionContext,
};
use crate::core::session::{conversation_key, Conversation};
use crate::core::settings::MessageOrder;
use crate::platform::portals;
use crate::theme::{nick_color, polar_tokens, DISPLAY_FONT_FAMILY, MONO_FONT_FAMILY};
use crate::ui::app::{AppModel, AttachmentDecryptRequest, ReplyContext};
use crate::ui::brand::{avatar_circle, empty_state, icon, spot_conversation_image};

pub struct ChatTimelineView {
    app: Entity<AppModel>,
    thread_reply_input: Entity<TextareaState>,
    _sub: Subscription,
}

impl ChatTimelineView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let thread_reply_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 4)
                .placeholder("Reply in thread…")
        });
        let app_c = app.clone();
        let sub = cx.subscribe_in(
            &thread_reply_input,
            window,
            move |_, state, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = ev {
                    if !state.read(cx).is_composing() {
                        let txt = state.read(cx).value().to_string();
                        if !txt.trim().is_empty() {
                            app_c.update(cx, |app, cx| app.send_composer_text(txt, cx));
                            state.update(cx, |s, cx| s.set_value("", window, cx));
                        }
                    }
                }
            },
        );
        Self {
            app,
            thread_reply_input,
            _sub: sub,
        }
    }
}

impl gpui_kit::Render for ChatTimelineView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let dark = cx.theme().mode == ThemeMode::Dark;

        let (
            scroller,
            thread_scroller,
            order,
            is_muc,
            colorize,
            conv_jid,
            conv_key,
            active_thread,
            pinned_open,
            pins_list,
            search_active,
            search_results,
            can_pin,
            item_count,
            thread_count,
        ) = {
            let model = self.app.read(cx);
            let order = model.coordinator.settings.message_order;
            let colorize = model.coordinator.settings.colorize_names;
            let acc = model.coordinator.active();
            let conv_opt = acc.and_then(|a| {
                a.active_conversation
                    .as_deref()
                    .and_then(|k| a.conversations.iter().find(|c| c.key() == k))
                    .cloned()
            });
            let cjid = conv_opt.as_ref().map(|c| c.jid.clone()).unwrap_or_default();
            let ckey = conv_opt.as_ref().map(|c| c.key()).unwrap_or_default();
            let is_muc = conv_opt.as_ref().is_some_and(Conversation::is_muc);
            let count = acc
                .and_then(|a| a.timelines.get(&ckey))
                .map_or(0, |tl| tl.items().len());
            let th_count = model
                .active_thread
                .as_ref()
                .and_then(|t| {
                    let tk = conversation_key(&cjid, Some(t));
                    acc?.timelines.get(&tk).map(|tl| tl.items().len())
                })
                .unwrap_or(0);
            let pins = acc
                .and_then(|a| a.pins.by_room.get(&cjid).cloned())
                .unwrap_or_default();
            let aff = acc.and_then(|a| a.room_affiliations.get(&cjid).copied());
            let can_pin = acc.is_some_and(|a| a.pins.can_pin(&cjid, aff));
            (
                model.timeline_scroller.clone(),
                model.thread_scroller.clone(),
                order,
                is_muc,
                colorize,
                cjid,
                ckey,
                model.active_thread.clone(),
                model.pinned_panel_open,
                pins,
                model.search_active,
                model.search_results.clone(),
                can_pin,
                count,
                th_count,
            )
        };

        let app_rows = self.app.clone();
        let main_conv_key = conv_key.clone();
        let main_conv_jid = conv_jid.clone();

        let main_pane = if search_active && !search_results.is_empty() {
            let mut list = div()
                .id("search-results-list")
                .flex_1()
                .overflow_hidden()
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(8.));
            for (idx, hit) in search_results.iter().enumerate() {
                list = list.child(
                    div()
                        .id(("search-hit", idx))
                        .p(px(8.))
                        .rounded(px(8.))
                        .bg(tokens.surface)
                        .border_1()
                        .border_color(tokens.border_soft)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(Label::new(hit.sender.clone()).text_xs().font_semibold())
                                .child(
                                    Label::new(format_time_hm(hit.timestamp_ms))
                                        .text_xs()
                                        .text_color(tokens.fg_soft),
                                ),
                        )
                        .child(Label::new(hit.body.clone()).text_sm()),
                );
            }
            list.into_any_element()
        } else if item_count == 0 {
            div()
                .id("timeline-empty")
                .flex_1()
                .flex()
                .child(empty_state(
                    spot_conversation_image(),
                    "Start the conversation",
                    "Say hello below — messages, reactions, and threads stay in sync across devices.",
                    &tokens,
                ))
                .into_any_element()
        } else {
            MessageScroller::new("main-timeline", scroller.clone(), move |ix, _window, cx| {
                let model = app_rows.read(cx);
                let Some(acc) = model.coordinator.active() else {
                    return div().into_any_element();
                };
                let Some(tl) = acc.timelines.get(&main_conv_key) else {
                    return div().into_any_element();
                };
                let items = tl.items();
                let mapped_ix = match order {
                    MessageOrder::Chat => ix,
                    MessageOrder::Social => items.len().saturating_sub(1 + ix),
                };
                let Some(item) = items.get(mapped_ix) else {
                    return div().into_any_element();
                };
                let grouped = order == MessageOrder::Chat && tl.continues_group(mapped_ix, 0);
                render_message_card(
                    RenderCardCtx {
                        app_handle: &app_rows,
                        conv_key: &main_conv_key,
                        conv_jid: &main_conv_jid,
                        is_muc,
                        grouped,
                        can_pin,
                        dark,
                        colorize,
                    },
                    item,
                    mapped_ix,
                    cx,
                )
                .into_any_element()
            })
            .flex_1()
            .into_any_element()
        };

        let thread_key = active_thread
            .as_ref()
            .map(|t| conversation_key(&conv_jid, Some(t)))
            .unwrap_or_default();
        let app_thread = self.app.clone();
        let conv_jid_th = conv_jid.clone();

        div()
            .id("chat-timeline-region")
            .flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .when(pinned_open, |col| {
                        let app_close_pins = self.app.clone();
                        let mut bar = div()
                            .id("pins-drawer")
                            .px(px(16.))
                            .py(px(10.))
                            .bg(tokens.surface)
                            .border_b_1()
                            .border_color(tokens.border_soft)
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(icon(IconName::Pin, 13., tokens.gold_text))
                                            .child(
                                                Label::new("Pinned Messages").text_xs().font_bold(),
                                            ),
                                    )
                                    .child(
                                        Button::new("pins-close")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::X)
                                            .on_click(move |_, _, cx| {
                                                app_close_pins.update(cx, |app, cx| {
                                                    app.pinned_panel_open = false;
                                                    cx.notify();
                                                });
                                            }),
                                    ),
                            );
                        if pins_list.is_empty() {
                            bar = bar.child(
                                Label::new("No pinned messages in this room.")
                                    .text_xs()
                                    .text_color(tokens.fg_soft),
                            );
                        } else {
                            for pin in pins_list.iter().take(5) {
                                bar = bar.child(
                                    div()
                                        .px(px(10.))
                                        .py(px(6.))
                                        .rounded(px(8.))
                                        .bg(tokens.surface_2)
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .w(px(3.))
                                                .h(px(14.))
                                                .rounded_full()
                                                .bg(tokens.gold),
                                        )
                                        .child(
                                            Label::new(format!(
                                                "{} · pinned by {}",
                                                pin.target_stanza_id, pin.pinner_jid
                                            ))
                                            .text_xs()
                                            .text_color(tokens.fg_muted),
                                        ),
                                );
                            }
                        }
                        col.child(bar)
                    })
                    .child(main_pane),
            )
            .when_some(active_thread, |row, th| {
                let title = th.title.unwrap_or_else(|| format!("Thread {}", th.id));
                let app_close = self.app.clone();
                let tk = thread_key.clone();
                let cjid = conv_jid_th.clone();
                row.child(
                    div()
                        .id("thread-drawer")
                        .role(Role::Complementary)
                        .test_support()
                        .w(px(348.))
                        .h_full()
                        .border_l_1()
                        .border_color(tokens.border_soft)
                        .bg(tokens.surface)
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(56.))
                                .px(px(14.))
                                .border_b_1()
                                .border_color(tokens.border_soft)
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
                                        .child(icon(IconName::MessageSquare, 15., tokens.action))
                                        .child(
                                            div()
                                                .font_family(DISPLAY_FONT_FAMILY)
                                                .text_sm()
                                                .font_bold()
                                                .text_color(tokens.fg)
                                                .child(title),
                                        ),
                                )
                                .child(
                                    Button::new("thread-close")
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::X)
                                        .accessibility_label("Close thread")
                                        .on_click(move |_, _, cx| {
                                            app_close.update(cx, |app, cx| {
                                                app.active_thread = None;
                                                app.sync_scroller_counts(cx);
                                                cx.notify();
                                            });
                                        }),
                                ),
                        )
                        .child(if thread_count == 0 {
                            empty_state(
                                spot_conversation_image(),
                                "No replies yet",
                                "Reply below to start a focused thread.",
                                &tokens,
                            )
                            .into_any_element()
                        } else {
                            MessageScroller::new(
                                "thread-timeline",
                                thread_scroller.clone(),
                                move |ix, _, cx| {
                                    let model = app_thread.read(cx);
                                    let Some(acc) = model.coordinator.active() else {
                                        return div().into_any_element();
                                    };
                                    let Some(tl) = acc.timelines.get(&tk) else {
                                        return div().into_any_element();
                                    };
                                    let Some(item) = tl.items().get(ix) else {
                                        return div().into_any_element();
                                    };
                                    render_message_card(
                                        RenderCardCtx {
                                            app_handle: &app_thread,
                                            conv_key: &tk,
                                            conv_jid: &cjid,
                                            is_muc,
                                            grouped: false,
                                            can_pin,
                                            dark,
                                            colorize,
                                        },
                                        item,
                                        ix,
                                        cx,
                                    )
                                    .into_any_element()
                                },
                            )
                            .flex_1()
                            .into_any_element()
                        })
                        .child(
                            div()
                                .p(px(10.))
                                .border_t_1()
                                .border_color(tokens.border_soft)
                                .child(Textarea::new(&self.thread_reply_input)),
                        ),
                )
            })
    }
}

struct RenderCardCtx<'a> {
    app_handle: &'a Entity<AppModel>,
    conv_key: &'a str,
    conv_jid: &'a str,
    is_muc: bool,
    grouped: bool,
    can_pin: bool,
    dark: bool,
    colorize: bool,
}

fn render_message_card(
    ctx: RenderCardCtx<'_>,
    item: &TimelineItem,
    ix: usize,
    cx: &App,
) -> AnyElement {
    let RenderCardCtx {
        app_handle,
        conv_key,
        conv_jid,
        is_muc,
        grouped,
        can_pin,
        dark,
        colorize,
    } = ctx;
    let tokens = polar_tokens(cx);
    let model = app_handle.read(cx);
    let acc = model.coordinator.active();

    let ref_id = item
        .reference_id
        .clone()
        .unwrap_or_else(|| item.key.as_str().to_owned());
    let spans: Vec<MarkupSpan> = acc
        .and_then(|a| {
            item.correction_id
                .as_deref()
                .and_then(|cid| a.markup_index.get(conv_key, cid))
                .or_else(|| {
                    item.reference_id
                        .as_deref()
                        .and_then(|rid| a.markup_index.get(conv_key, rid))
                })
                .or_else(|| a.markup_index.get(conv_key, item.key.as_str()))
        })
        .map(|s| s.to_vec())
        .unwrap_or_default();
    let media_meta = acc
        .and_then(|a| {
            item.reference_id
                .as_deref()
                .and_then(|rid| a.media_index.get(conv_key, rid))
                .or_else(|| {
                    item.correction_id
                        .as_deref()
                        .and_then(|cid| a.media_index.get(conv_key, cid))
                })
                .or_else(|| a.media_index.get(conv_key, item.key.as_str()))
        })
        .cloned();
    let is_pinned = acc.is_some_and(|a| a.pins.is_pinned(conv_jid, &ref_id));

    let failed = item.delivery == Delivery::Failed;
    let can_retry = failed && !acc.is_some_and(|a| a.outbox.is_ephemeral_failed(item.key.as_str()));
    let is_moderator = acc.is_some_and(|a| {
        matches!(
            a.room_affiliations.get(conv_jid).copied(),
            Some(WaddleMucAffiliation::Owner | WaddleMucAffiliation::Admin)
        )
    });
    let actions = available_message_actions(MessageActionContext {
        own: item.own,
        retracted: item.retracted,
        is_muc,
        has_reference_id: item.reference_id.is_some(),
        has_correction_id: item.correction_id.is_some(),
        can_pin,
        is_pinned,
        is_moderator,
        failed,
        can_retry,
    });

    let (display_body, is_action) = format_display_body(&item.sender, &item.body);
    let name_color = if colorize {
        nick_color(item.author_id.as_deref().unwrap_or(&item.sender), dark)
    } else {
        tokens.fg
    };

    let grp = format!("msg-grp-{conv_key}-{ix}");
    let time_hm = format_time_hm(item.timestamp_ms);

    let mut card = div()
        .id(("msg", ix))
        .group(grp.clone())
        .relative()
        .w_full()
        .px(px(16.))
        .py(if grouped { px(3.) } else { px(8.) })
        .rounded(px(10.))
        .flex()
        .gap(px(12.))
        .hover(|s| s.bg(tokens.state_hover));

    // Avatar or hover-revealed grouped timestamp gutter.
    if !grouped {
        card = card.child(avatar_circle(&item.sender, 36., &tokens));
    } else {
        card = card.child(
            div()
                .w(px(36.))
                .pt(px(2.))
                .flex_shrink_0()
                .flex()
                .justify_center()
                .opacity(0.)
                .group_hover(grp.clone(), |s| s.opacity(1.))
                .text_size(px(11.))
                .text_color(tokens.fg_soft)
                .child(time_hm.clone()),
        );
    }

    let mut content = div().flex().flex_col().flex_1().min_w_0().gap(px(4.));

    if !grouped {
        let mut meta = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .text_sm()
                    .font_bold()
                    .text_color(name_color)
                    .child(item.sender.clone()),
            )
            .child(Label::new(time_hm).text_xs().text_color(tokens.fg_soft));
        if item.edited {
            meta = meta.child(Label::new("(edited)").text_xs().text_color(tokens.fg_soft));
        }
        if is_pinned {
            meta = meta.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(tokens.gold_subtle)
                    .text_color(tokens.gold_text)
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(11.))
                    .font_semibold()
                    .child(icon(IconName::Pin, 10., tokens.gold_text))
                    .child("Pinned"),
            );
        }
        if let Some(scores) = &item.scores {
            let _ = scores;
            meta = meta.child(
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(tokens.live_subtle)
                    .text_color(tokens.live_text)
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(11.))
                    .font_semibold()
                    .child(icon(IconName::Shield, 10., tokens.live_text))
                    .child("Verified"),
            );
        }
        content = content.child(meta);
    }

    if let Some(reply) = &item.reply {
        content = content.child(
            div()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(8.))
                .bg(tokens.surface_2)
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(3.))
                        .h(px(16.))
                        .rounded_full()
                        .bg(tokens.action_text)
                        .flex_shrink_0(),
                )
                .child(icon(IconName::Reply, 12., tokens.action_text))
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(tokens.action_text)
                        .child(reply.sender.clone().unwrap_or_else(|| "message".into())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(tokens.fg_muted)
                        .child(reply.snippet.clone().unwrap_or_default()),
                ),
        );
    }

    if item.retracted {
        content = content.child(
            div()
                .text_sm()
                .italic()
                .text_color(tokens.fg_soft)
                .child("This message was removed."),
        );
    } else if !display_body.is_empty() {
        content = content.child(render_markup_body(&display_body, &spans, is_action, cx));
    }

    // Attachments (encrypted XEP-0448 & plain XEP-0363/0446).
    for (att_ix, att) in item.attachments.iter().enumerate() {
        let label = att.name.clone().unwrap_or_else(|| "Attachment".to_owned());
        if att.encryption.is_some() {
            let app_dec = app_handle.clone();
            let attachment = att.clone();
            let fname = label.clone();
            content = content.child(
                div()
                    .p(px(10.))
                    .rounded(px(12.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(IconName::Lock, 14., tokens.live_text))
                            .child(Label::new(label).text_xs().font_semibold()),
                    )
                    .child(
                        Button::new(("att-dec", ix * 16 + att_ix))
                            .secondary()
                            .with_size(Size::XSmall)
                            .label("Decrypt & Save")
                            .on_click(move |_, _, cx| {
                                app_dec.update(cx, |app, cx| {
                                    app.decrypt_and_open_attachment(
                                        AttachmentDecryptRequest {
                                            attachment: attachment.clone(),
                                            filename: fname.clone(),
                                        },
                                        cx,
                                    );
                                });
                            }),
                    ),
            );
        } else {
            let open_u = att.url.clone();
            content = content.child(
                Button::new(("att-open", ix * 16 + att_ix))
                    .secondary()
                    .with_size(Size::XSmall)
                    .icon(IconName::Paperclip)
                    .label(label)
                    .on_click(move |_, _, _| {
                        let u = open_u.clone();
                        crate::core::runtime::spawn(async move {
                            let _ = portals::open_external_url(&u).await;
                        });
                    }),
            );
        }
    }

    if let Some(meta) = &media_meta {
        for (p_ix, preview) in meta.link_previews.iter().enumerate() {
            let resolved_url = preview
                .normalized_url
                .clone()
                .unwrap_or_else(|| preview.original_url.clone());
            let title = preview
                .title
                .clone()
                .unwrap_or_else(|| resolved_url.clone());
            let open_u = resolved_url.clone();
            content = content.child(
                div()
                    .id(("lp", ix.saturating_mul(1024).saturating_add(p_ix)))
                    .max_w(px(520.))
                    .p(px(10.))
                    .rounded(px(12.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border_soft)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .cursor_pointer()
                    .hover(|s| s.border_color(tokens.border))
                    .on_click(move |_, _, _| {
                        let u = open_u.clone();
                        crate::core::runtime::spawn(async move {
                            let _ = portals::open_external_url(&u).await;
                        });
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(3.))
                                    .h(px(28.))
                                    .rounded_full()
                                    .bg(tokens.border_strong)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(Label::new(title).text_xs().font_semibold())
                                    .child(
                                        Label::new(resolved_url)
                                            .text_xs()
                                            .text_color(tokens.fg_soft),
                                    ),
                            ),
                    )
                    .child(icon(IconName::ExternalLink, 13., tokens.fg_soft)),
            );
        }
    }

    // Reactions row (XEP-0444 capsules).
    if !item.reactions.is_empty() {
        let mut rrow = div().flex().flex_wrap().gap(px(6.)).pt(px(2.));
        for (rix, reaction) in item.reactions.iter().enumerate() {
            let app_r = app_handle.clone();
            let rid = ref_id.clone();
            let emoji = reaction.emoji.clone();
            let chip = div()
                .id(("react", ix * 32 + rix))
                .h(px(26.))
                .px(px(9.))
                .rounded_full()
                .border_1()
                .flex()
                .items_center()
                .gap(px(4.))
                .text_xs()
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    app_r.update(cx, |app, cx| {
                        app.toggle_reaction(&rid, &emoji, cx);
                    });
                });
            let chip = if reaction.own {
                chip.bg(tokens.action_subtle)
                    .border_color(tokens.action_text)
                    .text_color(tokens.fg)
                    .font_bold()
            } else {
                chip.bg(tokens.surface)
                    .border_color(tokens.border_soft)
                    .text_color(tokens.fg_muted)
                    .hover(|s| s.border_color(tokens.border))
            };
            rrow = rrow.child(
                chip.child(reaction.emoji.clone())
                    .child(reaction.count.to_string()),
            );
        }
        content = content.child(rrow);
    }

    // Delivery status or floating hover action bar.
    match item.delivery {
        Delivery::Sending => {
            content = content.child(Label::new("Sending…").text_xs().text_color(tokens.fg_soft));
        }
        Delivery::Failed => {
            let app_retry = app_handle.clone();
            let app_discard = app_handle.clone();
            let oid1 = item.key.as_str().to_owned();
            let oid2 = oid1.clone();
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Label::new("Failed to send")
                            .text_xs()
                            .text_color(tokens.danger_text),
                    )
                    .child(
                        Button::new(("retry", ix))
                            .secondary()
                            .with_size(Size::XSmall)
                            .icon(IconName::RefreshCw)
                            .label("Retry")
                            .on_click(move |_, _, cx| {
                                app_retry.update(cx, |app, cx| {
                                    app.retry_failed_message(&oid1, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("discard", ix))
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::Trash)
                            .label("Discard")
                            .on_click(move |_, _, cx| {
                                app_discard.update(cx, |app, cx| {
                                    app.discard_failed_message(&oid2, cx);
                                });
                            }),
                    ),
            );
        }
        _ => {
            if !actions.is_empty() {
                let mut arow = div()
                    .id(("msg-actions", ix))
                    .absolute()
                    .top(px(4.))
                    .right(px(12.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border)
                    .rounded(px(10.))
                    .shadow(tokens.elev_2())
                    .p(px(2.))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .opacity(0.)
                    .group_hover(grp, |s| s.opacity(1.));
                for act in actions {
                    let app_act = app_handle.clone();
                    let rid = ref_id.clone();
                    let sender_name = item.sender.clone();
                    let sender_jid = item
                        .author_id
                        .clone()
                        .unwrap_or_else(|| conv_jid.to_owned());
                    let body_copy = item.body.clone();
                    let corr_id = item.correction_id.clone().unwrap_or_else(|| ref_id.clone());
                    let act_clone = act.clone();
                    let btn = Button::new(("act", ix * 16 + act_index(&act)))
                        .ghost()
                        .with_size(Size::XSmall);
                    let btn = match act {
                        MessageAction::React => btn.label("👍").tooltip("React 👍"),
                        MessageAction::Reply => btn.icon(IconName::Reply).tooltip("Reply"),
                        MessageAction::OpenThread => {
                            btn.icon(IconName::MessageSquare).tooltip("Open thread")
                        }
                        MessageAction::Pin => btn.icon(IconName::Pin).tooltip("Pin message"),
                        MessageAction::Unpin => btn.icon(IconName::Pin).tooltip("Unpin message"),
                        MessageAction::Edit => btn.icon(IconName::Pencil).tooltip("Edit"),
                        MessageAction::Delete => btn.icon(IconName::Trash).tooltip("Delete"),
                        MessageAction::ModeratorRemove => {
                            btn.icon(IconName::X).tooltip("Remove message")
                        }
                        MessageAction::CopyText | MessageAction::Retry | MessageAction::Discard => {
                            continue;
                        }
                    };
                    arow = arow.child(btn.on_click(move |_, _, cx| {
                        app_act.update(cx, |app, cx| match act_clone {
                            MessageAction::React => {
                                app.toggle_reaction(&rid, "👍", cx);
                            }
                            MessageAction::Reply => {
                                let snippet = body_copy.chars().take(80).collect();
                                app.replying_to = Some(ReplyContext {
                                    id: rid.clone(),
                                    sender: sender_name.clone(),
                                    sender_jid: sender_jid.clone(),
                                    snippet,
                                });
                                cx.notify();
                            }
                            MessageAction::OpenThread => {
                                app.open_thread(
                                    rid.clone(),
                                    Some(format!("Thread · {sender_name}")),
                                    cx,
                                );
                            }
                            MessageAction::Pin | MessageAction::Unpin => {
                                app.toggle_pin(&rid, cx);
                            }
                            MessageAction::Edit => {
                                app.editing_message_id = Some(corr_id.clone());
                                cx.notify();
                            }
                            MessageAction::Delete => {
                                app.retract_message(&rid, cx);
                            }
                            MessageAction::ModeratorRemove => {
                                app.moderate_message(&rid, cx);
                            }
                            _ => {}
                        });
                    }));
                }
                card = card.child(arow);
            }
        }
    }

    card.child(content).into_any_element()
}

fn act_index(act: &MessageAction) -> usize {
    match act {
        MessageAction::React => 0,
        MessageAction::Reply => 1,
        MessageAction::OpenThread => 2,
        MessageAction::Pin | MessageAction::Unpin => 3,
        MessageAction::Edit => 4,
        MessageAction::Delete => 5,
        MessageAction::ModeratorRemove => 6,
        _ => 7,
    }
}

fn render_markup_body(body: &str, spans: &[MarkupSpan], is_action: bool, cx: &App) -> AnyElement {
    let tokens = polar_tokens(cx);
    if spans.is_empty() {
        let mut d = div().text_sm().text_color(tokens.fg).child(body.to_owned());
        if is_action {
            d = d.italic().text_color(tokens.fg_muted);
        }
        return d.into_any_element();
    }

    let chars: Vec<char> = body.chars().collect();
    let mut row = div().flex().flex_wrap().gap(px(2.)).text_sm();
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|s| s.start);

    let mut cursor = 0usize;
    for sp in sorted {
        let start = sp.start.min(chars.len());
        let end = sp.end.clamp(start, chars.len());
        if start < cursor {
            continue;
        }
        if start > cursor {
            let prefix: String = chars[cursor..start].iter().collect();
            row = row.child(div().child(prefix));
        }
        let seg: String = chars[start..end].iter().collect();
        let el: AnyElement = match sp.kind {
            MarkupSpanKind::Bold => div().font_bold().child(seg).into_any_element(),
            MarkupSpanKind::Italic => div().italic().child(seg).into_any_element(),
            MarkupSpanKind::Strikethrough => div().line_through().child(seg).into_any_element(),
            MarkupSpanKind::Code | MarkupSpanKind::CodeBlock => div()
                .font_family(MONO_FONT_FAMILY)
                .px(px(4.))
                .rounded(px(4.))
                .bg(tokens.surface_code)
                .child(seg)
                .into_any_element(),
            MarkupSpanKind::Blockquote => div()
                .pl(px(6.))
                .border_l_2()
                .border_color(tokens.border_strong)
                .text_color(tokens.fg_muted)
                .child(seg)
                .into_any_element(),
            MarkupSpanKind::Link => {
                let target_url = sp.uri.clone().unwrap_or_else(|| seg.clone());
                div()
                    .id(("link", start))
                    .text_color(tokens.action_text)
                    .underline()
                    .cursor_pointer()
                    .on_click(move |_, _, _| {
                        let u = target_url.clone();
                        crate::core::runtime::spawn(async move {
                            let _ = portals::open_external_url(&u).await;
                        });
                    })
                    .child(seg)
                    .into_any_element()
            }
        };
        row = row.child(el);
        cursor = end;
    }
    if cursor < chars.len() {
        let tail: String = chars[cursor..].iter().collect();
        row = row.child(div().child(tail));
    }
    row.into_any_element()
}

fn format_time_hm(ts_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}
