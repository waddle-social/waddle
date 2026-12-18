//! xCal calendar events — wasm bridge surface.
//!
//! Wraps the typed `waddle_xmpp_core::xcal` model behind JS-friendly
//! shapes. Items are full `<vcalendar><vevent/></vcalendar>` payloads
//! per the XSF ProtoXEP "Calendaring Extensions to Publish-Subscribe";
//! recurrence flows through an `<rrule>` element with FREQ/INTERVAL/
//! BYDAY/BYMONTHDAY/COUNT|UNTIL.

use chrono::{DateTime, NaiveDate, Utc};
use minidom::Element;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use waddle_xmpp_client::pubsub::{
    build_pubsub_items_iq, build_pubsub_publish_iq, build_pubsub_retract_iq,
    parse_pubsub_items_result,
};
use waddle_xmpp_core::xcal::{
    build_vcalendar_with_event, build_vcalendar_with_item, parse_vcalendar_item, Attendee,
    CalendarDateValue, CalendarItem, Freq, PartStat, Rrule, RruleEnd, VEvent, Weekday, NS_XCAL,
    PUBSUB_NODE_EVENTS,
};
use waddle_xmpp_core::xmpp_uri::xmpp_uri;
use wasm_bindgen::prelude::{wasm_bindgen, JsValue};

use super::{js_error, send_iq_command, service_bare_jid, to_js_value, WaddleClient};

// ── JS-facing shapes ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JsRrule {
    /// FREQ value: "DAILY"|"WEEKLY"|"MONTHLY"|"YEARLY".
    pub freq: String,
    pub interval: Option<u32>,
    /// Weekday two-letter codes ("SU"|"MO"|...|"SA").
    #[serde(default)]
    pub by_day: Vec<String>,
    /// Days of month, 1..=31.
    #[serde(default)]
    pub by_month_day: Vec<i32>,
    pub count: Option<u32>,
    /// RFC3339 string.
    pub until: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JsVEvent {
    pub id: String,
    pub uid: String,
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub workspace_room: Option<String>,
    /// Whether the event has, or asks for, a room of its own
    /// (`<dedicated-room xmlns='urn:waddle:meeting:0'/>` on the master).
    /// The server names the room and writes it to `workspace_room`.
    #[serde(default)]
    pub dedicated_room: bool,
    pub dtstamp: Option<String>,
    pub dtstart: Option<JsCalendarDateValue>,
    pub dtend: Option<JsCalendarDateValue>,
    pub rrule: Option<JsRrule>,
    /// ATTENDEE list — empty for events with no RSVPs yet. The chat
    /// folds sibling `-rsvp-*` items into this list before render.
    #[serde(default)]
    pub attendees: Vec<JsAttendee>,
    /// Typed RECURRENCE-ID — set on override VEVENTs (one occurrence
    /// of a recurring master). `None` on the master event itself.
    pub recurrence_id: Option<JsCalendarDateValue>,
    /// Typed EXDATE values — per-instance cancellations on the
    /// master event.
    #[serde(default)]
    pub exdates: Vec<JsCalendarDateValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JsAttendee {
    pub uri: String,
    /// PartStat: "ACCEPTED"|"DECLINED"|"TENTATIVE"|"NEEDS-ACTION".
    pub partstat: String,
    pub role: Option<String>,
    pub rsvp: Option<bool>,
}

impl JsAttendee {
    /// The attendee this names, when its participation status is one
    /// RFC 5545 defines.
    fn into_attendee(self) -> Result<Attendee, &'static str> {
        let partstat =
            PartStat::from_str_value(&self.partstat).ok_or("invalid attendee partstat")?;
        let mut attendee = Attendee::new(self.uri, partstat);
        if let Some(role) = self.role {
            attendee = attendee.with_role(role);
        }
        if let Some(rsvp) = self.rsvp {
            attendee = attendee.with_rsvp(rsvp);
        }
        Ok(attendee)
    }
}

