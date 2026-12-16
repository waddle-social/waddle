//! Multi-line message composer (`Textarea`) with CJK IME submit guard, XEP-0394
//! formatting toolbar, `@` mention & `/` / XEP-0050 Ad-Hoc autocomplete popup,
//! XEP-0004 data-form modal, XEP-0085 typing indicator, and attachment tray.

use std::collections::HashMap;
use std::time::Instant;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        label::Label,
        switch::Switch,
        Sizable, Size, StyledExt,
    },
    div, img,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, App, AppContext, Context, Entity, FocusHandle, Focusable, ImageSource, InteractiveElement,
    IntoElement, KeyDownEvent, ObjectFit, Role, StatefulInteractiveElement, StyledImage,
    Subscription, Window,
};
use waddle_xmpp_client_ffi::WaddleExtensionFieldType;

use crate::core::runtime;
use crate::core::session::media::is_local_image_path;
use crate::core::session::messaging::{
    apply_format_edit, slash_suggestions, spans_to_markers, FormatKind, MentionCandidate,
    SlashSuggestion,
};
use crate::core::session::presence::display_name_for_jid;
use crate::platform::portals;
use crate::theme::{polar_tokens, MONO_FONT_FAMILY};
use crate::ui::app::{AppModel, MediaCacheEntry, MediaFetchRequest, OverlayModal};
use crate::ui::brand::{avatar_circle, icon};

enum SuggestionItem {
    Mention(MentionCandidate),
    Slash(SlashSuggestion),
}

pub struct ChatComposerView {
    app: Entity<AppModel>,
    input: Entity<TextareaState>,
    suggestions: Vec<SuggestionItem>,
    selected_ix: usize,
    last_synced_edit_id: Option<String>,
    cmd_modal_key: Option<(String, String)>,
    cmd_inputs: HashMap<String, Entity<InputState>>,
    _sub: Subscription,
}

