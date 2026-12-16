//! Inbox surface (XEP-0430): unread conversations sorted by recency,
//! single mark-read, mark-all-read, and direct jump into the thread/room.

use std::sync::Arc;

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{ParentElement, Styled},
    px, Context, Entity, InteractiveElement, IntoElement, Role, StatefulInteractiveElement,
    TestSupportExt, Window,
};

use crate::core::runtime;
use crate::core::session::presence::display_name_for_jid;
use crate::theme::polar_tokens;
use crate::ui::app::AppModel;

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

        let mut root = div()
            .id("inbox-view")
            .role(Role::Region)
            .test_support()
            .flex_1()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(Label::new("Inbox").text_lg().font_bold())
                    .child(
                        Button::new("inbox-mark-all")
                            .secondary()
                            .with_size(Size::Small)
                            .label("Mark All Read")
                            .on_click(move |_, _, cx| {
                                ent_all.update(cx, |v, cx| v.mark_all_read(cx));
                            }),
                    ),
            );

        if entries.is_empty() {
            return root.child(
                div().flex_1().flex().items_center().justify_center().child(
                    Label::new("All caught up! No unread conversations.")
                        .text_sm()
                        .text_color(tokens.fg_muted),
                ),
            );
        }

        let mut list = div().flex().flex_col().gap(px(6.));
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
                    .p(px(10.))
                    .rounded(px(8.))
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
                            .flex_col()
                            .min_w_0()
                            .child(
                                Label::new(format!("{label} ({} unread)", entry.unread))
                                    .text_sm()
                                    .font_semibold(),
                            )
                            .child(Label::new(preview).text_xs().text_color(tokens.fg_muted)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(
                                Button::new(("inbox-open", ix))
                                    .primary()
                                    .with_size(Size::XSmall)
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
                                    .label("Mark Read")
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
        root = root.child(list);
        root
    }
}