impl From<&Attendee> for JsAttendee {
    fn from(a: &Attendee) -> Self {
        Self {
            uri: a.uri.clone(),
            partstat: a.partstat.as_str().to_string(),
            role: a.role.clone(),
            rsvp: a.rsvp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid test date")
    }

    fn service() -> jid::BareJid {
        "community.waddle.test".parse().expect("valid service jid")
    }

    #[test]
    fn events_items_iq_pins_the_xep0060_wire_shape() {
        let iq = build_events_items_iq(&service(), Some(200));
        assert_eq!(iq.attr("type"), Some("get"));
        assert_eq!(iq.attr("to"), Some("community.waddle.test"));
        assert!(iq.attr("id").expect("iq id").starts_with("xcal-items-"));
        let items = iq
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
            .expect("items element");
        assert_eq!(items.attr("node"), Some(PUBSUB_NODE_EVENTS));
        assert_eq!(items.attr("max_items"), Some("200"));
    }

    #[test]
    fn event_publish_iq_pins_the_vcalendar_publish_shape() {
        let event = VEvent::new("evt-1", "Standup");
        let iq = build_event_publish_iq(&service(), "evt-1", &event);
        assert_eq!(iq.attr("type"), Some("set"));
        assert_eq!(iq.attr("to"), Some("community.waddle.test"));
        assert!(iq.attr("id").expect("iq id").starts_with("xcal-publish-"));
        let publish = iq
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("publish", NS_PUBSUB))
            .expect("publish element");
        assert_eq!(publish.attr("node"), Some(PUBSUB_NODE_EVENTS));
        let item = publish.get_child("item", NS_PUBSUB).expect("item element");
        assert_eq!(item.attr("id"), Some("evt-1"));
        assert!(item.get_child("vcalendar", NS_XCAL).is_some());
    }