impl ChatComposerView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 5)
                .placeholder("Write a message… (Enter to send, Shift+Enter for newline)")
        });
        let app_c = app.clone();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, state, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::Change => {
                        let val = state.read(cx).value().to_string();
                        this.refresh_suggestions(&val, cx);
                        if !val.is_empty() {
                            app_c.update(cx, |app, _| app.send_local_chat_state(true));
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        // CJK IME guard: never submit while an IME preedit composition is active,
                        // nor while the autocomplete popup is open and selecting a token.
                        if state.read(cx).is_composing() {
                            return;
                        }
                        if !this.suggestions.is_empty() {
                            this.apply_selected_suggestion(window, cx);
                            return;
                        }
                        let txt = state.read(cx).value().to_string();
                        if !txt.trim().is_empty() || !app_c.read(cx).pending_attachments.is_empty()
                        {
                            app_c.update(cx, |app, cx| app.send_composer_text(txt, cx));
                            state.update(cx, |s, cx| s.set_value("", window, cx));
                            this.suggestions.clear();
                            this.last_synced_edit_id = None;
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            },
        );
        Self {
            app,
            input,
            suggestions: Vec::new(),
            selected_ix: 0,
            last_synced_edit_id: None,
            cmd_modal_key: None,
            cmd_inputs: HashMap::new(),
            _sub: sub,
        }
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut App) {
        self.input.focus_handle(cx).focus(window, cx);
    }

    fn sync_command_modal_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let modal_opt = self.app.read(cx).command_modal.clone();
        let next_key = modal_opt
            .as_ref()
            .map(|m| (m.service_jid.clone(), m.node.clone()));
        if next_key == self.cmd_modal_key {
            return;
        }
        self.cmd_modal_key = next_key;
        self.cmd_inputs.clear();
        if let Some(modal) = modal_opt {
            for field in &modal.fields {
                if field.blocked
                    || matches!(
                        field.field_type,
                        WaddleExtensionFieldType::TextPrivate
                            | WaddleExtensionFieldType::Boolean
                            | WaddleExtensionFieldType::ListSingle
                            | WaddleExtensionFieldType::Fixed
                            | WaddleExtensionFieldType::Hidden
                    )
                {
                    continue;
                }
                let initial = modal
                    .values
                    .get(&field.var)
                    .map(|v| v.join(", "))
                    .unwrap_or_default();
                let placeholder = field.label.clone().unwrap_or_else(|| field.var.clone());
                let st = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                if !initial.is_empty() {
                    st.update(cx, |s, cx| s.set_value(initial, window, cx));
                }
                self.cmd_inputs.insert(field.var.clone(), st);
            }
        }
    }

    fn sync_edit_target_if_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let edit_id = self.app.read(cx).editing_message_id.clone();
        if edit_id == self.last_synced_edit_id {
            return;
        }
        self.last_synced_edit_id = edit_id.clone();
        if let Some(eid) = edit_id {
            let prefill = {
                let model = self.app.read(cx);
                let acc = model.coordinator.active();
                let conv_key = acc.and_then(|a| a.active_conversation.as_deref());
                acc.zip(conv_key).and_then(|(a, ck)| {
                    let tl = a.timelines.get(ck)?;
                    let item = tl.items().iter().find(|it| {
                        it.correction_id.as_deref() == Some(eid.as_str())
                            || it.reference_id.as_deref() == Some(eid.as_str())
                    })?;
                    let spans = a
                        .markup_index
                        .get(ck, &eid)
                        .or_else(|| {
                            item.reference_id
                                .as_deref()
                                .and_then(|rid| a.markup_index.get(ck, rid))
                        })
                        .unwrap_or(&[]);
                    Some(spans_to_markers(&item.body, spans))
                })
            };
            if let Some(text) = prefill {
                self.input.update(cx, |s, cx| s.set_value(text, window, cx));
                self.focus_input(window, cx);
            }
        }
    }

    fn refresh_suggestions(&mut self, text: &str, cx: &App) {
        self.suggestions.clear();
        self.selected_ix = 0;
        let model = self.app.read(cx);
        let Some(acc) = model.coordinator.active() else {
            return;
        };
        let Some(conv_key) = acc.active_conversation.as_deref() else {
            return;
        };
        let Some(conv) = acc.conversations.iter().find(|c| c.key() == conv_key) else {
            return;
        };
        let is_muc = conv.is_muc();

        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            for cmd in slash_suggestions(text, is_muc, &acc.extension_commands) {
                self.suggestions.push(SuggestionItem::Slash(cmd));
            }
            return;
        }

        if let Some(word) = text.split_whitespace().last() {
            if let Some(query) = word.strip_prefix('@') {
                let q = query.to_ascii_lowercase();
                if is_muc {
                    for b in ["everyone", "here"] {
                        if b.starts_with(&q) {
                            self.suggestions
                                .push(SuggestionItem::Mention(MentionCandidate {
                                    label: b.to_owned(),
                                    jid: conv.jid.clone(),
                                    display_name: Some(format!("Notify @{b}")),
                                    is_broadcast: true,
                                }));
                        }
                    }
                }
                for contact in &acc.roster {
                    let label = contact
                        .name
                        .clone()
                        .unwrap_or_else(|| display_name_for_jid(&contact.jid));
                    if q.is_empty()
                        || label.to_ascii_lowercase().contains(&q)
                        || contact.jid.to_ascii_lowercase().contains(&q)
                    {
                        self.suggestions
                            .push(SuggestionItem::Mention(MentionCandidate {
                                label,
                                jid: contact.jid.clone(),
                                display_name: Some(contact.jid.clone()),
                                is_broadcast: false,
                            }));
                    }
                }
            }
        }
    }

    fn apply_selected_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.suggestions.get(self.selected_ix) else {
            return;
        };
        let current = self.input.read(cx).value().to_string();
        let next = match item {
            SuggestionItem::Slash(s) => format!("/{} ", s.trigger),
            SuggestionItem::Mention(m) => {
                if let Some(pos) = current.rfind('@') {
                    format!("{}@{} ", &current[..pos], m.label)
                } else {
                    format!("{current}@{} ", m.label)
                }
            }
        };
        self.input.update(cx, |s, cx| s.set_value(next, window, cx));
        self.suggestions.clear();
        cx.notify();
    }

    fn apply_markup_format(
        &mut self,
        kind: FormatKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.input.read(cx).value().to_string();
        let len = current.chars().count();
        let next = apply_format_edit(&current, 0, len, kind);
        self.input.update(cx, |s, cx| s.set_value(next, window, cx));
        cx.notify();
    }

    fn try_edit_last_own_on_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.read(cx).value().is_empty() || self.suggestions.is_empty() {
            if !self.input.read(cx).value().is_empty() {
                return;
            }
            let target = {
                let model = self.app.read(cx);
                let acc = model.coordinator.active();
                let conv_key = acc.and_then(|a| a.active_conversation.as_deref());
                acc.zip(conv_key).and_then(|(a, ck)| {
                    a.timelines.get(ck)?.items().iter().rev().find_map(|it| {
                        if it.own && !it.retracted {
                            it.correction_id.clone().or_else(|| it.reference_id.clone())
                        } else {
                            None
                        }
                    })
                })
            };
            if let Some(id) = target {
                self.app.update(cx, |app, cx| {
                    app.editing_message_id = Some(id);
                    cx.notify();
                });
                self.sync_edit_target_if_changed(window, cx);
            }
        }
    }
}

