//! Community Calendar (xCal): 90-day expanded agenda + month grid,
//! RSVP (Going / Maybe / Declined), and owner create/retract event CRUD.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Datelike, Local, NaiveDate, Utc};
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
    px, AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, Role,
    StatefulInteractiveElement, TestSupportExt, Window,
};
use waddle_xmpp_client_ffi::{WaddleCalendarDate, WaddleEvent, WaddleEventParticipation};

use crate::core::accounts::AccountKey;
use crate::core::runtime;
use crate::core::session::community::{expand_agenda_90_days, midnight_utc_ms, rsvp_counts};
use crate::theme::polar_tokens;
use crate::ui::app::AppModel;
use crate::ui::brand::{empty_state, section_header, spot_empty_image};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalTab {
    Agenda,
    Month,
}

pub struct CalendarView {
    app: Entity<AppModel>,
    tab: CalTab,
    summary_input: Entity<InputState>,
    date_input: Entity<InputState>,
    location_input: Entity<InputState>,
    loaded_for: Option<AccountKey>,
    status: Option<String>,
}

impl CalendarView {
    pub fn new(app: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let me = Self {
            app,
            tab: CalTab::Agenda,
            summary_input: cx.new(|cx| InputState::new(window, cx).placeholder("New event title")),
            date_input: cx.new(|cx| InputState::new(window, cx).placeholder("YYYY-MM-DD")),
            location_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("Location or room link")),
            loaded_for: None,
            status: None,
        };
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
        me.date_input
            .update(cx, |s, cx| s.set_value(today, window, cx));
        me
    }

    pub fn refresh_events(&mut self, cx: &mut Context<Self>) {
        let (origin_key, client_opt, community_jid) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
                acc.services.as_ref().and_then(|s| s.community.clone()),
            )
        };
        self.loaded_for = Some(origin_key.clone());
        let (Some(client), Some(cjid)) = (client_opt, community_jid) else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.fetch_community_events(cjid).await;
            let _ = tx.send(res).await;
        });

        let app_h = self.app.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(events)) = rx.recv().await {
                app_h.update(cx, |app, cx| {
                    if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                        acc.calendar.events = events;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn create_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let summary = self.summary_input.read(cx).value().trim().to_owned();
        let date_str = self.date_input.read(cx).value().trim().to_owned();
        let location = {
            let raw = self.location_input.read(cx).value().trim().to_owned();
            (!raw.is_empty()).then_some(raw)
        };
        let Ok(date) = NaiveDate::parse_from_str(&date_str, "%Y-%m-%d") else {
            self.status = Some("Enter date as YYYY-MM-DD.".into());
            cx.notify();
            return;
        };
        if summary.is_empty() {
            self.status = Some("Enter an event title.".into());
            cx.notify();
            return;
        }
        let Some(start_ms) = midnight_utc_ms(date) else {
            return;
        };
        let (origin_key, client_opt, community_jid) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
                acc.services.as_ref().and_then(|s| s.community.clone()),
            )
        };
        let (Some(client), Some(cjid)) = (client_opt, community_jid) else {
            self.status = Some("Community calendar service unavailable.".into());
            cx.notify();
            return;
        };

        let event = WaddleEvent {
            id: String::new(),
            uid: String::new(),
            summary,
            description: None,
            location,
            organizer: None,
            workspace_room: None,
            start: Some(WaddleCalendarDate::DateTime {
                timestamp_ms: start_ms,
            }),
            end: Some(WaddleCalendarDate::DateTime {
                timestamp_ms: start_ms + 3_600_000,
            }),
            attendees: Vec::new(),
            recurrence: None,
            excluded: Vec::new(),
            overrides: Vec::new(),
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.publish_community_event(cjid, event).await;
            let _ = tx.send(res).await;
        });

        let app_h = self.app.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update_in(cx, |this, window, cx| {
                    match res {
                        Ok(created) => {
                            this.summary_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.status = Some("Event published.".into());
                            app_h.update(cx, |app, cx| {
                                if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                                    acc.calendar.events.push(created);
                                }
                                cx.notify();
                            });
                        }
                        Err(e) => this.status = Some(format!("Create failed: {e}")),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn send_rsvp(&mut self, uid: String, status: WaddleEventParticipation, cx: &mut Context<Self>) {
        let (client_opt, community_jid, self_jid) = {
            let m = self.app.read(cx);
            let acc = m.coordinator.active();
            (
                acc.and_then(|a| a.session.as_ref())
                    .map(|s| Arc::clone(&s.client)),
                acc.and_then(|a| a.services.as_ref()?.community.clone()),
                acc.map(|a| a.own_bare_jid().to_string())
                    .unwrap_or_default(),
            )
        };
        let (Some(client), Some(cjid)) = (client_opt, community_jid) else {
            return;
        };
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client
                .rsvp_community_event(cjid, uid, self_jid, status)
                .await;
            let _ = tx.send(res).await;
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.status = Some(match res {
                        Ok(()) => "RSVP recorded.".into(),
                        Err(ref e) => format!("RSVP failed: {e}"),
                    });
                    if res.is_ok() {
                        this.refresh_events(cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn delete_event(&mut self, id: String, cx: &mut Context<Self>) {
        let (origin_key, client_opt, community_jid) = {
            let m = self.app.read(cx);
            let Some(acc) = m.coordinator.active() else {
                return;
            };
            (
                acc.key.clone(),
                acc.session.as_ref().map(|s| Arc::clone(&s.client)),
                acc.services.as_ref().and_then(|s| s.community.clone()),
            )
        };
        let (Some(client), Some(cjid)) = (client_opt, community_jid) else {
            return;
        };
        let id_c = id.clone();
        let (tx, rx) = async_channel::bounded(1);
        runtime::spawn(async move {
            let res = client.retract_community_event(cjid, id_c).await;
            let _ = tx.send(res).await;
        });
        let app_h = self.app.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(())) = rx.recv().await {
                app_h.update(cx, |app, cx| {
                    if let Some(acc) = app.coordinator.accounts.get_mut(&origin_key) {
                        acc.calendar.events.retain(|e| e.id != id);
                    }
                    cx.notify();
                });
                let _ = this.update(cx, |this, cx| {
                    this.status = Some("Event removed.".into());
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl gpui_kit::Render for CalendarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_connected = {
            let m = self.app.read(cx);
            m.coordinator
                .active()
                .filter(|a| a.session.is_some() && a.services.is_some())
                .map(|a| a.key.clone())
        };
        if let Some(key) = active_connected {
            if self.loaded_for.as_ref() != Some(&key) {
                self.refresh_events(cx);
            }
        } else {
            self.loaded_for = None;
        }
        let tokens = polar_tokens(cx);
        let events = self
            .app
            .read(cx)
            .coordinator
            .active()
            .map(|a| a.calendar.events.clone())
            .unwrap_or_default();
        let (by_day, _) = expand_agenda_90_days(&events, Utc::now());

        let ent_tab_ag = cx.entity().clone();
        let ent_tab_mo = cx.entity().clone();
        let ent_ref = cx.entity().clone();
        let ent_add = cx.entity().clone();

        let body = match self.tab {
            CalTab::Agenda => render_agenda(&by_day, cx),
            CalTab::Month => render_month_summary(&by_day, cx),
        };

        let header_controls: AnyElement = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                Button::new("cal-agenda-tab")
                    .with_size(Size::Small)
                    .label("90-Day Agenda")
                    .with_variant(if self.tab == CalTab::Agenda {
                        gpui_kit::component::button::ButtonVariant::Primary
                    } else {
                        gpui_kit::component::button::ButtonVariant::Secondary
                    })
                    .on_click(move |_, _, cx| {
                        ent_tab_ag.update(cx, |v, cx| {
                            v.tab = CalTab::Agenda;
                            cx.notify();
                        });
                    }),
            )
            .child(
                Button::new("cal-month-tab")
                    .with_size(Size::Small)
                    .label("Month Grid")
                    .with_variant(if self.tab == CalTab::Month {
                        gpui_kit::component::button::ButtonVariant::Primary
                    } else {
                        gpui_kit::component::button::ButtonVariant::Secondary
                    })
                    .on_click(move |_, _, cx| {
                        ent_tab_mo.update(cx, |v, cx| {
                            v.tab = CalTab::Month;
                            cx.notify();
                        });
                    }),
            )
            .child(
                Button::new("cal-refresh")
                    .ghost()
                    .with_size(Size::Small)
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh events")
                    .on_click(move |_, _, cx| {
                        ent_ref.update(cx, |v, cx| v.refresh_events(cx));
                    }),
            )
            .into_any_element();

        div()
            .id("calendar-view")
            .role(Role::Region)
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(tokens.bg)
            .flex()
            .flex_col()
            .child(section_header(
                "Calendar",
                Some("Upcoming 90-day community schedule & RSVPs".into()),
                IconName::Calendar,
                Some(header_controls),
                &tokens,
            ))
            .child(
                div()
                    .id("cal-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p(px(20.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(
                        div()
                            .p(px(14.))
                            .rounded(px(16.))
                            .bg(tokens.surface)
                            .border_1()
                            .border_color(tokens.border_soft)
                            .shadow(tokens.elev_1())
                            .flex()
                            .gap(px(8.))
                            .child(div().flex_1().child(Input::new(&self.summary_input)))
                            .child(div().w(px(130.)).child(Input::new(&self.date_input)))
                            .child(div().flex_1().child(Input::new(&self.location_input)))
                            .child(
                                Button::new("cal-create")
                                    .primary()
                                    .with_size(Size::Small)
                                    .icon(IconName::Plus)
                                    .label("Add Event")
                                    .on_click(move |_, window, cx| {
                                        ent_add.update(cx, |v, cx| v.create_event(window, cx));
                                    }),
                            ),
                    )
                    .when_some(self.status.clone(), |c, s| {
                        c.child(Label::new(s).text_xs().text_color(tokens.fg_muted))
                    })
                    .child(body),
            )
    }
}

fn render_agenda(
    by_day: &BTreeMap<NaiveDate, Vec<crate::core::session::community::AgendaOccurrence>>,
    cx: &mut Context<CalendarView>,
) -> gpui_kit::AnyElement {
    let tokens = polar_tokens(cx);
    if by_day.is_empty() {
        return empty_state(
            spot_empty_image(),
            "No upcoming events",
            "Nothing scheduled in the next 90 days. Add an event above.",
            &tokens,
        )
        .into_any_element();
    }
    let mut col = div().flex().flex_col().gap(px(12.));
    let mut card_ix = 0usize;
    for (day, occs) in by_day {
        let mut day_col = div().flex().flex_col().gap(px(6.)).child(
            Label::new(day.format("%A, %b %d, %Y").to_string())
                .text_xs()
                .font_bold()
                .text_color(tokens.fg_muted),
        );
        for item in occs {
            card_ix += 1;
            let (going, maybe, declined) = rsvp_counts(&item.event);
            let uid1 = item.event.uid.clone();
            let uid2 = item.event.uid.clone();
            let uid3 = item.event.uid.clone();
            let del_id = item.event.id.clone();
            let e1 = cx.entity().clone();
            let e2 = cx.entity().clone();
            let e3 = cx.entity().clone();
            let ed = cx.entity().clone();

            day_col = day_col.child(
                div()
                    .id(("cal-ev", card_ix))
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
                            .gap(px(10.))
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(3.))
                                    .h(px(32.))
                                    .rounded_full()
                                    .bg(tokens.action)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(Label::new(item.event.summary.clone()).text_sm().font_bold())
                                    .child(
                                        Label::new(format!(
                                            "{}Going: {going} · Maybe: {maybe} · Declined: {declined}",
                                            item.event
                                                .location
                                                .as_deref()
                                                .map(|l| format!("{l} · "))
                                                .unwrap_or_default()
                                        ))
                                        .text_xs()
                                        .text_color(tokens.fg_soft),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(4.))
                            .child(
                                Button::new(("rsvp-yes", card_ix))
                                    .secondary()
                                    .with_size(Size::XSmall)
                                    .label("Going")
                                    .on_click(move |_, _, cx| {
                                        let u = uid1.clone();
                                        e1.update(cx, |v, cx| {
                                            v.send_rsvp(u, WaddleEventParticipation::Accepted, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("rsvp-maybe", card_ix))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("Maybe")
                                    .on_click(move |_, _, cx| {
                                        let u = uid2.clone();
                                        e2.update(cx, |v, cx| {
                                            v.send_rsvp(u, WaddleEventParticipation::Tentative, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("rsvp-no", card_ix))
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .label("Decline")
                                    .on_click(move |_, _, cx| {
                                        let u = uid3.clone();
                                        e3.update(cx, |v, cx| {
                                            v.send_rsvp(u, WaddleEventParticipation::Declined, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("ev-del", card_ix))
                                    .danger()
                                    .with_size(Size::XSmall)
                                    .label("Delete")
                                    .on_click(move |_, _, cx| {
                                        let i = del_id.clone();
                                        ed.update(cx, |v, cx| v.delete_event(i, cx));
                                    }),
                            ),
                    ),
            );
        }
        col = col.child(day_col);
    }
    col.into_any_element()
}

fn render_month_summary(
    by_day: &BTreeMap<NaiveDate, Vec<crate::core::session::community::AgendaOccurrence>>,
    cx: &gpui_kit::App,
) -> gpui_kit::AnyElement {
    let tokens = polar_tokens(cx);
    let today = Local::now().date_naive();
    let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let mut grid = div().flex().flex_wrap().gap(px(6.));
    for offset in 0..31u32 {
        let Some(day) = first.checked_add_days(chrono::Days::new(u64::from(offset))) else {
            break;
        };
        if day.month() != today.month() {
            break;
        }
        let count = by_day.get(&day).map_or(0, Vec::len);
        grid = grid.child(
            div()
                .w(px(90.))
                .p(px(8.))
                .rounded(px(6.))
                .bg(if count > 0 {
                    tokens.action_subtle
                } else {
                    tokens.surface
                })
                .border_1()
                .border_color(tokens.border_soft)
                .child(
                    Label::new(format!(
                        "{} {}",
                        day.day(),
                        if count > 0 {
                            format!("({count})")
                        } else {
                            String::new()
                        }
                    ))
                    .text_xs(),
                ),
        );
    }
    grid.into_any_element()
}
