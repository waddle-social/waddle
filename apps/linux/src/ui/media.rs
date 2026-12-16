//! Media pickers: GIPHY proxy search (`GifPickerView`) and XEP-0449 sticker
//! picker + pack importer (`StickerPickerView`).

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        scroll::ScrollableElement,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Subscription, Window,
};

use crate::core::accounts::AccountKey;
use crate::core::runtime;
use crate::core::session::media::search_gifs;
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal};
use crate::ui::brand::icon;

pub struct GifPickerView {
    app: Entity<AppModel>,
    query_input: Entity<InputState>,
    loaded_for: Option<AccountKey>,
    error: Option<String>,
    _sub: Subscription,
}

impl GifPickerView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search GIFs (or trending)…"));
        let app_c = app.clone();
        let view = cx.entity().clone();
        let sub = cx.subscribe_in(
            &query_input,
            window,
            move |_, state, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    let q = state.read(cx).value().to_string();
                    let app_h = app_c.clone();
                    view.update(cx, |this, cx| this.run_search(&app_h, q, cx));
                }
            },
        );
        Self {
            app,
            query_input,
            loaded_for: None,
            error: None,
            _sub: sub,
        }
    }

    fn run_search(&mut self, app_h: &Entity<AppModel>, query: String, cx: &mut Context<Self>) {
        let (origin_key, http, origin, token) = {
            let model = app_h.read(cx);
            let Some(acc) = model.coordinator.active() else {
                self.error = Some("No active account.".into());
                cx.notify();
                return;
            };
            (
                acc.key.clone(),
                model.coordinator.api_http.clone(),
                acc.gif_proxy_origin.clone(),
                acc.stored.session.session_id.expose().to_owned(),
            )
        };
        self.loaded_for = Some(origin_key);
        self.error = None;
        app_h.update(cx, |app, cx| {
            app.gif_loading = true;
            cx.notify();
        });
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = search_gifs(&http, &origin, &token, &query).await;
            let _ = tx.send(res).await;
        });

        let app_done = app_h.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    app_done.update(cx, |app, cx| {
                        app.gif_loading = false;
                        match res {
                            Ok(list) => app.gif_results = list,
                            Err(err) => this.error = Some(err),
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for GifPickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_key = self.app.read(cx).coordinator.active_account.clone();
        if let Some(key) = active_key {
            if self.loaded_for.as_ref() != Some(&key) {
                let app_h = self.app.clone();
                let q = self.query_input.read(cx).value().to_string();
                self.run_search(&app_h, q, cx);
            }
        }
        let tokens = polar_tokens(cx);
        let (results, loading) = {
            let m = self.app.read(cx);
            (m.gif_results.clone(), m.gif_loading)
        };
        let app_search = self.app.clone();
        let app_close = self.app.clone();
        let q_input = self.query_input.clone();
        let self_ent = cx.entity().clone();

        div()
            .id("gif-picker")
            .role(Role::Dialog)
            .w(px(520.))
            .max_w_full()
            .p(px(20.))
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
                            .child(icon(IconName::Image, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Search GIFs"),
                            ),
                    )
                    .child(
                        Button::new("gif-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close GIF picker")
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
                    .gap(px(8.))
                    .child(div().flex_1().child(Input::new(&self.query_input)))
                    .child(
                        Button::new("gif-go")
                            .primary()
                            .with_size(Size::Small)
                            .icon(IconName::Search)
                            .label(if loading { "…" } else { "Search" })
                            .on_click(move |_, _, cx| {
                                let q = q_input.read(cx).value().to_string();
                                self_ent.update(cx, |this, cx| {
                                    this.run_search(&app_search, q, cx);
                                });
                            }),
                    ),
            )
            .when_some(self.error.clone(), |col, err| {
                col.child(Label::new(err).text_xs().text_color(tokens.danger_text))
            })
            .child({
                let mut grid = div()
                    .id("gif-grid")
                    .max_h(px(280.))
                    .overflow_y_scrollbar()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.));
                for (ix, item) in results.into_iter().take(18).enumerate() {
                    let app_pick = self.app.clone();
                    let url_str = item.send_url.to_string();
                    let label = if item.title.trim().is_empty() {
                        format!("GIF #{}", ix + 1)
                    } else {
                        item.title.chars().take(24).collect()
                    };
                    grid = grid.child(
                        Button::new(("gif-item", ix))
                            .secondary()
                            .with_size(Size::Small)
                            .label(label)
                            .on_click(move |_, _, cx| {
                                app_pick.update(cx, |app, cx| {
                                    app.send_composer_text(url_str.clone(), cx);
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    );
                }
                grid
            })
    }
}

pub struct StickerPickerView {
    app: Entity<AppModel>,
    owner_input: Entity<InputState>,
    pack_id_input: Entity<InputState>,
    status: Option<String>,
}

impl StickerPickerView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pack owner JID (alice@example.com)")
        });
        let pack_id_input = cx.new(|cx| InputState::new(window, cx).placeholder("Pack ID"));
        Self {
            app,
            owner_input,
            pack_id_input,
            status: None,
        }
    }

    fn import_pack(&mut self, cx: &mut Context<Self>) {
        let owner = self.owner_input.read(cx).value().trim().to_owned();
        let pack_id = self.pack_id_input.read(cx).value().trim().to_owned();
        if owner.is_empty() || pack_id.is_empty() {
            self.status = Some("Enter both pack owner JID and pack ID.".into());
            cx.notify();
            return;
        }
        let (origin_key, client_opt) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                self.status = Some("Connect first before importing packs.".into());
                cx.notify();
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
            )
        };
        let Some(client) = client_opt else {
            self.status = Some("Connect first before importing packs.".into());
            cx.notify();
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.import_sticker_pack(owner, None, pack_id).await;
            let packs = client.fetch_sticker_packs(None).await.ok();
            let _ = tx.send((res, packs)).await;
        });

        let app_h = self.app.clone();
        cx.spawn(async move |this, cx| {
            if let Ok((res, packs_opt)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(id) => {
                            this.status = Some(format!("Imported pack {id}."));
                            if let Some(packs) = packs_opt {
                                app_h.update(cx, |app, cx| {
                                    if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key)
                                    {
                                        acc.sticker_packs = packs;
                                    }
                                    cx.notify();
                                });
                            }
                        }
                        Err(e) => this.status = Some(format!("Import failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for StickerPickerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let packs = self
            .app
            .read(cx)
            .coordinator
            .active()
            .map(|a| a.sticker_packs.clone())
            .unwrap_or_default();
        let app_close = self.app.clone();
        let self_import = cx.entity().clone();

        let mut root = div()
            .id("sticker-picker")
            .role(Role::Dialog)
            .w(px(520.))
            .max_w_full()
            .p(px(20.))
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
                            .child(icon(IconName::Sticker, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Stickers"),
                            ),
                    )
                    .child(
                        Button::new("sticker-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close sticker picker")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            );

        if packs.is_empty() {
            root = root.child(
                Label::new("No sticker packs yet. Import a pack below.")
                    .text_xs()
                    .text_color(tokens.fg_muted),
            );
        } else {
            for (pix, pack) in packs.iter().enumerate() {
                let mut pack_col = div().flex().flex_col().gap(px(4.)).child(
                    Label::new(
                        pack.name
                            .clone()
                            .unwrap_or_else(|| format!("Pack {}", pack.id)),
                    )
                    .text_xs()
                    .font_semibold(),
                );
                let mut row = div().flex().flex_wrap().gap(px(4.));
                for (six, sticker) in pack.stickers.iter().enumerate() {
                    let app_send = self.app.clone();
                    let p_clone = pack.clone();
                    row = row.child(
                        Button::new(("stk", pix * 64 + six))
                            .secondary()
                            .with_size(Size::Small)
                            .label(sticker.desc.clone())
                            .on_click(move |_, _, cx| {
                                app_send.update(cx, |app, cx| {
                                    app.send_sticker(&p_clone, six, cx);
                                });
                            }),
                    );
                }
                pack_col = pack_col.child(row);
                root = root.child(pack_col);
            }
        }

        root.child(
            div()
                .pt(px(8.))
                .border_t_1()
                .border_color(tokens.border_soft)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(Label::new("Import Sticker Pack").text_xs().font_semibold())
                .child(Input::new(&self.owner_input))
                .child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(div().flex_1().child(Input::new(&self.pack_id_input)))
                        .child(
                            Button::new("sticker-import")
                                .primary()
                                .with_size(Size::Small)
                                .label("Import")
                                .on_click(move |_, _, cx| {
                                    self_import.update(cx, |v, cx| v.import_pack(cx));
                                }),
                        ),
                )
                .when_some(self.status.clone(), |c, s| {
                    c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
                }),
        )
    }
}