impl gpui_kit::Render for ChatComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_edit_target_if_changed(window, cx);
        self.sync_command_modal_inputs(window, cx);
        let tokens = polar_tokens(cx);

        let (
            replying,
            editing,
            pending_files,
            typers_text,
            command_modal,
            pending_thumbs,
            missing_thumbs,
        ) = {
            let app = self.app.update(cx, |app, _| {
                let text = if let Some(acc) = app.coordinator.active_mut() {
                    if let Some(ck) = acc.active_conversation.clone() {
                        let names = acc.typing.active_typers(&ck, Instant::now());
                        match names.as_slice() {
                            [] => None,
                            [one] => Some(format!("{one} is typing…")),
                            [a, b] => Some(format!("{a} and {b} are typing…")),
                            _ => Some(format!("{} people are typing…", names.len())),
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut thumbs = HashMap::new();
                let mut missing = Vec::new();
                for path in &app.pending_attachments {
                    if is_local_image_path(path) {
                        let key = format!("file:{}", path.display());
                        let entry = app.media_cache_get(&key).cloned();
                        if entry.is_none() {
                            missing.push(MediaFetchRequest::LocalFile(path.clone()));
                        }
                        thumbs.insert(key, entry);
                    }
                }
                (
                    app.replying_to.clone(),
                    app.editing_message_id.clone(),
                    app.pending_attachments.clone(),
                    text,
                    app.command_modal.clone(),
                    thumbs,
                    missing,
                )
            });
            app
        };
        if !missing_thumbs.is_empty() {
            let app_fetch = self.app.clone();
            window.defer(cx, move |_window, cx| {
                app_fetch.update(cx, |app, cx| {
                    app.ensure_media_requests(missing_thumbs, cx);
                });
            });
        }

        let comp_self = cx.entity().clone();
        let comp_send = cx.entity().clone();
        let comp_bold = cx.entity().clone();
        let comp_italic = cx.entity().clone();
        let comp_strike = cx.entity().clone();
        let comp_code = cx.entity().clone();
        let comp_codeblock = cx.entity().clone();
        let comp_quote = cx.entity().clone();
        let app_attach = self.app.clone();
        let app_gif = self.app.clone();
        let app_sticker = self.app.clone();
        let app_cancel_reply = self.app.clone();
        let app_cancel_edit = self.app.clone();
        let input_for_send = self.input.clone();
        let draft_non_empty = !self.input.read(cx).value().trim().is_empty();
        let can_send = draft_non_empty || !pending_files.is_empty();
        let has_suggestions = !self.suggestions.is_empty();

        div()
            .id("chat-composer")
            .bg(tokens.bg)
            .px(px(16.))
            .pb(px(14.))
            .pt(px(6.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "up" && !has_suggestions {
                    comp_self.update(cx, |this, cx| {
                        this.try_edit_last_own_on_up(window, cx);
                    });
                } else if has_suggestions && ev.keystroke.key == "tab" {
                    comp_self.update(cx, |this, cx| {
                        this.apply_selected_suggestion(window, cx);
                    });
                } else if ev.keystroke.modifiers.control && ev.keystroke.key == "b" {
                    comp_self.update(cx, |this, cx| {
                        if !this.input.read(cx).is_composing() {
                            this.apply_markup_format(FormatKind::Bold, window, cx);
                        }
                    });
                } else if ev.keystroke.modifiers.control && ev.keystroke.key == "i" {
                    comp_self.update(cx, |this, cx| {
                        if !this.input.read(cx).is_composing() {
                            this.apply_markup_format(FormatKind::Italic, window, cx);
                        }
                    });
                }
            })
            // Typing indicator
            .when_some(typers_text, |col, txt| {
                col.child(Label::new(txt).text_xs().text_color(tokens.fg_muted))
            })
            // XEP-0004 interactive command form modal inline panel
            .when_some(command_modal, |col, modal| {
                let app_submit = self.app.clone();
                let app_cancel = self.app.clone();
                let cmd_inputs_submit = self.cmd_inputs.clone();
                let mut form_box = div()
                    .id("adhoc-command-form")
                    .p(px(10.))
                    .rounded(px(8.))
                    .bg(tokens.surface_2)
                    .border_1()
                    .border_color(tokens.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(Label::new(modal.title).text_sm().font_semibold())
                    .when_some(modal.instructions, |b, instr| {
                        b.child(Label::new(instr).text_xs().text_color(tokens.fg_muted))
                    });
                for (f_ix, field) in modal.fields.iter().enumerate() {
                    if field.blocked || field.field_type == WaddleExtensionFieldType::TextPrivate {
                        continue;
                    }
                    let label = field.label.clone().unwrap_or_else(|| field.var.clone());
                    let var = field.var.clone();
                    match field.field_type {
                        WaddleExtensionFieldType::Boolean => {
                            let checked = modal
                                .values
                                .get(&var)
                                .and_then(|v| v.first())
                                .is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true"));
                            let app_b = self.app.clone();
                            let var_b = var.clone();
                            form_box = form_box.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(Label::new(label).text_xs())
                                    .child(
                                        Switch::new(("cmd-bool", f_ix)).checked(checked).on_click(
                                            move |val, _, cx| {
                                                let next = if *val { "1" } else { "0" };
                                                app_b.update(cx, |app, cx| {
                                                    if let Some(m) = &mut app.command_modal {
                                                        m.values.insert(
                                                            var_b.clone(),
                                                            vec![next.to_owned()],
                                                        );
                                                    }
                                                    cx.notify();
                                                });
                                            },
                                        ),
                                    ),
                            );
                        }
                        WaddleExtensionFieldType::ListSingle if !field.options.is_empty() => {
                            let cur = modal
                                .values
                                .get(&var)
                                .and_then(|v| v.first())
                                .map(String::as_str)
                                .unwrap_or("");
                            let mut opts_row = div().flex().flex_wrap().gap(px(4.));
                            for (o_ix, opt) in field.options.iter().take(6).enumerate() {
                                let app_o = self.app.clone();
                                let var_o = var.clone();
                                let val_o = opt.value.clone();
                                let text = opt.label.clone().unwrap_or_else(|| opt.value.clone());
                                let b = Button::new(("cmd-opt", f_ix * 32 + o_ix))
                                    .with_size(Size::XSmall)
                                    .label(text);
                                let b = if cur == val_o {
                                    b.primary()
                                } else {
                                    b.secondary()
                                };
                                opts_row = opts_row.child(b.on_click(move |_, _, cx| {
                                    app_o.update(cx, |app, cx| {
                                        if let Some(m) = &mut app.command_modal {
                                            m.values.insert(var_o.clone(), vec![val_o.clone()]);
                                        }
                                        cx.notify();
                                    });
                                }));
                            }
                            form_box = form_box.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(Label::new(label).text_xs())
                                    .child(opts_row),
                            );
                        }
                        _ => {
                            if let Some(inp) = self.cmd_inputs.get(&var) {
                                form_box = form_box.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(Label::new(label).text_xs())
                                        .child(Input::new(inp).with_size(Size::XSmall)),
                                );
                            }
                        }
                    }
                }
                form_box = form_box.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            Button::new("cmd-cancel")
                                .ghost()
                                .with_size(Size::XSmall)
                                .label("Cancel")
                                .on_click(move |_, _, cx| {
                                    app_cancel.update(cx, |app, cx| {
                                        app.submit_command_modal(true, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("cmd-run")
                                .primary()
                                .with_size(Size::XSmall)
                                .label("Execute")
                                .on_click(move |_, _, cx| {
                                    let edited: Vec<(String, String)> = cmd_inputs_submit
                                        .iter()
                                        .map(|(k, st)| (k.clone(), st.read(cx).value().to_string()))
                                        .collect();
                                    app_submit.update(cx, |app, cx| {
                                        if let Some(m) = &mut app.command_modal {
                                            for (var, val) in edited {
                                                m.values.insert(var, vec![val]);
                                            }
                                        }
                                        app.submit_command_modal(false, cx);
                                    });
                                }),
                        ),
                );
                col.child(form_box)
            })
            // Autocomplete popup for `@` mentions & `/` commands
            .when(!self.suggestions.is_empty(), |col| {
                let mut popup = div()
                    .id("composer-suggestions")
                    .role(Role::List)
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border)
                    .rounded(px(12.))
                    .shadow(tokens.elev_2())
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(2.));
                for (ix, item) in self.suggestions.iter().take(6).enumerate() {
                    let comp_pick = cx.entity().clone();
                    let active = ix == self.selected_ix;
                    let row = div()
                        .id(("sugg", ix))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(8.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .when(active, |r| r.bg(tokens.state_selected))
                        .hover(|s| s.bg(tokens.state_hover))
                        .on_click(move |_, window, cx| {
                            comp_pick.update(cx, |this, cx| {
                                this.selected_ix = ix;
                                this.apply_selected_suggestion(window, cx);
                            });
                        });
                    let row = match item {
                        SuggestionItem::Mention(m) => row
                            .child(avatar_circle(
                                m.display_name.as_deref().unwrap_or(&m.label),
                                22.,
                                &tokens,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(tokens.fg)
                                    .child(format!("@{}", m.label)),
                            )
                            .when_some(m.display_name.clone(), |r, dn| {
                                r.child(div().text_xs().text_color(tokens.fg_muted).child(dn))
                            }),
                        SuggestionItem::Slash(s) => row
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(px(6.))
                                    .bg(tokens.surface_2)
                                    .font_family(MONO_FONT_FAMILY)
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(tokens.action_text)
                                    .child(format!("/{}", s.trigger)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.fg_muted)
                                    .child(s.description.clone()),
                            ),
                    };
                    popup = popup.child(row);
                }
                col.child(popup)
            })
            // Polar Huddle Composer Card
            .child(
                div()
                    .w_full()
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border_strong)
                    .rounded(px(16.))
                    .shadow(tokens.elev_1())
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when_some(replying, |card, rep| {
                        card.child(
                            div()
                                .px(px(10.))
                                .py(px(6.))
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
                                        .child(
                                            div()
                                                .w(px(3.))
                                                .h(px(16.))
                                                .rounded_full()
                                                .bg(tokens.action_text)
                                                .flex_shrink_0(),
                                        )
                                        .child(icon(IconName::Reply, 13., tokens.action_text))
                                        .child(
                                            Label::new(format!(
                                                "Replying to {}: {}",
                                                rep.sender, rep.snippet
                                            ))
                                            .text_xs()
                                            .text_color(tokens.fg_muted),
                                        ),
                                )
                                .child(
                                    Button::new("cancel-reply")
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::X)
                                        .accessibility_label("Cancel reply")
                                        .on_click(move |_, _, cx| {
                                            app_cancel_reply.update(cx, |app, cx| {
                                                app.replying_to = None;
                                                cx.notify();
                                            });
                                        }),
                                ),
                        )
                    })
                    .when_some(editing, |card, _| {
                        card.child(
                            div()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(10.))
                                .bg(tokens.action_subtle)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .w(px(3.))
                                                .h(px(16.))
                                                .rounded_full()
                                                .bg(tokens.action)
                                                .flex_shrink_0(),
                                        )
                                        .child(icon(IconName::Pencil, 13., tokens.action_text))
                                        .child(
                                            Label::new("Editing message")
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(tokens.action_text),
                                        ),
                                )
                                .child(
                                    Button::new("cancel-edit")
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::X)
                                        .accessibility_label("Cancel edit")
                                        .on_click(move |_, _, cx| {
                                            app_cancel_edit.update(cx, |app, cx| {
                                                app.editing_message_id = None;
                                                cx.notify();
                                            });
                                        }),
                                ),
                        )
                    })
                    .when(!pending_files.is_empty(), |card| {
                        let mut row = div().flex().flex_wrap().gap(px(8.));
                        for (ix, p) in pending_files.iter().enumerate() {
                            let app_rm = self.app.clone();
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("file")
                                .to_owned();
                            if is_local_image_path(p) {
                                let key = format!("file:{}", p.display());
                                let entry = pending_thumbs.get(&key).and_then(|opt| opt.as_ref());
                                let thumb = match entry {
                                    Some(MediaCacheEntry::Ready(image, _, _)) => div()
                                        .w(px(56.))
                                        .h(px(56.))
                                        .rounded(px(10.))
                                        .overflow_hidden()
                                        .bg(tokens.surface_2)
                                        .child(
                                            img(ImageSource::Image(image.clone()))
                                                .w_full()
                                                .h_full()
                                                .object_fit(ObjectFit::Cover),
                                        ),
                                    _ => div()
                                        .w(px(56.))
                                        .h(px(56.))
                                        .rounded(px(10.))
                                        .bg(tokens.surface_2)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon(IconName::Image, 18., tokens.fg_soft)),
                                };
                                row = row.child(
                                    div()
                                        .p(px(6.))
                                        .rounded(px(12.))
                                        .bg(tokens.surface_2)
                                        .border_1()
                                        .border_color(tokens.border_soft)
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(thumb)
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .max_w(px(140.))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_semibold()
                                                        .text_color(tokens.fg)
                                                        .truncate()
                                                        .child(name),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.))
                                                        .text_size(px(10.))
                                                        .text_color(tokens.fg_muted)
                                                        .child(icon(
                                                            IconName::Lock,
                                                            10.,
                                                            tokens.live_text,
                                                        ))
                                                        .child("Encrypted"),
                                                ),
                                        )
                                        .child(
                                            Button::new(("pending-att", ix))
                                                .ghost()
                                                .with_size(Size::XSmall)
                                                .icon(IconName::X)
                                                .accessibility_label("Remove pending attachment")
                                                .on_click(move |_, _, cx| {
                                                    app_rm.update(cx, |app, cx| {
                                                        if ix < app.pending_attachments.len() {
                                                            app.pending_attachments.remove(ix);
                                                            cx.notify();
                                                        }
                                                    });
                                                }),
                                        ),
                                );
                            } else {
                                row = row.child(
                                    Button::new(("pending-att", ix))
                                        .secondary()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::Lock)
                                        .label(format!("{name} ×"))
                                        .on_click(move |_, _, cx| {
                                            app_rm.update(cx, |app, cx| {
                                                if ix < app.pending_attachments.len() {
                                                    app.pending_attachments.remove(ix);
                                                    cx.notify();
                                                }
                                            });
                                        }),
                                );
                            }
                        }
                        card.child(row)
                    })
                    .child(Textarea::new(&self.input))
                    .child(
                        div()
                            .pt(px(4.))
                            .border_t_1()
                            .border_color(tokens.border_soft)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(2.))
                                    .child(
                                        Button::new("fmt-b")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Bold)
                                            .tooltip("Bold (Ctrl+B)")
                                            .accessibility_label("Bold")
                                            .on_click(move |_, window, cx| {
                                                comp_bold.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::Bold,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("fmt-i")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Italic)
                                            .tooltip("Italic (Ctrl+I)")
                                            .accessibility_label("Italic")
                                            .on_click(move |_, window, cx| {
                                                comp_italic.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::Italic,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("fmt-s")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Strikethrough)
                                            .tooltip("Strikethrough")
                                            .accessibility_label("Strikethrough")
                                            .on_click(move |_, window, cx| {
                                                comp_strike.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::Strikethrough,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("fmt-code")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Code)
                                            .tooltip("Inline code")
                                            .accessibility_label("Code span")
                                            .on_click(move |_, window, cx| {
                                                comp_code.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::Code,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("fmt-block")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::FileCode)
                                            .tooltip("Code block")
                                            .accessibility_label("Code block")
                                            .on_click(move |_, window, cx| {
                                                comp_codeblock.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::CodeBlock,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("fmt-quote")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Quote)
                                            .tooltip("Quote")
                                            .accessibility_label("Blockquote")
                                            .on_click(move |_, window, cx| {
                                                comp_quote.update(cx, |this, cx| {
                                                    this.apply_markup_format(
                                                        FormatKind::Quote,
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w(px(1.))
                                            .h(px(14.))
                                            .mx(px(4.))
                                            .bg(tokens.border_soft),
                                    )
                                    .child(
                                        Button::new("cmp-attach")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Paperclip)
                                            .tooltip("Attach encrypted file")
                                            .accessibility_label("Attach encrypted file")
                                            .on_click(move |_, _, cx| {
                                                let app_c = app_attach.clone();
                                                let (tx, rx) = async_channel::bounded(1);
                                                runtime::spawn(async move {
                                                    let picked = portals::pick_open_file(
                                                        "Choose attachment",
                                                        false,
                                                    )
                                                    .await;
                                                    let _ = tx.send(picked).await;
                                                });
                                                cx.spawn(async move |cx| {
                                                    if let Ok(Some(path)) = rx.recv().await {
                                                        app_c.update(cx, |app, cx| {
                                                            app.pending_attachments.push(path);
                                                            cx.notify();
                                                        });
                                                    }
                                                })
                                                .detach();
                                            }),
                                    )
                                    .child(
                                        Button::new("cmp-gif")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Image)
                                            .tooltip("Insert GIF")
                                            .accessibility_label("Insert GIF")
                                            .on_click(move |_, _, cx| {
                                                app_gif.update(cx, |app, cx| {
                                                    app.modal = OverlayModal::GifPicker;
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("cmp-sticker")
                                            .ghost()
                                            .with_size(Size::XSmall)
                                            .icon(IconName::Sticker)
                                            .tooltip("Send sticker")
                                            .accessibility_label("Send sticker")
                                            .on_click(move |_, _, cx| {
                                                app_sticker.update(cx, |app, cx| {
                                                    app.modal = OverlayModal::StickerPicker;
                                                    cx.notify();
                                                });
                                            }),
                                    ),
                            )
                            .child({
                                let btn = Button::new("cmp-send")
                                    .with_size(Size::Small)
                                    .rounded(px(10.))
                                    .icon(IconName::Send)
                                    .tooltip("Send message (Enter)")
                                    .accessibility_label("Send message");
                                let btn = if can_send { btn.primary() } else { btn.ghost() };
                                btn.on_click(move |_, window, cx| {
                                    let txt = input_for_send.read(cx).value().to_string();
                                    comp_send.update(cx, |this, cx| {
                                        if !txt.trim().is_empty()
                                            || !this.app.read(cx).pending_attachments.is_empty()
                                        {
                                            this.app.update(cx, |app, cx| {
                                                app.send_composer_text(txt, cx);
                                            });
                                            this.input
                                                .update(cx, |s, cx| s.set_value("", window, cx));
                                            this.suggestions.clear();
                                            this.last_synced_edit_id = None;
                                            cx.notify();
                                        }
                                    });
                                })
                            }),
                    ),
            )
    }
}