    #[test]
    fn rsvp_publish_iq_pins_the_sibling_item_id_and_attendee_shape() {
        let iq = build_rsvp_publish_iq(
            &service(),
            "evt-1",
            "issue#42",
            &"issue#42@waddle.test".parse().expect("bare jid"),
            PartStat::Accepted,
        );
        assert_eq!(iq.attr("type"), Some("set"));
        assert!(iq.attr("id").expect("iq id").starts_with("xcal-rsvp-"));
        let item = iq
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("publish", NS_PUBSUB))
            .and_then(|publish| publish.get_child("item", NS_PUBSUB))
            .expect("item element");
        assert_eq!(item.attr("id"), Some("evt-1-rsvp-issue#42"));
        let item = parse_vcalendar_item(
            "evt-1-rsvp-issue#42",
            item.get_child("vcalendar", NS_XCAL)
                .expect("vcalendar element"),
        )
        .expect("calendar item");
        let uri = &item.master.attendees[0].uri;
        assert_eq!(uri, "xmpp:issue%2342@waddle.test");
        assert_eq!(
            waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri(uri),
            "issue#42@waddle.test".parse().ok()
        );
    }

    #[test]
    fn client_xcal_js_calendar_date_round_trips_date_and_date_time() {
        let date = CalendarDateValue::try_from(JsCalendarDateValue::Date {
            date: "2026-06-05".to_string(),
        })
        .expect("date converts");
        assert_eq!(date, CalendarDateValue::Date(day(2026, 6, 5)));

        let date_time = CalendarDateValue::try_from(JsCalendarDateValue::DateTime {
            ms: 1_781_030_400_000.0,
        })
        .expect("date-time converts");
        assert_eq!(
            JsCalendarDateValue::from(&date_time),
            JsCalendarDateValue::DateTime {
                ms: 1_781_030_400_000.0
            }
        );
    }

    #[test]
    fn client_xcal_vevent_from_vevent_emits_typed_all_day_shapes() {
        let event = VEvent::new("evt-all-day", "Festival")
            .with_dtstart_date(day(2026, 6, 5))
            .with_dtend_date(day(2026, 6, 8))
            .with_exdate_dates([day(2026, 6, 6)]);

        let js = JsVEvent::from_vevent("item-1", event);

        assert_eq!(
            js.dtstart,
            Some(JsCalendarDateValue::Date {
                date: "2026-06-05".to_string()
            })
        );
        assert_eq!(
            js.dtend,
            Some(JsCalendarDateValue::Date {
                date: "2026-06-08".to_string()
            })
        );
        assert_eq!(
            js.exdates,
            vec![JsCalendarDateValue::Date {
                date: "2026-06-06".to_string()
            }]
        );
    }

    fn input(summary: &str) -> JsVEventInput {
        JsVEventInput {
            summary: summary.to_string(),
            description: None,
            location: None,
            organizer: None,
            workspace_room: None,
            dedicated_room: false,
            dtstart: None,
            dtend: None,
            rrule: None,
            attendees: Vec::new(),
        }
    }

    /// The marker and the invited people an input carries reach the wire,
    /// and come back from it.
    #[test]
    fn client_xcal_dedicated_room_and_attendees_round_trip() {
        let invited = JsAttendee {
            uri: "xmpp:carol@waddle.test".to_string(),
            partstat: "NEEDS-ACTION".to_string(),
            role: Some("REQ-PARTICIPANT".to_string()),
            rsvp: Some(true),
        };
        let asked = JsVEventInput {
            dedicated_room: true,
            attendees: vec![invited],
            ..input("Planning")
        };
        let Ok(event) = vevent_from_input("evt-1", asked) else {
            panic!("a valid input converts");
        };
        assert!(event.dedicated_room);
        assert_eq!(event.workspace_room, None);

        let iq = build_event_publish_iq(&service(), "evt-1", &event);
        let vcalendar = iq
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("publish", NS_PUBSUB))
            .and_then(|publish| publish.get_child("item", NS_PUBSUB))
            .and_then(|item| item.get_child("vcalendar", NS_XCAL))
            .expect("vcalendar element");
        let vevent = vcalendar.get_child("vevent", NS_XCAL).expect("vevent");
        assert!(vevent.has_child(
            waddle_xmpp_core::meeting::DEDICATED_ROOM,
            waddle_xmpp_core::meeting::NS_MEETING
        ));

        let read = parse_vcalendar_item("evt-1", vcalendar).expect("calendar item");
        let js = JsVEvent::from_vevent("evt-1", read.master);
        assert!(js.dedicated_room);
        let [attendee] = js.attendees.as_slice() else {
            panic!("one attendee: {:?}", js.attendees);
        };
        assert_eq!(attendee.uri, "xmpp:carol@waddle.test");
        assert_eq!(attendee.partstat, "NEEDS-ACTION");
        assert_eq!(attendee.role.as_deref(), Some("REQ-PARTICIPANT"));
        assert_eq!(attendee.rsvp, Some(true));
    }

    /// An input that does not ask for a room sends no marker.
    #[test]
    fn client_xcal_plain_event_has_no_marker() {
        let Ok(event) = vevent_from_input("evt-2", input("Standup")) else {
            panic!("a valid input converts");
        };
        assert!(!event.dedicated_room);
        assert!(event.attendees.is_empty());
        assert!(!JsVEvent::from_vevent("evt-2", event).dedicated_room);
    }

    #[test]
    fn client_xcal_rejects_an_attendee_with_an_unknown_partstat() {
        let attendee = JsAttendee {
            uri: "xmpp:carol@waddle.test".to_string(),
            partstat: "MAYBE".to_string(),
            role: None,
            rsvp: None,
        };
        assert!(attendee.into_attendee().is_err());
    }

    #[test]
    fn client_xcal_rejects_mixed_date_and_date_time_values() {
        let event = VEvent::new("evt-mixed", "Mixed")
            .with_dtstart_date(day(2026, 6, 5))
            .with_dtend(DateTime::<Utc>::from_timestamp_millis(1_781_030_400_000).unwrap());

        assert!(calendar_date_type_mismatch(&event));
    }

    #[test]
    fn client_xcal_rejects_mixed_master_exdate_values() {
        let master = VEvent::new("evt-mixed-exdate", "Mixed EXDATE")
            .with_dtstart(DateTime::<Utc>::from_timestamp_millis(1_781_030_400_000).unwrap())
            .add_exdate_date(day(2026, 6, 12));
        let item = CalendarItem::new(master);

        assert!(validate_calendar_item_data(&item).is_err());
    }

    #[test]
    fn client_xcal_rejects_override_recurrence_id_type_mismatch() {
        let master = VEvent::new("evt-override", "Override")
            .with_dtstart(DateTime::<Utc>::from_timestamp_millis(1_781_030_400_000).unwrap());
        let override_event = VEvent::new("evt-override", "All-day override")
            .with_recurrence_id_date(day(2026, 6, 5));
        let item = CalendarItem::new(master).add_override(override_event);

        assert!(validate_calendar_item_data(&item).is_err());
    }

    #[test]
    fn client_xcal_rejects_non_positive_dtend_duration() {
        let event = VEvent::new("evt-order", "Order")
            .with_dtstart_date(day(2026, 6, 5))
            .with_dtend_date(day(2026, 6, 5));

        assert!(validate_calendar_event(&event).is_err());
    }

    #[test]
    fn client_xcal_rejects_all_day_rrule_until_date_time() {
        let until = DateTime::<Utc>::from_timestamp_millis(1_781_030_400_000).unwrap();
        let event = VEvent::new("evt-until", "Until")
            .with_dtstart_date(day(2026, 6, 5))
            .with_rrule(Rrule::new(Freq::Daily).with_until(until));

        assert!(validate_calendar_event(&event).is_err());
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JsVEventInput {
    pub summary: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub workspace_room: Option<String>,
    /// Ask for a room of the event's own. Sent on every publish of an event
    /// that has one; the server keeps the room either way.
    #[serde(default)]
    pub dedicated_room: bool,
    pub dtstart: Option<JsCalendarDateValue>,
    pub dtend: Option<JsCalendarDateValue>,
    pub rrule: Option<JsRrule>,
    /// The people invited: the master's ATTENDEE list, each an `xmpp:` URI.
    /// The server makes the local ones members of the event's own room.
    /// Replies (RSVPs) are separate items and do not belong here.
    #[serde(default)]
    pub attendees: Vec<JsAttendee>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum JsCalendarDateValue {
    Date { date: String },
    DateTime { ms: f64 },
}

/// Full CalendarItem write input — master VEVENT plus optional
/// per-instance overrides and EXDATE cancellations. Each override
/// MUST carry a `recurrence_id` so the server (and the chat
/// expander) can correlate it back to a specific occurrence of the
/// master series.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JsCalendarItemInput {
    pub master: JsVEventInput,
    #[serde(default)]
    pub overrides: Vec<JsOverrideInput>,
    /// Occurrence DTSTART values to skip on the master.
    #[serde(default)]
    pub exdates: Vec<JsCalendarDateValue>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JsOverrideInput {
    /// The occurrence this override replaces.
    pub recurrence_id: JsCalendarDateValue,
    /// All fields optional — overrides patch a subset of the master.
    pub summary: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub dtstart: Option<JsCalendarDateValue>,
    pub dtend: Option<JsCalendarDateValue>,
}

impl TryFrom<JsCalendarDateValue> for CalendarDateValue {
    type Error = JsValue;

    fn try_from(value: JsCalendarDateValue) -> Result<Self, Self::Error> {
        match value {
            JsCalendarDateValue::Date { date } => NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                .map(CalendarDateValue::Date)
                .map_err(|err| js_error(format!("invalid date: {err}"))),
            JsCalendarDateValue::DateTime { ms } => {
                if !ms.is_finite() {
                    return Err(js_error("invalid date-time: non-finite timestamp"));
                }
                let millis = ms.round();
                if (millis - ms).abs() > f64::EPSILON {
                    return Err(js_error(
                        "invalid date-time: timestamp must be milliseconds",
                    ));
                }
                DateTime::<Utc>::from_timestamp_millis(millis as i64)
                    .map(CalendarDateValue::DateTime)
                    .ok_or_else(|| js_error("invalid date-time: timestamp out of range"))
            }
        }
    }
}

impl From<&CalendarDateValue> for JsCalendarDateValue {
    fn from(value: &CalendarDateValue) -> Self {
        match value {
            CalendarDateValue::Date(date) => Self::Date {
                date: date.format("%Y-%m-%d").to_string(),
            },
            CalendarDateValue::DateTime(date_time) => Self::DateTime {
                ms: date_time.timestamp_millis() as f64,
            },
        }
    }
}

impl From<&Rrule> for JsRrule {
    fn from(rrule: &Rrule) -> Self {
        let (count, until) = match rrule.end {
            Some(RruleEnd::Count(n)) => (Some(n), None),
            Some(RruleEnd::Until(ts)) => (None, Some(ts.to_rfc3339())),
            None => (None, None),
        };
        Self {
            freq: rrule.freq.as_str().to_string(),
            interval: rrule.interval,
            by_day: rrule
                .by_day
                .iter()
                .map(|w| w.as_str().to_string())
                .collect(),
            by_month_day: rrule.by_month_day.clone(),
            count,
            until,
        }
    }
}

impl JsRrule {
    fn into_rrule(self) -> Result<Rrule, JsValue> {
        let freq = Freq::from_str_value(&self.freq)
            .ok_or_else(|| js_error(format!("invalid FREQ: {}", self.freq)))?;
        let mut rule = Rrule::new(freq);
        if let Some(interval) = self.interval {
            rule = rule.with_interval(interval);
        }
        if !self.by_day.is_empty() {
            let weekdays = self
                .by_day
                .iter()
                .map(|s| {
                    Weekday::from_str_value(s)
                        .ok_or_else(|| js_error(format!("invalid weekday: {s}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            rule = rule.with_by_day(weekdays);
        }
        if !self.by_month_day.is_empty() {
            rule = rule.with_by_month_day(self.by_month_day);
        }
        match (self.count, self.until) {
            (Some(_), Some(_)) => {
                return Err(js_error("COUNT and UNTIL are mutually exclusive"));
            }
            (Some(count), None) => rule = rule.with_count(count),
            (None, Some(until)) => {
                let parsed: DateTime<Utc> = until
                    .parse()
                    .map_err(|err| js_error(format!("invalid UNTIL: {err}")))?;
                rule = rule.with_until(parsed);
            }
            (None, None) => {}
        }
        Ok(rule)
    }
}

impl JsVEvent {
    fn from_vevent(item_id: &str, event: VEvent) -> Self {
        Self {
            id: item_id.to_string(),
            uid: event.uid,
            summary: event.summary,
            description: event.description,
            location: event.location,
            organizer: event.organizer,
            workspace_room: event.workspace_room.map(|room| room.to_string()),
            dedicated_room: event.dedicated_room,
            dtstamp: event.dtstamp.map(|ts| ts.to_rfc3339()),
            dtstart: event.dtstart.as_ref().map(JsCalendarDateValue::from),
            dtend: event.dtend.as_ref().map(JsCalendarDateValue::from),
            rrule: event.rrule.as_ref().map(JsRrule::from),
            attendees: event.attendees.iter().map(JsAttendee::from).collect(),
            recurrence_id: event.recurrence_id.as_ref().map(JsCalendarDateValue::from),
            exdates: event
                .exdates
                .iter()
                .map(JsCalendarDateValue::from)
                .collect(),
        }
    }
}

// ── IQ builders / parsers ───────────────────────────────────────────

fn build_events_items_iq(community_service: &jid::BareJid, max_items: Option<u32>) -> Element {
    let id = format!("xcal-items-{}", Uuid::new_v4());
    build_pubsub_items_iq(&id, Some(community_service), PUBSUB_NODE_EVENTS, max_items)
}

/// Build an RSVP item payload for a master event: a VEVENT carrying
/// only the master UID and a single `<attendee/>` with the chosen
/// PartStat. Item id uses the canonical `<master-uid>-rsvp-<localpart>`
/// shape so the chat can fold sibling RSVP items back into the master.
fn build_rsvp_publish_iq(
    community_service: &jid::BareJid,
    master_uid: &str,
    self_localpart: &str,
    self_jid: &jid::BareJid,
    partstat: PartStat,
) -> Element {
    let id = format!("xcal-rsvp-{}", Uuid::new_v4());
    let item_id = format!("{master_uid}-rsvp-{self_localpart}");
    let rsvp_event = VEvent {
        uid: master_uid.to_string(),
        dtstamp: Some(Utc::now()),
        dtstart: None,
        dtend: None,
        summary: String::new(),
        description: None,
        location: None,
        organizer: None,
        workspace_room: None,
        dedicated_room: false,
        rrule: None,
        attendees: vec![Attendee::new(xmpp_uri(self_jid), partstat)],
        recurrence_id: None,
        exdates: Vec::new(),
    };
    build_pubsub_publish_iq(
        &id,
        Some(community_service),
        PUBSUB_NODE_EVENTS,
        Some(item_id.as_str()),
        build_vcalendar_with_event(&rsvp_event),
        None,
    )
}

/// Build a publish IQ for a CalendarItem (master + overrides) at
/// the given item id. Used by `xcal_publish_item` to atomically
/// write a master event plus its per-instance overrides + EXDATEs.
fn build_item_publish_iq(
    community_service: &jid::BareJid,
    item_id: &str,
    item: &CalendarItem,
) -> Element {
    let id = format!("xcal-publish-{}", Uuid::new_v4());
    build_pubsub_publish_iq(
        &id,
        Some(community_service),
        PUBSUB_NODE_EVENTS,
        Some(item_id),
        build_vcalendar_with_item(item),
        None,
    )
}

fn vevent_from_input(uid: &str, input: JsVEventInput) -> Result<VEvent, JsValue> {
    let mut event = VEvent::new(uid, input.summary).with_dtstamp(Utc::now());
    if let Some(dtstart) = input.dtstart {
        event = event.with_dtstart_value(dtstart.try_into()?);
    }
    if let Some(dtend) = input.dtend {
        event = event.with_dtend_value(dtend.try_into()?);
    }
    if let Some(description) = input.description {
        event = event.with_description(description);
    }
    if let Some(location) = input.location {
        event = event.with_location(location);
    }
    if let Some(organizer) = input.organizer {
        event = event.with_organizer(organizer);
    }
    event.workspace_room = input
        .workspace_room
        .map(|room| room.parse())
        .transpose()
        .map_err(|_| js_error("invalid workspace room JID"))?;
    event.dedicated_room = input.dedicated_room;
    if let Some(rrule) = input.rrule {
        event = event.with_rrule(rrule.into_rrule()?);
    }
    for attendee in input.attendees {
        event = event.add_attendee(attendee.into_attendee().map_err(js_error)?);
    }
    validate_calendar_date_types(&event)?;
    Ok(event)
}

fn override_from_input(uid: &str, input: JsOverrideInput) -> Result<VEvent, JsValue> {
    let recurrence_id: CalendarDateValue = input.recurrence_id.try_into()?;
    let mut event = VEvent::new(uid, input.summary.unwrap_or_default())
        .with_dtstamp(Utc::now())
        .with_recurrence_id_value(recurrence_id);
    if let Some(dtstart) = input.dtstart {
        event = event.with_dtstart_value(dtstart.try_into()?);
    }
    if let Some(dtend) = input.dtend {
        event = event.with_dtend_value(dtend.try_into()?);
    }
    if let Some(description) = input.description {
        event = event.with_description(description);
    }
    if let Some(location) = input.location {
        event = event.with_location(location);
    }
    validate_calendar_date_types(&event)?;
    Ok(event)
}

fn validate_calendar_date_types(event: &VEvent) -> Result<(), JsValue> {
    validate_calendar_event(event).map_err(js_error)
}

fn validate_calendar_event(event: &VEvent) -> Result<(), &'static str> {
    if calendar_date_type_mismatch(event) {
        return Err("DTSTART, DTEND, RECURRENCE-ID, and EXDATE must use the same date value type");
    }
    if calendar_date_order_invalid(event) {
        return Err("DTEND must be after DTSTART");
    }
    if all_day_until_invalid(event) {
        return Err("All-day recurring events must use COUNT until DATE UNTIL is supported");
    }
    Ok(())
}

fn calendar_date_type_mismatch(event: &VEvent) -> bool {
    let expected = event
        .dtstart
        .or(event.recurrence_id)
        .map(CalendarDateValue::kind);
    let Some(expected) = expected else {
        return false;
    };
    event.dtend.is_some_and(|value| value.kind() != expected)
        || event
            .recurrence_id
            .is_some_and(|value| value.kind() != expected)
        || event.exdates.iter().any(|value| value.kind() != expected)
}

fn calendar_date_order_invalid(event: &VEvent) -> bool {
    let Some(start) = event.dtstart.or(event.recurrence_id) else {
        return false;
    };
    event
        .dtend
        .is_some_and(|end| !calendar_date_after(end, start))
}

fn all_day_until_invalid(event: &VEvent) -> bool {
    matches!(event.dtstart, Some(CalendarDateValue::Date(_)))
        && matches!(
            event.rrule.as_ref().and_then(|rule| rule.end.clone()),
            Some(RruleEnd::Until(_))
        )
}

fn calendar_date_after(end: CalendarDateValue, start: CalendarDateValue) -> bool {
    match (end, start) {
        (CalendarDateValue::Date(end), CalendarDateValue::Date(start)) => end > start,
        (CalendarDateValue::DateTime(end), CalendarDateValue::DateTime(start)) => end > start,
        _ => false,
    }
}

fn validate_calendar_item(item: &CalendarItem) -> Result<(), JsValue> {
    validate_calendar_item_data(item).map_err(js_error)
}

fn validate_calendar_item_data(item: &CalendarItem) -> Result<(), &'static str> {
    validate_calendar_event(&item.master)?;
    let master_kind = item.master.dtstart.map(CalendarDateValue::kind);
    for override_event in &item.overrides {
        validate_calendar_event(override_event)?;
        if master_kind.is_some_and(|kind| {
            override_event
                .recurrence_id
                .is_some_and(|value| value.kind() != kind)
        }) {
            return Err(
                "Override RECURRENCE-ID must use the same date value type as the master DTSTART",
            );
        }
    }
    Ok(())
}

fn build_event_publish_iq(
    community_service: &jid::BareJid,
    item_id: &str,
    event: &VEvent,
) -> Element {
    let id = format!("xcal-publish-{}", Uuid::new_v4());
    build_pubsub_publish_iq(
        &id,
        Some(community_service),
        PUBSUB_NODE_EVENTS,
        Some(item_id),
        build_vcalendar_with_event(event),
        None,
    )
}

fn parse_events_items_result(iq: &Element) -> Vec<JsVEvent> {
    let mut flattened = Vec::new();
    for item in parse_pubsub_items_result(iq) {
        let item_id = item.id.as_str();
        let Some(vcal) = item.payload("vcalendar", NS_XCAL) else {
            continue;
        };
        let Some(parsed) = parse_vcalendar_item(item_id, vcal) else {
            continue;
        };
        // Master comes back under the item id; each override gets a
        // synthetic id `<item-id>::override::<typed-recurrence-id>`
        // so the chat can address them individually without losing
        // the master/override correlation (preserved via `uid`).
        flattened.push(JsVEvent::from_vevent(item_id, parsed.master));
        for ov in parsed.overrides {
            let synthetic = ov
                .recurrence_id
                .map(|value| format!("{item_id}::override::{}", calendar_date_key(value)))
                .unwrap_or_else(|| item_id.to_string());
            flattened.push(JsVEvent::from_vevent(&synthetic, ov));
        }
    }
    flattened
}

fn calendar_date_key(value: CalendarDateValue) -> String {
    match value {
        CalendarDateValue::Date(date) => format!("date:{}", date.format("%Y-%m-%d")),
        CalendarDateValue::DateTime(ts) => format!("date-time:{}", ts.to_rfc3339()),
    }
}

// ── Wasm methods ────────────────────────────────────────────────────

#[wasm_bindgen]
impl WaddleClient {
    /// Fetch the latest calendar events from the community events
    /// node. Returns ALL items including past events; chat-side
    /// composables filter by DTSTART for upcoming-only views.
    pub fn xcal_items(&self, community_jid: String, max_items: Option<u32>) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let service = service_bare_jid(&community_jid)?;
            let iq = build_events_items_iq(&service, max_items);
            let result = send_iq_command(inner, iq).await?;
            let events = parse_events_items_result(&result);
            to_js_value(&events)
        })
    }

    /// Publish a new calendar event, optionally with an RRULE for
    /// recurrence. SUMMARY is required (per RFC 5545); DTSTART is
    /// required for the event to be useful on a timeline.
    ///
    /// Resolves with the event as it was sent, not as the server stored
    /// it. The server writes the organiser and, for an event that asks for
    /// a dedicated room, the room: after such a publish `workspace_room`
    /// is only known from `xcal_items`.
    pub fn xcal_publish(&self, community_jid: String, input: JsValue) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let service = service_bare_jid(&community_jid)?;
            let input: JsVEventInput = serde_wasm_bindgen::from_value(input)
                .map_err(|err| js_error(format!("invalid event input: {err}")))?;
            let item_id = format!("evt-{}", Uuid::new_v4());
            let event = vevent_from_input(&item_id, input)?;
            let iq = build_event_publish_iq(&service, &item_id, &event);
            send_iq_command(inner, iq).await?;
            let js_event = JsVEvent::from_vevent(&item_id, event);
            to_js_value(&js_event)
        })
    }

    /// Publish (or replace) a full CalendarItem at the given item
    /// id — master event plus optional per-instance overrides and
    /// EXDATE cancellations. Use this for the read-modify-write
    /// flows ("edit this occurrence", "edit all occurrences",
    /// "cancel this occurrence") after fetching current state via
    /// `xcal_items`. Passing an existing item id overwrites that
    /// item atomically; passing a new id creates a new item.
    ///
    /// Resolves with the master as it was sent, not as the server stored
    /// it: when the publish newly asks for a dedicated room, the server
    /// replaces `workspace_room`, and the new one is only known from
    /// `xcal_items`.
    pub fn xcal_publish_item(
        &self,
        community_jid: String,
        item_id: String,
        input: JsValue,
    ) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let service = service_bare_jid(&community_jid)?;
            let input: JsCalendarItemInput = serde_wasm_bindgen::from_value(input)
                .map_err(|err| js_error(format!("invalid calendar item input: {err}")))?;
            if item_id.is_empty() {
                return Err(js_error("item_id must not be empty"));
            }
            let mut master = vevent_from_input(&item_id, input.master)?;
            for exdate in input.exdates {
                master = master.add_exdate_value(exdate.try_into()?);
            }
            let mut item = CalendarItem::new(master);
            for ov in input.overrides {
                item = item.add_override(override_from_input(&item_id, ov)?);
            }
            validate_calendar_item(&item)?;
            let iq = build_item_publish_iq(&service, &item_id, &item);
            send_iq_command(inner, iq).await?;
            let js_master = JsVEvent::from_vevent(&item_id, item.master);
            to_js_value(&js_master)
        })
    }

    /// Retract a calendar item from the events node. Used for
    /// "cancel entire series" — removes the master plus any
    /// overrides in one shot.
    pub fn xcal_retract(&self, community_jid: String, item_id: String) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            if item_id.is_empty() {
                return Err(js_error("item_id must not be empty"));
            }
            let service = service_bare_jid(&community_jid)?;
            let id = format!("xcal-retract-{}", Uuid::new_v4());
            let iq =
                build_pubsub_retract_iq(&id, Some(&service), PUBSUB_NODE_EVENTS, item_id.as_str());
            send_iq_command(inner, iq).await?;
            Ok(JsValue::TRUE)
        })
    }

    /// Publish (or update) this session's RSVP for a calendar event.
    /// `partstat` must be one of "ACCEPTED" | "DECLINED" | "TENTATIVE"
    /// | "NEEDS-ACTION". The chat groups sibling `-rsvp-*` items back
    /// into the master event on the next items fetch.
    pub fn xcal_rsvp(
        &self,
        community_jid: String,
        master_uid: String,
        self_localpart: String,
        self_jid: String,
        partstat: String,
    ) -> js_sys::Promise {
        let inner = self.inner.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let partstat = PartStat::from_str_value(&partstat)
                .ok_or_else(|| js_error(format!("invalid partstat: {partstat}")))?;
            if master_uid.is_empty() {
                return Err(js_error("master_uid must not be empty"));
            }
            if self_localpart.is_empty() {
                return Err(js_error("self_localpart must not be empty"));
            }
            let self_jid = self_jid
                .parse::<jid::BareJid>()
                .ok()
                .filter(|jid| jid.node().is_some())
                .ok_or_else(|| js_error("self_jid must be a bare JID"))?;
            let service = service_bare_jid(&community_jid)?;
            let iq =
                build_rsvp_publish_iq(&service, &master_uid, &self_localpart, &self_jid, partstat);
            send_iq_command(inner, iq).await?;
            to_js_value(&JsAttendee {
                uri: xmpp_uri(&self_jid),
                partstat: partstat.as_str().to_string(),
                role: None,
                rsvp: None,
            })
        })
    }
}
