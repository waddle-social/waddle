//! Dedicated 1:1 Voice Call dialog: peer info, call phase & elapsed duration,
//! Answer / Decline controls, Mute toggle, LiveKit `PlatformAudio` input /
//! output device switchers, and Hang Up.

use std::time::Instant;

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        label::Label,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, Context, Entity, InteractiveElement, IntoElement, Role, StatefulInteractiveElement,
    TestSupportExt, Window,
};

use crate::core::session::calls::CallPhase;
use crate::core::session::presence::display_name_for_jid;
use crate::theme::polar_tokens;
use crate::ui::app::{AppModel, OverlayModal};

pub struct CallsView {
    app: Entity<AppModel>,
}

impl CallsView {
    pub fn new(app: Entity<AppModel>, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { app }
    }
}

impl gpui_kit::Render for CallsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let (slot_opt, inputs, outputs, sel_in, sel_out) = {
            let m = self.app.read(cx);
            (
                m.coordinator.calls.engine.slot.clone(),
                m.coordinator.calls.inputs.clone(),
                m.coordinator.calls.outputs.clone(),
                m.coordinator.calls.selected_input.clone(),
                m.coordinator.calls.selected_output.clone(),
            )
        };
        let app_close = self.app.clone();

        let Some(slot) = slot_opt else {
            return div()
                .id("calls-dialog")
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
                        .child(Label::new("Voice Call").text_sm().font_bold())
                        .child(
                            Button::new("call-close")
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
                    Label::new("No active call.")
                        .text_sm()
                        .text_color(tokens.fg_muted),
                )
                .into_any_element();
        };

        let elapsed = slot
            .started_at
            .map(|t| {
                let secs = Instant::now().saturating_duration_since(t).as_secs();
                format!("{:02}:{:02}", secs / 60, secs % 60)
            })
            .unwrap_or_else(|| "00:00".into());

        let app_ans = self.app.clone();
        let app_dec = self.app.clone();
        let app_mute = self.app.clone();
        let app_hang = self.app.clone();
        let sid_ans = slot.sid.clone();
        let sid_dec = slot.sid.clone();

        let mut in_row = div().flex().flex_wrap().gap(px(4.));
        for (ix, dev) in inputs.iter().enumerate() {
            let app_d = self.app.clone();
            let id = dev.id.clone();
            let selected = sel_in.as_deref() == Some(dev.id.as_str());
            let btn = Button::new(("in-dev", ix))
                .with_size(Size::XSmall)
                .label(dev.name.clone());
            let btn = if selected {
                btn.primary()
            } else {
                btn.secondary()
            };
            in_row = in_row.child(btn.on_click(move |_, _, cx| {
                let id_c = id.clone();
                app_d.update(cx, |app, cx| {
                    app.coordinator.calls.selected_input = Some(id_c.clone());
                    if let Some(media) = &app.coordinator.calls.media {
                        media.select_input(id_c);
                    }
                    cx.notify();
                });
            }));
        }

        let mut out_row = div().flex().flex_wrap().gap(px(4.));
        for (ix, dev) in outputs.iter().enumerate() {
            let app_d = self.app.clone();
            let id = dev.id.clone();
            let selected = sel_out.as_deref() == Some(dev.id.as_str());
            let btn = Button::new(("out-dev", ix))
                .with_size(Size::XSmall)
                .label(dev.name.clone());
            let btn = if selected {
                btn.primary()
            } else {
                btn.secondary()
            };
            out_row = out_row.child(btn.on_click(move |_, _, cx| {
                let id_c = id.clone();
                app_d.update(cx, |app, cx| {
                    app.coordinator.calls.selected_output = Some(id_c.clone());
                    if let Some(media) = &app.coordinator.calls.media {
                        media.select_output(id_c);
                    }
                    cx.notify();
                });
            }));
        }

        div()
            .id("calls-dialog")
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
                    .child(
                        Label::new(format!(
                            "Call with {}",
                            display_name_for_jid(&slot.peer_jid)
                        ))
                        .text_sm()
                        .font_bold(),
                    )
                    .child(
                        Button::new("call-close-btn")
                            .ghost()
                            .with_size(Size::XSmall)
                            .label("Minimize")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                Label::new(format!(
                    "{} · {:?} · {}",
                    slot.peer_jid, slot.phase, elapsed
                ))
                .text_xs()
                .text_color(tokens.fg_muted),
            )
            .when_some(slot.end_reason.clone(), |c, reason| {
                c.child(Label::new(reason).text_xs().text_color(tokens.danger_text))
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .when(slot.phase == CallPhase::IncomingRinging, |row| {
                        row.child(
                            Button::new("call-answer")
                                .primary()
                                .with_size(Size::Small)
                                .label("Answer")
                                .on_click(move |_, _, cx| {
                                    let sid = sid_ans.clone();
                                    app_ans.update(cx, |app, cx| {
                                        let fx = app
                                            .coordinator
                                            .calls
                                            .engine
                                            .answer_incoming(&sid, Instant::now());
                                        app.coordinator
                                            .calls
                                            .execute_effects(fx, &app.coordinator.accounts);
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            Button::new("call-decline")
                                .danger()
                                .with_size(Size::Small)
                                .label("Decline")
                                .on_click(move |_, _, cx| {
                                    let sid = sid_dec.clone();
                                    app_dec.update(cx, |app, cx| {
                                        let fx = app
                                            .coordinator
                                            .calls
                                            .engine
                                            .decline_incoming(&sid, Instant::now());
                                        app.coordinator
                                            .calls
                                            .execute_effects(fx, &app.coordinator.accounts);
                                        app.modal = OverlayModal::None;
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .child(
                        Button::new("call-mute")
                            .secondary()
                            .with_size(Size::Small)
                            .label(if slot.muted { "Unmute Mic" } else { "Mute Mic" })
                            .on_click(move |_, _, cx| {
                                app_mute.update(cx, |app, cx| {
                                    app.coordinator.calls.engine.toggle_mute();
                                    let muted = app
                                        .coordinator
                                        .calls
                                        .engine
                                        .slot
                                        .as_ref()
                                        .is_some_and(|s| s.muted);
                                    if let Some(media) = &app.coordinator.calls.media {
                                        media.set_muted(muted);
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("call-hangup")
                            .danger()
                            .with_size(Size::Small)
                            .label("Hang Up")
                            .on_click(move |_, _, cx| {
                                app_hang.update(cx, |app, cx| {
                                    let fx = app.coordinator.calls.engine.hangup(Instant::now());
                                    app.coordinator
                                        .calls
                                        .execute_effects(fx, &app.coordinator.accounts);
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .when(!inputs.is_empty(), |c| {
                c.child(Label::new("Input Device").text_xs().font_semibold())
                    .child(in_row)
            })
            .when(!outputs.is_empty(), |c| {
                c.child(Label::new("Output Device").text_xs().font_semibold())
                    .child(out_row)
            })
            .into_any_element()
    }
}
