//! Room creation (`CreateRoomView`), room settings & membership manager
//! (`RoomDetailsView`), and remote federation browser (`RemoteServersView`).

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        scroll::ScrollableElement,
        switch::Switch,
        Sizable, Size, StyledExt,
    },
    div,
    prelude::{FluentBuilder, ParentElement, Styled},
    px, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, Subscription, Window,
};
use waddle_xmpp_client_ffi::{
    WaddleMucAffiliation, WaddleRoomConfig, WaddleRoomConfigPatch, WaddleRoomMemberEntry,
    WaddleRoomMembership, WaddleServerListing, WaddleSpaceAddress,
};

use crate::core::runtime;
use crate::core::session::rooms::{
    allowed_affiliation_targets, can_kick, diff_room_config, slugify_room_localpart,
};
use crate::core::session::{Conversation, ConversationKind, Flavor};
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal};
use crate::ui::brand::icon;

pub struct CreateRoomView {
    app: Entity<AppModel>,
    name_input: Entity<InputState>,
    desc_input: Entity<InputState>,
    members_only: bool,
    public_room: bool,
    forum: bool,
    busy: bool,
    error: Option<String>,
}

impl CreateRoomView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            app,
            name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Room name (e.g. Engineering)")),
            desc_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Topic / description (optional)")
            }),
            members_only: false,
            public_room: true,
            forum: false,
            busy: false,
            error: None,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.error = Some("Enter a room name.".into());
            cx.notify();
            return;
        }
        let slug = slugify_room_localpart(&name);
        let desc = self.desc_input.read(cx).value().trim().to_owned();
        let (client_opt, nick) = {
            let m = self.app.read(cx);
            let acc = m.coordinator.active();
            (
                acc.and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client)),
                acc.map(|a| a.own_nick()).unwrap_or_else(|| "waddle".into()),
            )
        };
        let Some(client) = client_opt else {
            self.error = Some("Connect before creating a room.".into());
            cx.notify();
            return;
        };
        self.busy = true;
        self.error = None;
        let patch = WaddleRoomConfigPatch {
            members_only: Some(self.members_only),
            public_room: Some(self.public_room),
            persistent_room: Some(true),
            name: Some(name.clone()),
            description: (!desc.is_empty()).then_some(desc),
            forum: Some(self.forum),
            pin_permission: None,
            password: None,
        };
        let forum = self.forum;
        let members_only = self.members_only;
        cx.notify();

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.create_room(slug, nick, patch).await;
            let _ = tx.send(res).await;
        });

        let app_h = self.app.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.busy = false;
                    match res {
                        Ok(room_jid) => {
                            app_h.update(cx, |app, cx| {
                                if let Some(acc) = app.coordinator.active_mut() {
                                    if !acc.conversations.iter().any(|c| c.jid == room_jid) {
                                        acc.conversations.push(Conversation {
                                            jid: room_jid.clone(),
                                            name,
                                            kind: ConversationKind::Room,
                                            is_group_dm: false,
                                            autojoin: true,
                                            flavor: if forum {
                                                Flavor::Forum
                                            } else {
                                                Flavor::Plain
                                            },
                                            members_only: Some(members_only),
                                            thread: None,
                                            unread: 0,
                                            mention_unread: 0,
                                            space_id: None,
                                            space_name: None,
                                            server_domain: room_jid
                                                .split('@')
                                                .nth(1)
                                                .map(str::to_owned),
                                        });
                                    }
                                }
                                app.modal = OverlayModal::None;
                                app.select_conversation(&room_jid, Some(window), cx);
                            });
                        }
                        Err(e) => {
                            this.error = Some(format!("Create room failed: {e}"));
                            cx.notify();
                        }
                    }
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for CreateRoomView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let slug = slugify_room_localpart(self.name_input.read(cx).value().as_ref());
        let app_close = self.app.clone();
        let ent = cx.entity().clone();
        let ent_m = cx.entity().clone();
        let ent_p = cx.entity().clone();
        let ent_f = cx.entity().clone();

        div()
            .id("create-room-dialog")
            .role(Role::Dialog)
            .w(px(500.))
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
                            .child(icon(IconName::Hash, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Create Room"),
                            ),
                    )
                    .child(
                        Button::new("cr-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close create room")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(Input::new(&self.name_input))
            .child(
                Label::new(format!("Room ID slug: #{slug}"))
                    .text_xs()
                    .text_color(tokens.fg_soft),
            )
            .child(Input::new(&self.desc_input))
            .child(
                Switch::new("cr-members")
                    .checked(self.members_only)
                    .label("Members-only (private)")
                    .on_change(move |checked, _, cx| {
                        let v = *checked;
                        ent_m.update(cx, |this, cx| {
                            this.members_only = v;
                            cx.notify();
                        });
                    }),
            )
            .child(
                Switch::new("cr-public")
                    .checked(self.public_room)
                    .label("Listed in public directory")
                    .on_change(move |checked, _, cx| {
                        let v = *checked;
                        ent_p.update(cx, |this, cx| {
                            this.public_room = v;
                            cx.notify();
                        });
                    }),
            )
            .child(
                Switch::new("cr-forum")
                    .checked(self.forum)
                    .label("Forum thread style")
                    .on_change(move |checked, _, cx| {
                        let v = *checked;
                        ent_f.update(cx, |this, cx| {
                            this.forum = v;
                            cx.notify();
                        });
                    }),
            )
            .when_some(self.error.clone(), |c, e| {
                c.child(Label::new(e).text_xs().text_color(tokens.danger_text))
            })
            .child(
                div().flex().justify_end().child(
                    Button::new("cr-submit")
                        .primary()
                        .with_size(Size::Small)
                        .label(if self.busy {
                            "Creating…"
                        } else {
                            "Create Room"
                        })
                        .on_click(move |_, window, cx| {
                            ent.update(cx, |v, cx| v.submit(window, cx));
                        }),
                ),
            )
    }
}

