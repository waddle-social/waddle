//! Inbox surface (XEP-0430): unread conversations sorted by recency,
//! single mark-read, mark-all-read, and direct jump into the thread/room.

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        label::Label,
        scroll::ScrollableElement,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{ParentElement, Styled},
    px, AnyElement, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, TestSupportExt, Window,
};

use crate::core::runtime;
use crate::core::session::presence::display_name_for_jid;
use crate::theme::polar_tokens;
use crate::ui::app::AppModel;
use crate::ui::brand::{avatar_circle, empty_state, section_header, spot_empty_image, unread_pill};

pub struct InboxView {
    app: Entity<AppModel>,
}

impl InboxView {
    pub fn new(app: Entity<AppModel>, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { app }
    }

    fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        self.app.update(cx, |app, cx| {
            if let Some(acc) = app.coordinator.active_mut() {
                let targets: Vec<(String, Option<String>)> = acc
                    .inbox
                    .entries
                    .iter()
                    .map(|e| (e.partner.clone(), e.thread_id.clone()))
                    .collect();
                acc.inbox.mark_all_read_local();
                if let Some(sess) = &acc.session {
                    let client = Arc::clone(&sess.client);
                    runtime::spawn(async move {
                        for (partner, tid) in targets {
                            let _ = client.mark_inbox_read(partner, tid).await;
                        }
                    });
                }
            }
            cx.notify();
        });
    }
}

impl gpui_kit::Render for InboxView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let entries = self
            .app
            .read(cx)
            .coordinator
            .active()
            .map(|a| a.inbox.entries.clone())
            .unwrap_or_default();
        let ent_all = cx.entity().clone();

        let mark_all_btn: Option<AnyElement> = (!entries.is_empty()).then(|| {
            Button::new("inbox-mark-all")
                .secondary()
                .with_size(Size::Small)
                .icon(IconName::CheckCheck)
                .label("Mark All Read")
                .on_click(move |_, _, cx| {
                    ent_all.update(cx, |v, cx| v.mark_all_read(cx));
                })
                .into_any_element()
        });

        let root = div()
            .id("inbox-view")
            .role(Role::Region)
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(tokens.bg)
            .flex()
            .flex_col()
            .child(section_header(
                "Inbox",
                Some("Unread rooms, threads, and direct messages".into()),
                IconName::Inbox,
                mark_all_btn,
                &tokens,
            ));

        if entries.is_empty() {
            return root.child(empty_state(
                spot_empty_image(),
                "All caught up!",
                "You have no unread rooms, threads, or direct messages right now.",
                &tokens,
            ));
        }

        let mut list = div()
            .id("inbox-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(px(20.))
            .flex()
            .flex_col()
            .gap(px(10.));
        for (ix, entry) in entries.into_iter().enumerate() {
            let app_open = self.app.clone();
            let app_read = self.app.clone();
            let partner_open = entry.partner.clone();
            let partner_read = entry.partner.clone();
            let tid_read = entry.thread_id.clone();
            let label = display_name_for_jid(&entry.partner);
            let preview = entry
                .preview
                .unwrap_or_else(|| "Unread activity".to_owned());

            list = list.child(
                div()
                    .id(("inbox-row", ix))
                    .p(px(14.))
                    .rounded(px(14.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border_soft)
                    .shadow(tokens.elev_1())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .hover(|s| s.border_color(tokens.border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(12.))
                            .min_w_0()
                            .child(avatar_circle(&label, 38., &tokens))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(Label::new(label).text_sm().font_bold())
                                            .child(unread_pill(
                                                entry.unread as usize,
                                                false,
                                                &tokens,
                                            )),
                                    )
                                    .child(
                                        Label::new(preview).text_xs().text_color(tokens.fg_muted),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new(("inbox-open", ix))
                                    .primary()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::ArrowRight)
                                    .label("Open")
                                    .on_click(move |_, window, cx| {
                                        let target = partner_open.clone();
                                        app_open.update(cx, |app, cx| {
                                            app.select_conversation(&target, Some(window), cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("inbox-read", ix))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Check)
                                    .label("Read")
                                    .on_click(move |_, _, cx| {
                                        let p = partner_read.clone();
                                        let t = tid_read.clone();
                                        app_read.update(cx, |app, cx| {
                                            if let Some(acc) = app.coordinator.active_mut() {
                                                acc.inbox.mark_read_local(&p, t.as_deref());
                                                if let Some(sess) = &acc.session {
                                                    let cli = Arc::clone(&sess.client);
                                                    let p2 = p.clone();
                                                    let t2 = t.clone();
                                                    runtime::spawn(async move {
                                                        let _ = cli.mark_inbox_read(p2, t2).await;
                                                    });
                                                }
                                            }
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            );
        }
        root.child(list)
    }
}
