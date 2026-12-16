//! Owner-only Community Admin Console (`urn:waddle:admin:*` via XEP-0050):
//! inspects administered tenants, Spaces, Channels, and registered Users.

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        label::Label,
        scroll::ScrollableElement,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Window,
};
use waddle_xmpp_client_ffi::{WaddleAdminSpacesCreateArgs, WaddleAdminSpacesListArgs};

use crate::core::accounts::AccountKey;
use crate::core::runtime;
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal};
use crate::ui::brand::icon;

pub struct AdminView {
    app: Entity<AppModel>,
    new_space_name: Entity<InputState>,
    tenants: Vec<String>,
    selected_tenant: Option<String>,
    loaded_for: Option<AccountKey>,
    status: Option<String>,
}

impl AdminView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            app,
            new_space_name: cx.new(|cx| InputState::new(window, cx).placeholder("New Space name")),
            tenants: Vec::new(),
            selected_tenant: None,
            loaded_for: None,
            status: None,
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let (origin_key, client_opt) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
            )
        };
        self.loaded_for = Some(origin_key.clone());
        let Some(client) = client_opt else {
            return;
        };
        let tenant = self.selected_tenant.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let is_owner = client.is_community_owner(tenant.clone()).await;
            let tenants = client.administered_tenants().await.ok().unwrap_or_default();
            let (spaces, users) = if is_owner {
                let sp = client
                    .admin_spaces_list(WaddleAdminSpacesListArgs {
                        tenant_domain: tenant.clone(),
                        page_size: Some(50),
                        ..Default::default()
                    })
                    .await
                    .ok()
                    .map(|p| p.entries)
                    .unwrap_or_default();
                let us = client
                    .admin_users_list(None, Some(50), None, tenant)
                    .await
                    .ok()
                    .map(|p| p.entries)
                    .unwrap_or_default();
                (sp, us)
            } else {
                (Vec::new(), Vec::new())
            };
            let _ = tx.send((is_owner, tenants, spaces, users)).await;
        });

        let app_h = self.app.clone();
        cx.spawn(async move |this, cx| {
            if let Ok((is_owner, tenants, spaces, users)) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.tenants = tenants;
                    app_h.update(cx, |app, cx| {
                        if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                            acc.admin.is_owner = is_owner;
                            acc.admin.spaces = spaces;
                            acc.admin.users = users;
                        }
                        cx.notify();
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn create_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_space_name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let client_opt = self
            .app
            .read(cx)
            .coordinator
            .active()
            .and_then(|a| a.session.as_ref())
            .map(|s| Arc::clone(&s.client));
        let Some(client) = client_opt else {
            return;
        };
        let tenant = self.selected_tenant.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client
                .admin_spaces_create(WaddleAdminSpacesCreateArgs {
                    name,
                    description: None,
                    icon_url: None,
                    tenant_domain: tenant,
                })
                .await;
            let _ = tx.send(res).await;
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    match res {
                        Ok(sp) => {
                            this.new_space_name
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.status = Some(format!("Created space {}.", sp.name));
                            this.refresh(cx);
                        }
                        Err(e) => this.status = Some(format!("Create space failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for AdminView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_connected = {
            let m = self.app.read(cx);
            m.coordinator
                .active()
                .filter(|a| a.session.is_some())
                .map(|a| a.key.clone())
        };
        if let Some(key) = active_connected {
            if self.loaded_for.as_ref() != Some(&key) {
                self.refresh(cx);
            }
        } else {
            self.loaded_for = None;
        }
        let tokens = polar_tokens(cx);
        let (is_owner, spaces, users) = {
            let m = self.app.read(cx);
            if let Some(acc) = m.coordinator.active() {
                (
                    acc.admin.is_owner,
                    acc.admin.spaces.clone(),
                    acc.admin.users.clone(),
                )
            } else {
                (false, Vec::new(), Vec::new())
            }
        };

        let app_close = self.app.clone();
        let ent_ref = cx.entity().clone();
        let ent_cs = cx.entity().clone();

        let mut spaces_col = div().flex().flex_col().gap(px(4.));
        for (ix, sp) in spaces.iter().enumerate() {
            spaces_col = spaces_col.child(div().id(("adm-sp", ix)).text_xs().child(format!(
                "{} — {} channels · {} members",
                sp.name, sp.channel_count, sp.member_count
            )));
        }

        let mut users_col = div().flex().flex_col().gap(px(4.));
        for (ix, u) in users.iter().take(12).enumerate() {
            let hat = if u.has_owner_hat { " [Owner]" } else { "" };
            users_col = users_col.child(div().id(("adm-usr", ix)).text_xs().child(format!(
                "{} ({}){hat}",
                u.display_name.as_deref().unwrap_or(&u.jid),
                u.jid
            )));
        }

        div()
            .id("admin-dialog")
            .role(Role::Dialog)
            .w(px(580.))
            .max_w_full()
            .max_h(px(640.))
            .overflow_y_scrollbar()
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
                            .child(icon(IconName::Shield, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Admin Console"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("adm-refresh")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::RefreshCw)
                                    .label("Refresh")
                                    .on_click(move |_, _, cx| {
                                        ent_ref.update(cx, |v, cx| v.refresh(cx));
                                    }),
                            )
                            .child(
                                Button::new("adm-close")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::X)
                                    .accessibility_label("Close admin console")
                                    .on_click(move |_, _, cx| {
                                        app_close.update(cx, |app, cx| {
                                            app.modal = OverlayModal::None;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
            .when(!is_owner, |c| {
                c.child(
                    Label::new("Owner privileges required (or waiting for server check).")
                        .text_xs()
                        .text_color(tokens.fg_muted),
                )
            })
            .when(is_owner, |c| {
                c.child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(div().flex_1().child(Input::new(&self.new_space_name)))
                        .child(
                            Button::new("adm-add-space")
                                .primary()
                                .with_size(Size::Small)
                                .label("Create Space")
                                .on_click(move |_, window, cx| {
                                    ent_cs.update(cx, |v, cx| v.create_space(window, cx));
                                }),
                        ),
                )
                .child(Label::new("SPACES").text_xs().font_semibold())
                .child(spaces_col)
                .child(Label::new("USERS").text_xs().font_semibold())
                .child(users_col)
            })
            .when_some(self.status.clone(), |c, s| {
                c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
            })
    }
}