pub struct RoomDetailsView {
    app: Entity<AppModel>,
    room_jid: String,
    name_input: Entity<InputState>,
    desc_input: Entity<InputState>,
    invite_input: Entity<InputState>,
    current_config: Option<WaddleRoomConfig>,
    members_only: bool,
    public_room: bool,
    forum: bool,
    members: Vec<WaddleRoomMemberEntry>,
    status: Option<String>,
}

impl RoomDetailsView {
    pub fn new(
        app: Entity<AppModel>,
        room_jid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            app,
            room_jid,
            name_input: cx.new(|cx| InputState::new(window, cx).placeholder("Room name")),
            desc_input: cx.new(|cx| InputState::new(window, cx).placeholder("Description")),
            invite_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Add member JID (alice@example.com)")
            }),
            current_config: None,
            members_only: false,
            public_room: true,
            forum: false,
            members: Vec::new(),
            status: None,
        };
        view.refresh(window, cx);
        view
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let room_jid = self.room_jid.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let cfg = client.fetch_room_config(room_jid.clone()).await.ok();
            let mut members = Vec::new();
            for aff in [
                WaddleMucAffiliation::Owner,
                WaddleMucAffiliation::Admin,
                WaddleMucAffiliation::Member,
            ] {
                if let Ok(list) = client.list_room_members(room_jid.clone(), aff).await {
                    members.extend(list);
                }
            }
            let _ = tx.send((cfg, members)).await;
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok((cfg_opt, members)) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.members = members;
                    if let Some(cfg) = cfg_opt {
                        if let Some(n) = &cfg.name {
                            this.name_input
                                .update(cx, |s, cx| s.set_value(n.clone(), window, cx));
                        }
                        if let Some(d) = &cfg.description {
                            this.desc_input
                                .update(cx, |s, cx| s.set_value(d.clone(), window, cx));
                        }
                        this.members_only = cfg.members_only.unwrap_or(false);
                        this.public_room = cfg.public_room.unwrap_or(true);
                        this.forum = cfg.forum.unwrap_or(false);
                        this.current_config = Some(cfg);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn save_config(&mut self, cx: &mut Context<Self>) {
        let Some(cfg) = &self.current_config else {
            self.status = Some("Config not loaded yet.".into());
            cx.notify();
            return;
        };
        let patch = diff_room_config(
            cfg,
            self.name_input.read(cx).value().as_ref(),
            self.desc_input.read(cx).value().as_ref(),
            self.members_only,
            self.public_room,
            self.forum,
        );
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
        let room_jid = self.room_jid.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.submit_room_config(room_jid, patch).await;
            let _ = tx.send(res).await;
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.status = Some(match res {
                        Ok(()) => "Room settings updated.".into(),
                        Err(e) => format!("Update failed: {e}"),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn grant_member(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.invite_input.read(cx).value().trim().to_owned();
        if target.is_empty() {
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
        let room_jid = self.room_jid.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client
                .set_room_affiliation(room_jid, target, WaddleMucAffiliation::Member, None)
                .await;
            let _ = tx.send(res).await;
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| match res {
                    Ok(()) => {
                        this.invite_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.refresh(window, cx);
                    }
                    Err(e) => {
                        this.status = Some(format!("Failed: {e}"));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn leave_room(&mut self, cx: &mut Context<Self>) {
        let (client_opt, nick) = {
            let m = self.app.read(cx);
            let acc = m.coordinator.active();
            (
                acc.and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client)),
                acc.map(|a| a.own_nick()).unwrap_or_else(|| "waddle".into()),
            )
        };
        let Some(client) = client_opt else {
            return;
        };
        let room_jid = self.room_jid.clone();
        runtime::spawn(async move {
            let _ = client
                .set_room_membership(room_jid.clone(), WaddleRoomMembership::Left, None)
                .await;
            client.leave_room(room_jid, nick).await;
        });
        let rjid = self.room_jid.clone();
        self.app.update(cx, |app, cx| {
            if let Some(acc) = app.coordinator.active_mut() {
                acc.conversations.retain(|c| c.jid != rjid);
                if acc.active_conversation.as_deref() == Some(rjid.as_str()) {
                    acc.active_conversation = acc.conversations.first().map(Conversation::key);
                }
            }
            app.modal = OverlayModal::None;
            cx.notify();
        });
    }
}

impl gpui_kit::Render for RoomDetailsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let own_bare = self
            .app
            .read(cx)
            .coordinator
            .active()
            .map(|a| a.own_bare_jid().to_string())
            .unwrap_or_default();
        let actor_aff = self
            .members
            .iter()
            .find(|m| m.jid.eq_ignore_ascii_case(&own_bare))
            .map_or(WaddleMucAffiliation::None, |m| m.affiliation);

        let app_close = self.app.clone();
        let app_admin = self.app.clone();
        let ent_save = cx.entity().clone();
        let ent_inv = cx.entity().clone();
        let ent_leave = cx.entity().clone();
        let ent_m = cx.entity().clone();
        let ent_f = cx.entity().clone();

        let mut members_col = div().flex().flex_col().gap(px(4.));
        for (ix, member) in self.members.iter().take(12).enumerate() {
            let is_self = member.jid.eq_ignore_ascii_case(&own_bare);
            let can_ban = allowed_affiliation_targets(actor_aff, member.affiliation, is_self)
                .contains(&WaddleMucAffiliation::Outcast);
            let show_kick = can_kick(actor_aff, false, is_self);
            let client_opt = self
                .app
                .read(cx)
                .coordinator
                .active()
                .and_then(|a| a.session.as_ref())
                .map(|s| Arc::clone(&s.client));
            let room_jid = self.room_jid.clone();
            let mjid = member.jid.clone();
            let nick_opt = member.nick.clone();
            members_col = members_col.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(format!("{} ({:?})", member.jid, member.affiliation))
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .when(show_kick && nick_opt.is_some(), |row| {
                                let c = client_opt.clone();
                                let r = room_jid.clone();
                                let n = nick_opt.unwrap_or_default();
                                row.child(
                                    Button::new(("rm-kick", ix))
                                        .secondary()
                                        .with_size(Size::XSmall)
                                        .label("Kick")
                                        .on_click(move |_, _, _| {
                                            if let Some(cli) = c.clone() {
                                                let r2 = r.clone();
                                                let n2 = n.clone();
                                                runtime::spawn(async move {
                                                    let _ = cli.kick_occupant(r2, n2, None).await;
                                                });
                                            }
                                        }),
                                )
                            })
                            .when(can_ban, |row| {
                                let c = client_opt.clone();
                                let r = room_jid.clone();
                                let t = mjid.clone();
                                row.child(
                                    Button::new(("rm-ban", ix))
                                        .danger()
                                        .with_size(Size::XSmall)
                                        .label("Ban")
                                        .on_click(move |_, _, _| {
                                            if let Some(cli) = c.clone() {
                                                let r2 = r.clone();
                                                let t2 = t.clone();
                                                runtime::spawn(async move {
                                                    let _ = cli
                                                        .set_room_affiliation(
                                                            r2,
                                                            t2,
                                                            WaddleMucAffiliation::Outcast,
                                                            None,
                                                        )
                                                        .await;
                                                });
                                            }
                                        }),
                                )
                            }),
                    ),
            );
        }

        div()
            .id("room-details-dialog")
            .role(Role::Dialog)
            .w(px(580.))
            .max_w_full()
            .max_h(px(660.))
            .overflow_y_scrollbar()
            .p(px(22.))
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
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(IconName::Info, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Room Details & Members"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                Button::new("rd-admin")
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::Shield)
                                    .label("Admin")
                                    .on_click(move |_, _, cx| {
                                        app_admin.update(cx, |app, cx| {
                                            app.modal = OverlayModal::Admin;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("rd-close")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::X)
                                    .accessibility_label("Close room details")
                                    .on_click(move |_, _, cx| {
                                        app_close.update(cx, |app, cx| {
                                            app.modal = OverlayModal::None;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                Label::new(self.room_jid.clone())
                    .text_xs()
                    .text_color(tokens.fg_soft),
            )
            .child(Input::new(&self.name_input))
            .child(Input::new(&self.desc_input))
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .child(
                        Switch::new("rd-members-only")
                            .checked(self.members_only)
                            .label("Members only")
                            .on_change(move |c, _, cx| {
                                let v = *c;
                                ent_m.update(cx, |this, cx| {
                                    this.members_only = v;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Switch::new("rd-forum")
                            .checked(self.forum)
                            .label("Forum")
                            .on_change(move |c, _, cx| {
                                let v = *c;
                                ent_f.update(cx, |this, cx| {
                                    this.forum = v;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(6.))
                    .child(div().flex_1().child(Input::new(&self.invite_input)))
                    .child(
                        Button::new("rd-add-member")
                            .secondary()
                            .with_size(Size::Small)
                            .label("Add Member")
                            .on_click(move |_, window, cx| {
                                ent_inv.update(cx, |v, cx| v.grant_member(window, cx));
                            }),
                    ),
            )
            .child(Label::new("Members").text_xs().font_semibold())
            .child(members_col)
            .when_some(self.status.clone(), |c, s| {
                c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
            })
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        Button::new("rd-leave")
                            .danger()
                            .with_size(Size::Small)
                            .label("Leave Room")
                            .on_click(move |_, _, cx| {
                                ent_leave.update(cx, |v, cx| v.leave_room(cx));
                            }),
                    )
                    .child(
                        Button::new("rd-save")
                            .primary()
                            .with_size(Size::Small)
                            .label("Save Settings")
                            .on_click(move |_, _, cx| {
                                ent_save.update(cx, |v, cx| v.save_config(cx));
                            }),
                    ),
            )
    }
}

pub struct RemoteServersView {
    app: Entity<AppModel>,
    domain_input: Entity<InputState>,
    listing: Option<WaddleServerListing>,
    status: Option<String>,
    _sub: Subscription,
}

impl RemoteServersView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let domain_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Remote server domain (e.g. waddle.social)")
        });
        let ent = cx.entity().clone();
        let sub = cx.subscribe_in(
            &domain_input,
            window,
            move |_, state, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    let d = state.read(cx).value().to_string();
                    ent.update(cx, |this, cx| this.browse(d, cx));
                }
            },
        );
        Self {
            app,
            domain_input,
            listing: None,
            status: None,
            _sub: sub,
        }
    }

    fn browse(&mut self, domain: String, cx: &mut Context<Self>) {
        let d = domain.trim().to_owned();
        if d.is_empty() {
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
            self.status = Some("Not connected.".into());
            cx.notify();
            return;
        };
        self.status = Some(format!("Browsing {d}…"));
        cx.notify();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.browse_server(d).await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(l) => {
                            this.status = None;
                            this.listing = Some(l);
                        }
                        Err(e) => this.status = Some(format!("Browse failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn follow(&mut self, addr: WaddleSpaceAddress, title: Option<String>, cx: &mut Context<Self>) {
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
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.follow_space(addr, title, true).await;
            let _ = tx.send(res).await;
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.status = Some(match res {
                        Ok(out) => format!("Followed ({} rooms joined).", out.joined.len()),
                        Err(e) => format!("Follow failed: {e}"),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for RemoteServersView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let app_close = self.app.clone();
        let ent_browse = cx.entity().clone();
        let d_input = self.domain_input.clone();

        let mut root = div()
            .id("remote-servers-dialog")
            .role(Role::Dialog)
            .w(px(520.))
            .max_w_full()
            .max_h(px(620.))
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
                            .child(icon(IconName::Globe, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("Remote Servers & Spaces"),
                            ),
                    )
                    .child(
                        Button::new("rs-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close remote servers")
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
                    .gap(px(6.))
                    .child(div().flex_1().child(Input::new(&self.domain_input)))
                    .child(
                        Button::new("rs-go")
                            .primary()
                            .with_size(Size::Small)
                            .label("Browse")
                            .on_click(move |_, _, cx| {
                                let d = d_input.read(cx).value().to_string();
                                ent_browse.update(cx, |v, cx| v.browse(d, cx));
                            }),
                    ),
            )
            .when_some(self.status.clone(), |c, s| {
                c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
            });

        if let Some(listing) = &self.listing {
            let mut list_col = div().flex().flex_col().gap(px(6.));
            for (ix, sp) in listing.spaces.iter().enumerate() {
                let ent_f = cx.entity().clone();
                let addr = sp.address.clone();
                let title = sp.title.clone();
                let lbl = title.clone().unwrap_or_else(|| sp.address.node.clone());
                list_col = list_col.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            Label::new(format!("Space: {lbl}"))
                                .text_xs()
                                .font_semibold(),
                        )
                        .child(
                            Button::new(("rs-follow", ix))
                                .secondary()
                                .with_size(Size::XSmall)
                                .label("Follow & Join")
                                .on_click(move |_, _, cx| {
                                    ent_f.update(cx, |v, cx| {
                                        v.follow(addr.clone(), title.clone(), cx);
                                    });
                                }),
                        ),
                );
            }
            for (ix, rm) in listing.loose_rooms.iter().take(8).enumerate() {
                let rjid = rm.jid.to_string();
                let rname = rm.name.clone();
                let client_opt = self
                    .app
                    .read(cx)
                    .coordinator
                    .active()
                    .and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client));
                list_col = list_col.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            Label::new(rm.name.clone().unwrap_or_else(|| rm.jid.to_string()))
                                .text_xs(),
                        )
                        .when(rm.joinable, |row| {
                            row.child(
                                Button::new(("rs-join", ix))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("Join")
                                    .on_click(move |_, _, _| {
                                        if let Some(cli) = client_opt.clone() {
                                            let j = rjid.clone();
                                            let n = rname.clone();
                                            runtime::spawn(async move {
                                                let _ = cli.add_channel(j, n).await;
                                            });
                                        }
                                    }),
                            )
                        }),
                );
            }
            root = root.child(list_col);
        }

        root
    }
}
