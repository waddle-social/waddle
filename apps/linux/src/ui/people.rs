//! People directory (`PeopleView`), own vCard4 / avatar / presence / mood /
//! activity / tune editor (`ProfileDialogView`), and contact details sheet
//! (`PersonSheetView`).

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
    StatefulInteractiveElement, Subscription, TestSupportExt, Window,
};
use waddle_xmpp_client_ffi::{WaddlePepProfile, WaddleTune, WaddleUserSearchEntry, WaddleVCard4};

use crate::core::runtime;
use crate::core::session::presence::{
    display_name_for_jid, encode_avatar_png, mood_label, tune_label, EffectiveShow, PresenceMode,
    PICKER_ACTIVITIES, PICKER_MOODS,
};
use crate::core::session::{Conversation, ConversationKind, Flavor};
use crate::platform::portals;
use crate::theme::{polar_tokens, DISPLAY_FONT_FAMILY};
use crate::ui::app::{AppModel, OverlayModal};
use crate::ui::brand::{
    avatar_circle, empty_state, icon, presence_dot, section_header, spot_empty_image, PresenceKind,
};

pub struct PeopleView {
    app: Entity<AppModel>,
    search_input: Entity<InputState>,
    directory_hits: Vec<WaddleUserSearchEntry>,
    searching: bool,
    error: Option<String>,
    _sub: Subscription,
}

impl PeopleView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search users by name or JID…"));
        let ent = cx.entity().clone();
        let sub = cx.subscribe_in(
            &search_input,
            window,
            move |_, state, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    let q = state.read(cx).value().to_string();
                    ent.update(cx, |this, cx| this.search_directory(q, cx));
                }
            },
        );
        Self {
            app,
            search_input,
            directory_hits: Vec::new(),
            searching: false,
            error: None,
            _sub: sub,
        }
    }

    fn search_directory(&mut self, query: String, cx: &mut Context<Self>) {
        if query.trim().is_empty() {
            self.directory_hits.clear();
            cx.notify();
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
            self.error = Some("Connect first to search the directory.".into());
            cx.notify();
            return;
        };
        self.searching = true;
        self.error = None;
        cx.notify();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.search_users(query).await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.searching = false;
                    match res {
                        Ok(hits) => this.directory_hits = hits,
                        Err(e) => this.error = Some(format!("Search failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for PeopleView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let (roster, presence_map, status_map) = {
            let model = self.app.read(cx);
            if let Some(acc) = model.coordinator.active() {
                (
                    acc.roster.clone(),
                    acc.presence.by_jid.clone(),
                    acc.presence.status_by_jid.clone(),
                )
            } else {
                (Vec::new(), Default::default(), Default::default())
            }
        };
        let search_btn = cx.entity().clone();
        let q_input = self.search_input.clone();

        let mut body = div()
            .id("people-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(px(20.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .p(px(12.))
                    .rounded(px(14.))
                    .bg(tokens.surface)
                    .border_1()
                    .border_color(tokens.border_soft)
                    .shadow(tokens.elev_1())
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon(IconName::Search, 15., tokens.fg_soft))
                    .child(div().flex_1().child(Input::new(&self.search_input)))
                    .child(
                        Button::new("people-search-go")
                            .primary()
                            .with_size(Size::Small)
                            .icon(IconName::Search)
                            .label(if self.searching {
                                "Searching…"
                            } else {
                                "Find Users"
                            })
                            .on_click(move |_, _, cx| {
                                let q = q_input.read(cx).value().to_string();
                                search_btn.update(cx, |v, cx| v.search_directory(q, cx));
                            }),
                    ),
            )
            .when_some(self.error.clone(), |c, err| {
                c.child(Label::new(err).text_xs().text_color(tokens.danger_text))
            });

        if !self.directory_hits.is_empty() {
            let mut hits_col = div().flex().flex_col().gap(px(8.)).child(
                div()
                    .text_size(px(11.))
                    .font_bold()
                    .text_color(tokens.fg_soft)
                    .child("DIRECTORY RESULTS"),
            );
            for (ix, hit) in self.directory_hits.iter().enumerate() {
                hits_col = hits_col.child(person_row(
                    &self.app,
                    ix + 1000,
                    &hit.jid,
                    hit.display_name.as_deref().or(Some(hit.username.as_str())),
                    presence_map.get(&hit.jid).copied(),
                    None,
                    cx,
                ));
            }
            body = body.child(hits_col);
        }

        let mut roster_col = div().flex().flex_col().gap(px(8.)).child(
            div()
                .text_size(px(11.))
                .font_bold()
                .text_color(tokens.fg_soft)
                .child("CONTACTS"),
        );
        if roster.is_empty() {
            roster_col = roster_col.child(empty_state(
                spot_empty_image(),
                "No contacts yet",
                "Search the user directory above to find people and start a conversation.",
                &tokens,
            ));
        } else {
            for (ix, contact) in roster.iter().enumerate() {
                roster_col = roster_col.child(person_row(
                    &self.app,
                    ix,
                    &contact.jid,
                    contact.name.as_deref(),
                    presence_map.get(&contact.jid).copied(),
                    status_map.get(&contact.jid).map(String::as_str),
                    cx,
                ));
            }
        }
        body = body.child(roster_col);

        div()
            .id("people-view")
            .role(Role::Region)
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(tokens.bg)
            .flex()
            .flex_col()
            .child(section_header(
                "People & Directory",
                Some("Contacts, presence, and community user search".into()),
                IconName::Users,
                None,
                &tokens,
            ))
            .child(body)
    }
}

fn person_row(
    app: &Entity<AppModel>,
    ix: usize,
    jid: &str,
    display: Option<&str>,
    show: Option<EffectiveShow>,
    status: Option<&str>,
    cx: &gpui_kit::App,
) -> impl IntoElement {
    let tokens = polar_tokens(cx);
    let label = display
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| display_name_for_jid(jid));
    let eff = show.unwrap_or(EffectiveShow::Offline);
    let show_label = eff.label();
    let presence_kind = match eff {
        EffectiveShow::Online => PresenceKind::Available,
        EffectiveShow::Away | EffectiveShow::Xa => PresenceKind::Away,
        EffectiveShow::Dnd => PresenceKind::Dnd,
        EffectiveShow::Offline => PresenceKind::Offline,
    };
    let app_sheet = app.clone();
    let app_dm = app.clone();
    let app_call = app.clone();
    let jid_sheet = jid.to_owned();
    let jid_dm = jid.to_owned();
    let jid_call = jid.to_owned();
    let name_dm = label.clone();

    div()
        .id(("person-row", ix))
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
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .min_w_0()
                .child(
                    div()
                        .relative()
                        .child(avatar_circle(&label, 38., &tokens))
                        .child(
                            div()
                                .absolute()
                                .right(px(-2.))
                                .bottom(px(-2.))
                                .child(presence_dot(presence_kind, 10., tokens.surface, &tokens)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .min_w_0()
                        .child(Label::new(label).text_sm().font_bold())
                        .child(
                            Label::new(match status {
                                Some(st) => format!("{jid} · {show_label} · {st}"),
                                None => format!("{jid} · {show_label}"),
                            })
                            .text_xs()
                            .text_color(tokens.fg_soft),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    Button::new(("p-info", ix))
                        .ghost()
                        .with_size(Size::XSmall)
                        .icon(IconName::User)
                        .label("Profile")
                        .on_click(move |_, _, cx| {
                            let target = jid_sheet.clone();
                            app_sheet.update(cx, |app, cx| {
                                app.modal = OverlayModal::PersonSheet(target);
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new(("p-dm", ix))
                        .secondary()
                        .with_size(Size::XSmall)
                        .icon(IconName::MessageCircle)
                        .label("Message")
                        .on_click(move |_, window, cx| {
                            let target = jid_dm.clone();
                            let dname = name_dm.clone();
                            app_dm.update(cx, |app, cx| {
                                if let Some(acc) = app.coordinator.active_mut() {
                                    if !acc.conversations.iter().any(|c| c.jid == target) {
                                        acc.conversations.push(Conversation {
                                            jid: target.clone(),
                                            name: dname,
                                            kind: ConversationKind::Direct,
                                            is_group_dm: false,
                                            autojoin: false,
                                            flavor: Flavor::Plain,
                                            members_only: None,
                                            thread: None,
                                            unread: 0,
                                            mention_unread: 0,
                                            space_id: None,
                                            space_name: None,
                                            server_domain: target
                                                .split('@')
                                                .nth(1)
                                                .map(str::to_owned),
                                        });
                                    }
                                }
                                app.select_conversation(&target, Some(window), cx);
                            });
                        }),
                )
                .child(
                    Button::new(("p-call", ix))
                        .primary()
                        .with_size(Size::XSmall)
                        .icon(IconName::Phone)
                        .label("Call")
                        .on_click(move |_, _, cx| {
                            let target = jid_call.clone();
                            app_call.update(cx, |app, cx| app.start_1on1_call(target, cx));
                        }),
                ),
        )
}

pub struct ProfileDialogView {
    app: Entity<AppModel>,
    full_name: Entity<InputState>,
    nickname: Entity<InputState>,
    pronouns: Entity<InputState>,
    bio_note: Entity<InputState>,
    status_text: Entity<InputState>,
    tune_artist: Entity<InputState>,
    tune_title: Entity<InputState>,
    selected_mood: Option<String>,
    selected_activity: Option<String>,
    loaded_for: Option<crate::core::accounts::AccountKey>,
    status_msg: Option<String>,
}

impl ProfileDialogView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let full_name = cx.new(|cx| InputState::new(window, cx).placeholder("Full Name"));
        let nickname = cx.new(|cx| InputState::new(window, cx).placeholder("Nickname"));
        let pronouns = cx.new(|cx| InputState::new(window, cx).placeholder("Pronouns"));
        let bio_note = cx.new(|cx| InputState::new(window, cx).placeholder("Short bio"));
        let status_text = cx.new(|cx| InputState::new(window, cx).placeholder("Status message"));
        let tune_artist = cx.new(|cx| InputState::new(window, cx).placeholder("Tune artist"));
        let tune_title = cx.new(|cx| InputState::new(window, cx).placeholder("Tune track title"));

        Self {
            app,
            full_name,
            nickname,
            pronouns,
            bio_note,
            status_text,
            tune_artist,
            tune_title,
            selected_mood: None,
            selected_activity: None,
            loaded_for: None,
            status_msg: None,
        }
    }

    fn load_own_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        self.loaded_for = Some(origin_key);
        let Some(client) = client_opt else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let vcard = client.fetch_own_vcard4().await.ok().flatten();
            let _ = tx.send(vcard).await;
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Some(vc)) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Some(v) = vc.full_name {
                        this.full_name
                            .update(cx, |s, cx| s.set_value(v, window, cx));
                    }
                    if let Some(v) = vc.nickname {
                        this.nickname.update(cx, |s, cx| s.set_value(v, window, cx));
                    }
                    if let Some(v) = vc.pronouns {
                        this.pronouns.update(cx, |s, cx| s.set_value(v, window, cx));
                    }
                    if let Some(v) = vc.note {
                        this.bio_note.update(cx, |s, cx| s.set_value(v, window, cx));
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn save_all(&mut self, cx: &mut Context<Self>) {
        let vcard = WaddleVCard4 {
            full_name: non_empty(self.full_name.read(cx).value().as_ref()),
            nickname: non_empty(self.nickname.read(cx).value().as_ref()),
            pronouns: non_empty(self.pronouns.read(cx).value().as_ref()),
            note: non_empty(self.bio_note.read(cx).value().as_ref()),
            url: None,
            photo_uri: None,
        };
        let status = non_empty(self.status_text.read(cx).value().as_ref());
        let mood = self.selected_mood.clone();
        let activity = self.selected_activity.clone();
        let artist = non_empty(self.tune_artist.read(cx).value().as_ref());
        let title = non_empty(self.tune_title.read(cx).value().as_ref());

        let (client_opt, skip_activity, mode) = {
            self.app.update(cx, |app, _| {
                if let Some(acc) = app.coordinator.active_mut() {
                    acc.presence.status_message = status.clone();
                }
            });
            let model = self.app.read(cx);
            let acc = model.coordinator.active();
            (
                acc.and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client)),
                acc.is_some_and(|a| a.presence.has_remote_call_activity()),
                acc.map_or(PresenceMode::Automatic, |a| a.presence.mode),
            )
        };

        let Some(client) = client_opt else {
            self.status_msg = Some("Not connected.".into());
            cx.notify();
            return;
        };

        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let _ = client.publish_vcard4(vcard).await;
            let show = match mode {
                PresenceMode::Automatic | PresenceMode::Online => None,
                PresenceMode::Away => Some("away".to_owned()),
                PresenceMode::Dnd => Some("dnd".to_owned()),
            };
            client.send_presence(status, show, None).await;
            match mood {
                Some(kind) => {
                    let _ = client.publish_mood(kind, None).await;
                }
                None => {
                    let _ = client.retract_mood().await;
                }
            }
            if !skip_activity {
                match activity {
                    Some(gen) => {
                        let _ = client.publish_activity(gen, None, None, None).await;
                    }
                    None => {
                        let _ = client.retract_activity().await;
                    }
                }
            }
            if artist.is_some() || title.is_some() {
                let _ = client
                    .publish_tune(WaddleTune {
                        artist,
                        title,
                        source: None,
                        track: None,
                        uri: None,
                        length_seconds: None,
                        rating: None,
                    })
                    .await;
            } else {
                let _ = client.retract_tune().await;
            }
            let _ = tx.send(()).await;
        });

        cx.spawn(async move |this, cx| {
            if rx.recv().await.is_ok() {
                let _ = this.update(cx, |this, cx| {
                    this.status_msg = Some("Profile updated.".into());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn upload_avatar(&mut self, cx: &mut Context<Self>) {
        let client_opt = self
            .app
            .read(cx)
            .coordinator
            .active()
            .and_then(|a| a.session.as_ref())
            .map(|s| Arc::clone(&s.client));
        let Some(client) = client_opt else {
            self.status_msg = Some("Connect before uploading an avatar.".into());
            cx.notify();
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = async {
                let path = portals::pick_open_file("Select Avatar Image", true)
                    .await
                    .ok_or_else(|| "Cancelled".to_owned())?;
                let raw = tokio::fs::read(&path)
                    .await
                    .map_err(|_| "Could not read image".to_owned())?;
                let (png, w, h) = encode_avatar_png(&raw).map_err(|e| e.to_string())?;
                client
                    .publish_avatar(png, "image/png".into(), w, h)
                    .await
                    .map_err(|e| e.to_string())
            }
            .await;
            let _ = tx.send(res).await;
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.status_msg = Some(match res {
                        Ok(_) => "Avatar published.".into(),
                        Err(e) => e,
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for ProfileDialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_connected = {
            let m = self.app.read(cx);
            m.coordinator
                .active()
                .filter(|a| a.session.is_some())
                .map(|a| a.key.clone())
        };
        if let Some(key) = active_connected {
            if self.loaded_for.as_ref() != Some(&key) {
                self.load_own_profile(window, cx);
            }
        } else {
            self.loaded_for = None;
        }
        let tokens = polar_tokens(cx);
        let mode = self
            .app
            .read(cx)
            .coordinator
            .active()
            .map_or(PresenceMode::Automatic, |a| a.presence.mode);
        let app_close = self.app.clone();
        let ent_save = cx.entity().clone();
        let ent_avatar = cx.entity().clone();

        let mut presence_row = div().flex().gap(px(4.));
        for (ix, (pm, lbl)) in [
            (PresenceMode::Automatic, "Auto"),
            (PresenceMode::Online, "Online"),
            (PresenceMode::Away, "Away"),
            (PresenceMode::Dnd, "DND"),
        ]
        .into_iter()
        .enumerate()
        {
            let app_pm = self.app.clone();
            let btn = Button::new(("pm", ix)).with_size(Size::XSmall).label(lbl);
            let btn = if pm == mode {
                btn.primary()
            } else {
                btn.secondary()
            };
            presence_row = presence_row.child(btn.on_click(move |_, _, cx| {
                app_pm.update(cx, |app, cx| {
                    if let Some(acc) = app.coordinator.active_mut() {
                        acc.presence.mode = pm;
                        if let Some(s) = &acc.session {
                            let c = Arc::clone(&s.client);
                            runtime::spawn(async move {
                                let _ = c.publish_status_preference(pm.into()).await;
                            });
                        }
                    }
                    cx.notify();
                });
            }));
        }

        let mut moods_row = div().flex().flex_wrap().gap(px(4.));
        for (ix, m) in PICKER_MOODS.iter().enumerate() {
            let ent_m = cx.entity().clone();
            let selected = self.selected_mood.as_deref() == Some(*m);
            let btn = Button::new(("mood", ix)).with_size(Size::XSmall).label(*m);
            let btn = if selected { btn.primary() } else { btn.ghost() };
            moods_row = moods_row.child(btn.on_click(move |_, _, cx| {
                ent_m.update(cx, |v, cx| {
                    v.selected_mood = if selected {
                        None
                    } else {
                        Some((*m).to_owned())
                    };
                    cx.notify();
                });
            }));
        }

        let mut acts_row = div().flex().flex_wrap().gap(px(4.));
        for (ix, a) in PICKER_ACTIVITIES.iter().enumerate() {
            let ent_a = cx.entity().clone();
            let selected = self.selected_activity.as_deref() == Some(*a);
            let btn = Button::new(("act", ix)).with_size(Size::XSmall).label(*a);
            let btn = if selected { btn.primary() } else { btn.ghost() };
            acts_row = acts_row.child(btn.on_click(move |_, _, cx| {
                ent_a.update(cx, |v, cx| {
                    v.selected_activity = if selected {
                        None
                    } else {
                        Some((*a).to_owned())
                    };
                    cx.notify();
                });
            }));
        }

        div()
            .id("profile-dialog")
            .role(Role::Dialog)
            .w(px(480.))
            .max_w_full()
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
                            .child(icon(IconName::User, 16., tokens.action))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child("My Profile"),
                            ),
                    )
                    .child(
                        Button::new("prof-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close profile")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(presence_row)
            .child(Input::new(&self.status_text))
            .child(Input::new(&self.full_name))
            .child(Input::new(&self.nickname))
            .child(Input::new(&self.pronouns))
            .child(Input::new(&self.bio_note))
            .child(Label::new("Mood (XEP-0107)").text_xs().font_semibold())
            .child(moods_row)
            .child(Label::new("Activity (XEP-0108)").text_xs().font_semibold())
            .child(acts_row)
            .child(
                div()
                    .flex()
                    .gap(px(6.))
                    .child(div().flex_1().child(Input::new(&self.tune_artist)))
                    .child(div().flex_1().child(Input::new(&self.tune_title))),
            )
            .when_some(self.status_msg.clone(), |c, s| {
                c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
            })
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        Button::new("prof-avatar")
                            .secondary()
                            .with_size(Size::Small)
                            .label("Upload Avatar")
                            .on_click(move |_, _, cx| {
                                ent_avatar.update(cx, |v, cx| v.upload_avatar(cx));
                            }),
                    )
                    .child(
                        Button::new("prof-save")
                            .primary()
                            .with_size(Size::Small)
                            .label("Save Profile")
                            .on_click(move |_, _, cx| {
                                ent_save.update(cx, |v, cx| v.save_all(cx));
                            }),
                    ),
            )
    }
}

pub struct PersonSheetView {
    app: Entity<AppModel>,
    jid: String,
    vcard: Option<WaddleVCard4>,
    pep: Option<WaddlePepProfile>,
    blocked: bool,
    status: Option<String>,
}

impl PersonSheetView {
    pub fn new(
        app: Entity<AppModel>,
        jid: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            app,
            jid,
            vcard: None,
            pep: None,
            blocked: false,
            status: None,
        };
        view.fetch(window, cx);
        view
    }

    fn fetch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (client_opt, is_remote, own_domain) = {
            let model = self.app.read(cx);
            let acc = model.coordinator.active();
            let own_d = acc.map(|a| a.own_domain()).unwrap_or_default();
            let jid_domain = self.jid.split('@').nth(1).unwrap_or("");
            (
                acc.and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client)),
                !jid_domain.is_empty() && !jid_domain.eq_ignore_ascii_case(&own_d),
                own_d,
            )
        };
        let _ = own_domain;
        let Some(client) = client_opt else {
            return;
        };
        let jid = self.jid.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let vcard = if is_remote {
                client.fetch_remote_vcard4(jid.clone()).await.ok().flatten()
            } else {
                client.fetch_vcard4(jid.clone()).await.ok().flatten()
            };
            let pep = client.fetch_user_pep_profile(jid.clone()).await.ok();
            let block_list = client.fetch_block_list().await.ok().unwrap_or_default();
            let is_blocked = block_list
                .iter()
                .any(|b| b.to_string().eq_ignore_ascii_case(&jid));
            let _ = tx.send((vcard, pep, is_blocked)).await;
        });

        cx.spawn_in(window, async move |this, cx| {
            if let Ok((vcard, pep, blocked)) = rx.recv().await {
                let _ = this.update_in(cx, |this, _, cx| {
                    this.vcard = vcard;
                    this.pep = pep;
                    this.blocked = blocked;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn toggle_block(&mut self, cx: &mut Context<Self>) {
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
        let jid = self.jid.clone();
        let currently_blocked = self.blocked;
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = if currently_blocked {
                client.unblock_jids(vec![jid]).await
            } else {
                client.block_jids(vec![jid]).await
            };
            let _ = tx.send(res).await;
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(()) => this.blocked = !currently_blocked,
                        Err(e) => this.status = Some(format!("Block action failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for PersonSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = polar_tokens(cx);
        let name = self
            .vcard
            .as_ref()
            .and_then(|v| v.full_name.clone().or_else(|| v.nickname.clone()))
            .unwrap_or_else(|| display_name_for_jid(&self.jid));
        let app_close = self.app.clone();
        let app_call = self.app.clone();
        let jid_call = self.jid.clone();
        let ent_blk = cx.entity().clone();

        div()
            .id("person-sheet")
            .role(Role::Dialog)
            .w(px(440.))
            .max_w_full()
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
                            .gap(px(10.))
                            .child(avatar_circle(&name, 40., &tokens))
                            .child(
                                div()
                                    .font_family(DISPLAY_FONT_FAMILY)
                                    .text_size(px(18.))
                                    .font_bold()
                                    .text_color(tokens.fg)
                                    .child(name),
                            ),
                    )
                    .child(
                        Button::new("ps-close")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close profile sheet")
                            .on_click(move |_, _, cx| {
                                app_close.update(cx, |app, cx| {
                                    app.modal = OverlayModal::None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                Label::new(self.jid.clone())
                    .text_xs()
                    .text_color(tokens.fg_soft),
            )
            .when_some(
                self.vcard.as_ref().and_then(|v| v.pronouns.clone()),
                |c, p| c.child(Label::new(format!("Pronouns: {p}")).text_xs()),
            )
            .when_some(self.vcard.as_ref().and_then(|v| v.note.clone()), |c, n| {
                c.child(Label::new(n).text_xs().text_color(tokens.fg_muted))
            })
            .when_some(self.pep.as_ref().and_then(|p| p.mood.clone()), |c, m| {
                c.child(Label::new(format!("Mood: {}", mood_label(&m))).text_xs())
            })
            .when_some(
                self.pep.as_ref().and_then(|p| p.activity.clone()),
                |c, a| c.child(Label::new(format!("Activity: {}", a.general)).text_xs()),
            )
            .when_some(
                self.pep
                    .as_ref()
                    .and_then(|p| p.tune.as_ref())
                    .and_then(tune_label),
                |c, label| c.child(Label::new(format!("Listening: {label}")).text_xs()),
            )
            .when_some(self.status.clone(), |c, s| {
                c.child(Label::new(s).text_xs().text_color(tokens.danger_text))
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        Button::new("ps-call")
                            .primary()
                            .with_size(Size::Small)
                            .label("Voice Call")
                            .on_click(move |_, _, cx| {
                                let target = jid_call.clone();
                                app_call.update(cx, |app, cx| app.start_1on1_call(target, cx));
                            }),
                    )
                    .child(
                        Button::new("ps-block")
                            .danger()
                            .with_size(Size::Small)
                            .label(if self.blocked {
                                "Unblock"
                            } else {
                                "Block User"
                            })
                            .on_click(move |_, _, cx| {
                                ent_blk.update(cx, |v, cx| v.toggle_block(cx));
                            }),
                    ),
            )
    }
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
