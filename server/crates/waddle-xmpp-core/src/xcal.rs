//! iCalendar in XML (xCal) for community events.
//!
//! Implements the wire shape required by the XSF ProtoXEP
//! "Calendaring Extensions to Publish-Subscribe" (currently inbox/
//! calendaring.xml, no assigned XEP number). The ProtoXEP wraps
//! iCalendar (RFC 5545) calendar objects in XML using the xCal
//! namespace `urn:ietf:params:xml:ns:xcal`. We model the subset
//! needed for community-event use cases: `<vevent/>` with
//! `<uid/>`, `<dtstamp/>`, `<dtstart/>`, optional `<dtend/>` (or
//! `<duration/>`), `<summary/>`, `<description/>`, `<location/>`,
//! `<organizer/>`, and `<rrule/>` for recurrence.
//!
//! ## Wire example
//!
//! Weekly community game night, repeating every Friday at 19:00
//! UTC, ten times:
//!
//! ```xml
//! <item id='evt-1'>
//!   <vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
//!     <vevent>
//!       <uid>evt-1</uid>
//!       <dtstamp>2026-06-01T12:00:00Z</dtstamp>
//!       <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
//!       <dtend><date-time>2026-06-05T22:00:00Z</date-time></dtend>
//!       <summary>Game Night</summary>
//!       <description>Weekly gaming session</description>
//!       <location>Voice #gaming</location>
//!       <organizer>xmpp:alice@example.com</organizer>
//!       <rrule>
//!         <freq>WEEKLY</freq>
//!         <interval>1</interval>
//!         <byday><weekday>FR</weekday></byday>
//!         <count>10</count>
//!       </rrule>
//!     </vevent>
//!   </vcalendar>
//! </item>
//! ```
//!
//! ## Out of scope (today)
//!
//! VTODO, VJOURNAL, VALARM, VTIMEZONE, EXRULE. ATTENDEE (RSVP),
//! RECURRENCE-ID overrides and EXDATE are modelled; the chat
//! aggregates per-user RSVP items into the master event and expands
//! recurring instances client-side.

use crate::event_planning::NODE_EVENT_PLANNING;
use crate::meeting::{dedicated_room_marker, DEDICATED_ROOM, NS_MEETING};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use jid::BareJid;
use minidom::Element;

/// xCal namespace (RFC 5545 in XML serialisation — xCal-Basic
/// `draft-royer-calsch-xcal`).
pub const NS_XCAL: &str = "urn:ietf:params:xml:ns:xcal";

/// Conventional node name for the community-wide events calendar
/// hosted on the community service. The ProtoXEP doesn't mandate a
/// fixed node name (calendar nodes carry `pubsub#type` config), so
/// we pin one for Waddle's deployment topology.
pub const PUBSUB_NODE_EVENTS: &str = "urn:xmpp:calendar:0";

/// Split the id of a reply item, `<uid>-rsvp-<localpart>`, into the uid of
/// the event it answers and the localpart of the attendee who wrote it.
/// `None` for any other id: an event's.
#[must_use]
pub fn parse_rsvp_item_id(item_id: &str) -> Option<(&str, &str)> {
    let (master_uid, localpart) = item_id.rsplit_once("-rsvp-")?;
    if localpart.is_empty() {
        return None;
    }
    Some((master_uid, localpart))
}

/// Whether `item_id` has the shape of a reply item's id,
/// `<uid>-rsvp-<localpart>`. Such an item is never an event.
#[must_use]
pub fn is_rsvp_item_id(item_id: &str) -> bool {
    parse_rsvp_item_id(item_id).is_some()
}

/// `pubsub#type` form value the calendar node MUST advertise per
/// the ProtoXEP §"Creating Calendars".
pub const PUBSUB_TYPE_XCAL: &str = "urn:ietf:params:xml:ns:xcal";

// ── RRULE (RFC 5545 §3.3.10) ────────────────────────────────────────

/// Recurrence frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Freq {
    /// Repeat every configured number of days.
    Daily,
    /// Repeat every configured number of weeks.
    Weekly,
    /// Repeat every configured number of months.
    Monthly,
    /// Repeat every configured number of years.
    Yearly,
}

impl Freq {
    /// Borrow the stored text or canonical protocol token without allocating.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "DAILY",
            Self::Weekly => "WEEKLY",
            Self::Monthly => "MONTHLY",
            Self::Yearly => "YEARLY",
        }
    }

    /// Parse a supported calendar token, returning `None` for unknown values.
    #[must_use]
    pub fn from_str_value(s: &str) -> Option<Self> {
        match s {
            "DAILY" => Some(Self::Daily),
            "WEEKLY" => Some(Self::Weekly),
            "MONTHLY" => Some(Self::Monthly),
            "YEARLY" => Some(Self::Yearly),
            _ => None,
        }
    }
}

/// ISO weekday abbreviations used in RFC 5545 BYDAY (SU, MO, TU,
/// WE, TH, FR, SA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Weekday {
    /// Sunday in a calendar recurrence rule.
    Sunday,
    /// Monday in a calendar recurrence rule.
    Monday,
    /// Tuesday in a calendar recurrence rule.
    Tuesday,
    /// Wednesday in a calendar recurrence rule.
    Wednesday,
    /// Thursday in a calendar recurrence rule.
    Thursday,
    /// Friday in a calendar recurrence rule.
    Friday,
    /// Saturday in a calendar recurrence rule.
    Saturday,
}

impl Weekday {
    /// Borrow the stored text or canonical protocol token without allocating.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sunday => "SU",
            Self::Monday => "MO",
            Self::Tuesday => "TU",
            Self::Wednesday => "WE",
            Self::Thursday => "TH",
            Self::Friday => "FR",
            Self::Saturday => "SA",
        }
    }

    /// Parse a supported calendar token, returning `None` for unknown values.
    #[must_use]
    pub fn from_str_value(s: &str) -> Option<Self> {
        match s {
            "SU" => Some(Self::Sunday),
            "MO" => Some(Self::Monday),
            "TU" => Some(Self::Tuesday),
            "WE" => Some(Self::Wednesday),
            "TH" => Some(Self::Thursday),
            "FR" => Some(Self::Friday),
            "SA" => Some(Self::Saturday),
            _ => None,
        }
    }
}

/// Either-or terminator for a recurrence series (RFC 5545 §3.3.10).
/// COUNT and UNTIL are mutually exclusive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RruleEnd {
    /// Stop after the specified number of occurrences.
    Count(u32),
    /// Stop at the specified UTC instant.
    Until(DateTime<Utc>),
}

/// DTSTART / DTEND / RECURRENCE-ID / EXDATE value. RFC 5545 allows
/// VEVENTs to use either DATE-TIME values or date-only all-day values;
/// xCal represents those as explicit `<date-time/>` or `<date/>`
/// children inside the property element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CalendarDateValue {
    /// A calendar date without a time or time zone.
    Date(NaiveDate),
    /// An instant represented as a UTC date and time.
    DateTime(DateTime<Utc>),
}

impl CalendarDateValue {
    /// Return the category used to dispatch or serialize this value.
    #[must_use]
    pub fn kind(self) -> CalendarDateValueKind {
        match self {
            Self::Date(_) => CalendarDateValueKind::Date,
            Self::DateTime(_) => CalendarDateValueKind::DateTime,
        }
    }

    /// Return the UTC instant when the value includes a time; dates alone return `None`.
    #[must_use]
    pub fn as_datetime(self) -> Option<DateTime<Utc>> {
        match self {
            Self::DateTime(value) => Some(value),
            Self::Date(_) => None,
        }
    }
}

impl From<DateTime<Utc>> for CalendarDateValue {
    fn from(value: DateTime<Utc>) -> Self {
        Self::DateTime(value)
    }
}

impl From<NaiveDate> for CalendarDateValue {
    fn from(value: NaiveDate) -> Self {
        Self::Date(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Whether a calendar property carries a date or an instant.
pub enum CalendarDateValueKind {
    /// A calendar date without a time or time zone.
    Date,
    /// An instant represented as a UTC date and time.
    DateTime,
}

/// Recurrence rule subset suitable for community events. RFC 5545
/// defines many more parameters (BYMONTHDAY, BYHOUR, BYSETPOS,
/// WKST, ...); we model the ones with concrete UI affordances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rrule {
    /// Base recurrence frequency.
    pub freq: Freq,
    /// Interval between occurrences. Defaults to 1 per RFC 5545
    /// when omitted on the wire.
    pub interval: Option<u32>,
    /// Days of the week the rule fires on. Empty ⇒ inherited from
    /// DTSTART (single-day weekly, etc.) per RFC 5545.
    pub by_day: Vec<Weekday>,
    /// Days of the month the rule fires on (1–31).
    pub by_month_day: Vec<i32>,
    /// Series terminator (COUNT or UNTIL). Open-ended when absent.
    pub end: Option<RruleEnd>,
}

impl Rrule {
    /// Create a recurrence rule with interval one and no limiting date, count, or day filters.
    #[must_use]
    pub fn new(freq: Freq) -> Self {
        Self {
            freq,
            interval: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
            end: None,
        }
    }

    /// Set the interval and return the updated value.
    #[must_use]
    pub fn with_interval(mut self, interval: u32) -> Self {
        self.interval = Some(interval);
        self
    }

    /// Set the by day and return the updated value.
    #[must_use]
    pub fn with_by_day<I: IntoIterator<Item = Weekday>>(mut self, days: I) -> Self {
        self.by_day = days.into_iter().collect();
        self
    }

    /// Set the by month day and return the updated value.
    #[must_use]
    pub fn with_by_month_day<I: IntoIterator<Item = i32>>(mut self, days: I) -> Self {
        self.by_month_day = days.into_iter().collect();
        self
    }

    /// Set the count and return the updated value.
    #[must_use]
    pub fn with_count(mut self, count: u32) -> Self {
        self.end = Some(RruleEnd::Count(count));
        self
    }

    /// Set the until and return the updated value.
    #[must_use]
    pub fn with_until(mut self, until: DateTime<Utc>) -> Self {
        self.end = Some(RruleEnd::Until(until));
        self
    }
}

// ── ATTENDEE / PARTSTAT (RFC 5545 §3.2.12 + §3.8.4.1) ──────────────

/// Participation status of an attendee. RFC 5545 §3.2.12 defines a
/// small enum; we model the four states the chat UX exposes (Going /
/// Maybe / Not going + the initial "no answer yet" placeholder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PartStat {
    /// The attendee has not responded.
    NeedsAction,
    /// The attendee accepted the invitation.
    Accepted,
    /// The attendee declined the invitation.
    Declined,
    /// The attendee tentatively accepted the invitation.
    Tentative,
}

impl PartStat {
    /// Borrow the stored text or canonical protocol token without allocating.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsAction => "NEEDS-ACTION",
            Self::Accepted => "ACCEPTED",
            Self::Declined => "DECLINED",
            Self::Tentative => "TENTATIVE",
        }
    }

    /// Parse a supported calendar token, returning `None` for unknown values.
    #[must_use]
    pub fn from_str_value(s: &str) -> Option<Self> {
        match s {
            "NEEDS-ACTION" => Some(Self::NeedsAction),
            "ACCEPTED" => Some(Self::Accepted),
            "DECLINED" => Some(Self::Declined),
            "TENTATIVE" => Some(Self::Tentative),
            _ => None,
        }
    }
}

/// VEVENT ATTENDEE (RFC 5545 §3.8.4.1) — a single participant and
/// their RSVP status. URI is typically `xmpp:user@example.com`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attendee {
    /// URI identifying the referenced resource.
    pub uri: String,
    /// Attendee participation status.
    pub partstat: PartStat,
    /// Role assigned to this attendee or participant.
    pub role: Option<String>,
    /// Whether a response is requested from the attendee.
    pub rsvp: Option<bool>,
}

impl Attendee {
    /// Create an attendee with the supplied URI and participation status, without a role or RSVP flag.
    #[must_use]
    pub fn new(uri: impl Into<String>, partstat: PartStat) -> Self {
        Self {
            uri: uri.into(),
            partstat,
            role: None,
            rsvp: None,
        }
    }

    /// Set the role and return the updated value.
    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    /// Set the rsvp and return the updated value.
    #[must_use]
    pub fn with_rsvp(mut self, rsvp: bool) -> Self {
        self.rsvp = Some(rsvp);
        self
    }
}

// ── VEVENT ──────────────────────────────────────────────────────────

/// Calendar event modelled as the iCalendar VEVENT component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VEvent {
    /// RFC 5545 UID. We reuse the pubsub item id by convention.
    pub uid: String,
    /// RFC 5545 DTSTAMP — when the calendar item was created /
    /// last modified. Defaults to publish time at the call site.
    pub dtstamp: Option<DateTime<Utc>>,
    /// DTSTART (required for a usable event).
    pub dtstart: Option<CalendarDateValue>,
    /// DTEND — optional, mutually exclusive with DURATION (we model
    /// only DTEND for now).
    pub dtend: Option<CalendarDateValue>,
    /// SUMMARY — required for a displayable event.
    pub summary: String,
    /// Longer human-readable description.
    pub description: Option<String>,
    /// Human-readable event location.
    pub location: Option<String>,
    /// Organizer URI — typically `xmpp:user@example.com`.
    pub organizer: Option<String>,
    /// Public event planning workspace; private event metadata stays inside its room.
    pub workspace_room: Option<BareJid>,
    /// The event asks the service for a room of its own
    /// (`<dedicated-room xmlns='urn:waddle:meeting:0'/>`), which the service
    /// then names in [`Self::workspace_room`]. Only meaningful on the master
    /// event.
    pub dedicated_room: bool,
    /// Optional RRULE for recurring events.
    pub rrule: Option<Rrule>,
    /// ATTENDEE list. Empty for events with no RSVPs yet; the chat
    /// aggregates per-attendee RSVPs from sibling pubsub items into
    /// this list on the master event before rendering.
    pub attendees: Vec<Attendee>,
    /// RFC 5545 §3.8.4.4 RECURRENCE-ID — set on override VEVENT
    /// components that replace a single occurrence of the master
    /// series. `None` on the master event itself.
    pub recurrence_id: Option<CalendarDateValue>,
    /// RFC 5545 §3.8.5.1 EXDATE — occurrence DTSTART values that
    /// should be skipped (per-instance cancellations). Only
    /// meaningful on the master event.
    pub exdates: Vec<CalendarDateValue>,
}

/// A logical calendar item: one master VEVENT plus any per-instance
/// override VEVENTs (each identified by `recurrence_id`). All
/// components share a UID. Per ProtoXEP §"Calendar Items" they MUST
/// ship inside the same pubsub item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarItem {
    /// Master event defining the recurrence series.
    pub master: VEvent,
    /// Individual recurrence instances overriding the master event.
    pub overrides: Vec<VEvent>,
}

impl CalendarItem {
    /// Create a recurrence series containing the master event and no overrides.
    #[must_use]
    pub fn new(master: VEvent) -> Self {
        Self {
            master,
            overrides: Vec::new(),
        }
    }

    /// Append the supplied override and return the updated value.
    #[must_use]
    pub fn add_override(mut self, override_event: VEvent) -> Self {
        self.overrides.push(override_event);
        self
    }
}

impl VEvent {
    /// Create an event with its UID and summary; date/time and recurrence properties remain unset.
    #[must_use]
    pub fn new(uid: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            uid: uid.into(),
            dtstamp: None,
            dtstart: None,
            dtend: None,
            summary: summary.into(),
            description: None,
            location: None,
            organizer: None,
            workspace_room: None,
            dedicated_room: false,
            rrule: None,
            attendees: Vec::new(),
            recurrence_id: None,
            exdates: Vec::new(),
        }
    }

    /// Ask the service for a dedicated meeting room and return the updated value.
    #[must_use]
    pub fn with_dedicated_room(mut self) -> Self {
        self.dedicated_room = true;
        self
    }

    /// Set the dtstamp and return the updated value.
    #[must_use]
    pub fn with_dtstamp(mut self, dtstamp: DateTime<Utc>) -> Self {
        self.dtstamp = Some(dtstamp);
        self
    }

    /// Set the dtstart and return the updated value.
    #[must_use]
    pub fn with_dtstart(mut self, dtstart: DateTime<Utc>) -> Self {
        self.dtstart = Some(CalendarDateValue::DateTime(dtstart));
        self
    }

    /// Set the dtend and return the updated value.
    #[must_use]
    pub fn with_dtend(mut self, dtend: DateTime<Utc>) -> Self {
        self.dtend = Some(CalendarDateValue::DateTime(dtend));
        self
    }

    /// Set the dtstart date and return the updated value.
    #[must_use]
    pub fn with_dtstart_date(mut self, dtstart: NaiveDate) -> Self {
        self.dtstart = Some(CalendarDateValue::Date(dtstart));
        self
    }

    /// Set the dtend date and return the updated value.
    #[must_use]
    pub fn with_dtend_date(mut self, dtend: NaiveDate) -> Self {
        self.dtend = Some(CalendarDateValue::Date(dtend));
        self
    }

    /// Set the dtstart value and return the updated value.
    #[must_use]
    pub fn with_dtstart_value(mut self, dtstart: CalendarDateValue) -> Self {
        self.dtstart = Some(dtstart);
        self
    }

    /// Set the dtend value and return the updated value.
    #[must_use]
    pub fn with_dtend_value(mut self, dtend: CalendarDateValue) -> Self {
        self.dtend = Some(dtend);
        self
    }

    /// Set the description and return the updated value.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the location and return the updated value.
    #[must_use]
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }

    /// Set the organizer and return the updated value.
    #[must_use]
    pub fn with_organizer(mut self, organizer: impl Into<String>) -> Self {
        self.organizer = Some(organizer.into());
        self
    }

    /// Set the rrule and return the updated value.
    #[must_use]
    pub fn with_rrule(mut self, rrule: Rrule) -> Self {
        self.rrule = Some(rrule);
        self
    }

    /// Set the attendees and return the updated value.
    #[must_use]
    pub fn with_attendees<I: IntoIterator<Item = Attendee>>(mut self, attendees: I) -> Self {
        self.attendees = attendees.into_iter().collect();
        self
    }

    /// Append the supplied attendee and return the updated value.
    #[must_use]
    pub fn add_attendee(mut self, attendee: Attendee) -> Self {
        self.attendees.push(attendee);
        self
    }

    /// Set the recurrence id and return the updated value.
    #[must_use]
    pub fn with_recurrence_id(mut self, recurrence_id: DateTime<Utc>) -> Self {
        self.recurrence_id = Some(CalendarDateValue::DateTime(recurrence_id));
        self
    }

    /// Set the recurrence id date and return the updated value.
    #[must_use]
    pub fn with_recurrence_id_date(mut self, recurrence_id: NaiveDate) -> Self {
        self.recurrence_id = Some(CalendarDateValue::Date(recurrence_id));
        self
    }

    /// Set the recurrence id value and return the updated value.
    #[must_use]
    pub fn with_recurrence_id_value(mut self, recurrence_id: CalendarDateValue) -> Self {
        self.recurrence_id = Some(recurrence_id);
        self
    }

    /// Set the exdates and return the updated value.
    #[must_use]
    pub fn with_exdates<I: IntoIterator<Item = DateTime<Utc>>>(mut self, exdates: I) -> Self {
        self.exdates = exdates
            .into_iter()
            .map(CalendarDateValue::DateTime)
            .collect();
        self
    }

    /// Set the exdate dates and return the updated value.
    #[must_use]
    pub fn with_exdate_dates<I: IntoIterator<Item = NaiveDate>>(mut self, exdates: I) -> Self {
        self.exdates = exdates.into_iter().map(CalendarDateValue::Date).collect();
        self
    }

    /// Set the exdate values and return the updated value.
    #[must_use]
    pub fn with_exdate_values<I: IntoIterator<Item = CalendarDateValue>>(
        mut self,
        exdates: I,
    ) -> Self {
        self.exdates = exdates.into_iter().collect();
        self
    }

    /// Append the supplied exdate and return the updated value.
    #[must_use]
    pub fn add_exdate(mut self, exdate: DateTime<Utc>) -> Self {
        self.exdates.push(CalendarDateValue::DateTime(exdate));
        self
    }

    /// Append the supplied exdate date and return the updated value.
    #[must_use]
    pub fn add_exdate_date(mut self, exdate: NaiveDate) -> Self {
        self.exdates.push(CalendarDateValue::Date(exdate));
        self
    }

    /// Append the supplied exdate value and return the updated value.
    #[must_use]
    pub fn add_exdate_value(mut self, exdate: CalendarDateValue) -> Self {
        self.exdates.push(exdate);
        self
    }

    /// `true` when the event starts in the future. For recurring
    /// events this only reflects the DTSTART of the master series;
    /// upcoming-instance expansion is a separate concern from the
    /// wire shape.
    #[must_use]
    pub fn is_upcoming(&self) -> bool {
        match self.dtstart {
            Some(CalendarDateValue::DateTime(dtstart)) => dtstart > Utc::now(),
            Some(CalendarDateValue::Date(dtstart)) => dtstart >= Utc::now().date_naive(),
            None => false,
        }
    }
}

// ── Build / parse ───────────────────────────────────────────────────

fn append_text_child(parent: &mut Element, name: &str, value: &str) {
    let mut child = Element::builder(name, NS_XCAL).build();
    child.append_text_node(value);
    parent.append_child(child);
}

fn append_calendar_date_child(parent: &mut Element, name: &str, value: CalendarDateValue) {
    let mut property = Element::builder(name, NS_XCAL).build();
    match value {
        CalendarDateValue::Date(date) => {
            append_text_child(&mut property, "date", &date.format("%Y-%m-%d").to_string());
        }
        CalendarDateValue::DateTime(date_time) => {
            append_text_child(&mut property, "date-time", &date_time.to_rfc3339());
        }
    }
    parent.append_child(property);
}

fn build_rrule_element(rrule: &Rrule) -> Element {
    let mut elem = Element::builder("rrule", NS_XCAL).build();
    append_text_child(&mut elem, "freq", rrule.freq.as_str());
    if let Some(interval) = rrule.interval {
        append_text_child(&mut elem, "interval", &interval.to_string());
    }
    if !rrule.by_day.is_empty() {
        let mut by_day = Element::builder("byday", NS_XCAL).build();
        for wd in &rrule.by_day {
            append_text_child(&mut by_day, "weekday", wd.as_str());
        }
        elem.append_child(by_day);
    }
    if !rrule.by_month_day.is_empty() {
        let mut by_month = Element::builder("bymonthday", NS_XCAL).build();
        for d in &rrule.by_month_day {
            append_text_child(&mut by_month, "monthday", &d.to_string());
        }
        elem.append_child(by_month);
    }
    match rrule.end {
        Some(RruleEnd::Count(n)) => append_text_child(&mut elem, "count", &n.to_string()),
        Some(RruleEnd::Until(ts)) => append_text_child(&mut elem, "until", &ts.to_rfc3339()),
        None => {}
    }
    elem
}

/// Build a `<vcalendar><vevent/></vcalendar>` payload for a single
/// event. Wraps the VEVENT in a VCALENDAR with `<version>2.0</version>`
/// per RFC 5545. Equivalent to `build_vcalendar_with_item` for a
/// non-recurring item with no overrides.
#[must_use]
pub fn build_vcalendar_with_event(event: &VEvent) -> Element {
    build_vcalendar_with_item(&CalendarItem {
        master: event.clone(),
        overrides: Vec::new(),
    })
}

/// Build a `<vcalendar/>` payload carrying a master VEVENT plus
/// zero or more sibling override VEVENTs (one per RECURRENCE-ID).
/// Per ProtoXEP §"Calendar Items", components sharing a UID MUST
/// live in the same pubsub item — this is the shape that lets a
/// recurring event carry per-instance edits.
#[must_use]
pub fn build_vcalendar_with_item(item: &CalendarItem) -> Element {
    let mut vcalendar = Element::builder("vcalendar", NS_XCAL).build();
    append_text_child(&mut vcalendar, "version", "2.0");
    vcalendar.append_child(build_vevent_element(&item.master));
    for override_event in &item.overrides {
        vcalendar.append_child(build_vevent_element(override_event));
    }
    vcalendar
}

/// Build a standalone `<vevent>` element (no enclosing
/// `<vcalendar>`). Used by both `build_vcalendar_with_event` and
/// `build_vcalendar_with_item` so master + override events share
/// exactly one serializer.
fn build_vevent_element(event: &VEvent) -> Element {
    let mut vevent = Element::builder("vevent", NS_XCAL).build();
    append_text_child(&mut vevent, "uid", &event.uid);
    if let Some(dtstamp) = event.dtstamp {
        append_text_child(&mut vevent, "dtstamp", &dtstamp.to_rfc3339());
    }
    if let Some(dtstart) = event.dtstart {
        append_calendar_date_child(&mut vevent, "dtstart", dtstart);
    }
    if let Some(dtend) = event.dtend {
        append_calendar_date_child(&mut vevent, "dtend", dtend);
    }
    if !event.summary.is_empty() {
        append_text_child(&mut vevent, "summary", &event.summary);
    }
    if let Some(ref desc) = event.description {
        append_text_child(&mut vevent, "description", desc);
    }
    if let Some(ref loc) = event.location {
        append_text_child(&mut vevent, "location", loc);
    }
    if let Some(ref org) = event.organizer {
        append_text_child(&mut vevent, "organizer", org);
    }
    if let Some(ref room) = event.workspace_room {
        vevent.append_child(workspace_element(room));
    }
    if event.dedicated_room {
        vevent.append_child(dedicated_room_marker());
    }
    if let Some(ref rrule) = event.rrule {
        vevent.append_child(build_rrule_element(rrule));
    }
    if let Some(recurrence_id) = event.recurrence_id {
        append_calendar_date_child(&mut vevent, "recurrence-id", recurrence_id);
    }
    for exdate in &event.exdates {
        append_calendar_date_child(&mut vevent, "exdate", *exdate);
    }
    for attendee in &event.attendees {
        vevent.append_child(build_attendee_element(attendee));
    }
    vevent
}

fn build_attendee_element(attendee: &Attendee) -> Element {
    let mut builder = Element::builder("attendee", NS_XCAL).attr(
        minidom::rxml::xml_ncname!("partstat").to_owned(),
        attendee.partstat.as_str(),
    );
    if let Some(ref role) = attendee.role {
        builder = builder.attr(minidom::rxml::xml_ncname!("role").to_owned(), role);
    }
    if let Some(rsvp) = attendee.rsvp {
        builder = builder.attr(
            minidom::rxml::xml_ncname!("rsvp").to_owned(),
            if rsvp { "TRUE" } else { "FALSE" },
        );
    }
    let mut elem = builder.build();
    elem.append_text_node(attendee.uri.as_str());
    elem
}

/// `true` when an element is a `<vcalendar/>` in the xCal namespace.
#[must_use]
pub fn is_vcalendar_element(elem: &Element) -> bool {
    elem.ns() == NS_XCAL && elem.name() == "vcalendar"
}

/// A copy of a `<vcalendar/>` whose every `<vevent/>` names `organizer`
/// as its `<organizer/>`, replacing whatever the client wrote. The
/// community calendar lets any member create an event, so the service
/// writes the organiser from the account that created the item: a member
/// cannot put another person's name on an event, or their own on someone
/// else's. Everything else is kept.
#[must_use]
pub fn stamp_event_organizer(vcalendar: &Element, organizer: &BareJid) -> Element {
    let mut stamped = vcalendar.clone();
    let uri = crate::xmpp_uri::xmpp_uri(organizer);
    for vevent in stamped
        .children_mut()
        .filter(|child| child.name() == "vevent" && child.ns() == NS_XCAL)
    {
        while vevent.remove_child("organizer", NS_XCAL).is_some() {}
        append_text_child(vevent, "organizer", &uri);
    }
    stamped
}

/// A copy of a `<vcalendar/>` whose master `<vevent/>` asks for a dedicated
/// meeting room and names `room` as it, when the service has created one.
/// Whatever room the client wrote is replaced: the service alone decides
/// the room of an event that has a dedicated one. The `<vevent/>`s that
/// change single occurrences carry neither the marker nor a room, so every
/// occurrence resolves to the master's. Everything else is kept.
///
/// The master is the first `<vevent/>` without a `<recurrence-id/>`, as
/// [`parse_vcalendar_item`] reads it.
#[must_use]
pub fn stamp_dedicated_room(vcalendar: &Element, room: Option<&BareJid>) -> Element {
    let mut stamped = vcalendar.clone();
    for (vevent, master) in vevents_mut(&mut stamped) {
        strip_room(vevent);
        if !master {
            continue;
        }
        if let Some(room) = room {
            vevent.append_child(workspace_element(room));
        }
        vevent.append_child(dedicated_room_marker());
    }
    stamped
}

/// A copy of a `<vcalendar/>` whose `<vevent/>`s that change single
/// occurrences carry neither a room nor the dedicated-room marker: an
/// occurrence has no room of its own, it resolves to the master's. The
/// master and everything else are kept as sent.
#[must_use]
pub fn without_occurrence_rooms(vcalendar: &Element) -> Element {
    let mut stripped = vcalendar.clone();
    for (vevent, master) in vevents_mut(&mut stripped) {
        if !master {
            strip_room(vevent);
        }
    }
    stripped
}

/// Each `<vevent/>` of `vcalendar`, with whether it is the master.
fn vevents_mut(vcalendar: &mut Element) -> impl Iterator<Item = (&mut Element, bool)> {
    let mut master_seen = false;
    vcalendar
        .children_mut()
        .filter(|child| child.name() == "vevent" && child.ns() == NS_XCAL)
        .map(move |vevent| {
            let master = !master_seen && vevent.get_child("recurrence-id", NS_XCAL).is_none();
            master_seen |= master;
            (vevent, master)
        })
}

fn strip_room(vevent: &mut Element) {
    while vevent
        .remove_child("workspace", NODE_EVENT_PLANNING)
        .is_some()
    {}
    while vevent.remove_child(DEDICATED_ROOM, NS_MEETING).is_some() {}
}

fn workspace_element(room: &BareJid) -> Element {
    Element::builder("workspace", NODE_EVENT_PLANNING)
        .attr(minidom::rxml::xml_ncname!("room").to_owned(), room.as_str())
        .build()
}

/// Whether every `<vevent/>` of `vcalendar` is the event stored at
/// `item_id`: each `<uid/>` it carries is `item_id`. A `<vevent/>` without
/// one is read as `item_id` already. Clients store a new event under its
/// own uid, and a series' changed and cancelled dates inside the same item,
/// so the account that owns the item id owns the event: a member cannot
/// publish another item that shows as, or changes a date of, someone
/// else's event.
#[must_use]
pub fn vevents_belong_to_item(vcalendar: &Element, item_id: &str) -> bool {
    vcalendar
        .children()
        .filter(|child| child.name() == "vevent" && child.ns() == NS_XCAL)
        .flat_map(|vevent| {
            vevent
                .children()
                .filter(|child| child.name() == "uid" && child.ns() == NS_XCAL)
        })
        .all(|uid| uid.text() == item_id)
}

fn xcal_text(parent: &Element, name: &str) -> Option<String> {
    parent
        .children()
        .find(|c| c.name() == name && c.ns() == NS_XCAL)
        .map(|c| c.text())
        .filter(|t| !t.is_empty())
}

fn xcal_calendar_date(parent: &Element, name: &str) -> Option<CalendarDateValue> {
    let property = xcal_child(parent, name)?;
    if let Some(date) = xcal_text(property, "date") {
        return calendar_date(&date);
    }
    if let Some(date_time) = xcal_text(property, "date-time") {
        return calendar_date_time(&date_time).map(CalendarDateValue::DateTime);
    }
    parse_calendar_date_text(&property.text())
}

fn parse_calendar_date_text(text: &str) -> Option<CalendarDateValue> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(date_time) = calendar_date_time(text) {
        return Some(CalendarDateValue::DateTime(date_time));
    }
    calendar_date(text)
}

/// The years a calendar value may name: the four-digit ones.
const CALENDAR_YEARS: std::ops::RangeInclusive<i32> = 0..=9999;

/// A date-time (RFC 6321 §3.6.2). As for [`calendar_date`], the parser
/// would take a signed year of up to six digits; a value near the end of
/// what an instant can hold cannot have anything added to it. The year is
/// the instant's own, in UTC, whatever offset it was written with.
fn calendar_date_time(text: &str) -> Option<DateTime<Utc>> {
    text.trim()
        .parse::<DateTime<Utc>>()
        .ok()
        .filter(|at| CALENDAR_YEARS.contains(&at.year()))
}

/// A `YYYY-MM-DD` date (RFC 6321 §3.6.1). The parser would also take a
/// signed year of up to six digits; a calendar date has four.
fn calendar_date(text: &str) -> Option<CalendarDateValue> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .filter(|date| CALENDAR_YEARS.contains(&date.year()))
        .map(CalendarDateValue::Date)
}

fn xcal_child<'a>(parent: &'a Element, name: &str) -> Option<&'a Element> {
    parent
        .children()
        .find(|c| c.name() == name && c.ns() == NS_XCAL)
}

fn parse_rrule(elem: &Element) -> Option<Rrule> {
    let freq = Freq::from_str_value(&xcal_text(elem, "freq")?)?;
    let interval = xcal_text(elem, "interval").and_then(|s| s.parse().ok());
    let by_day = xcal_child(elem, "byday")
        .map(|by| {
            by.children()
                .filter(|c| c.name() == "weekday" && c.ns() == NS_XCAL)
                .filter_map(|c| Weekday::from_str_value(&c.text()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let by_month_day = xcal_child(elem, "bymonthday")
        .map(|by| {
            by.children()
                .filter(|c| c.name() == "monthday" && c.ns() == NS_XCAL)
                .filter_map(|c| c.text().parse().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let end = if let Some(count) = xcal_text(elem, "count").and_then(|s| s.parse().ok()) {
        Some(RruleEnd::Count(count))
    } else {
        xcal_text(elem, "until")
            .and_then(|s| calendar_date_time(&s))
            .map(RruleEnd::Until)
    };
    Some(Rrule {
        freq,
        interval,
        by_day,
        by_month_day,
        end,
    })
}

/// Parse a single VEVENT child off a `<vcalendar>` element. Returns
/// the master event (the one without a `<recurrence-id>` child) when
/// the calendar contains multiple sibling VEVENTs; per-instance
/// overrides are surfaced via `parse_vcalendar_item`. SUMMARY is
/// permitted to be empty so that override events (which only patch
/// a subset of fields) round-trip cleanly.
#[must_use]
pub fn parse_vcalendar_event(item_id: &str, vcalendar: &Element) -> Option<VEvent> {
    let item = parse_vcalendar_item(item_id, vcalendar)?;
    Some(item.master)
}

/// Parse a `<vcalendar/>` into a `CalendarItem` (master + per-
/// instance overrides). When the calendar carries multiple sibling
/// VEVENTs, the one *without* a `<recurrence-id>` is the master and
/// the rest are overrides; when there's only one VEVENT it's the
/// master and `overrides` is empty.
#[must_use]
pub fn parse_vcalendar_item(item_id: &str, vcalendar: &Element) -> Option<CalendarItem> {
    if !is_vcalendar_element(vcalendar) {
        return None;
    }
    let vevents: Vec<&Element> = vcalendar
        .children()
        .filter(|c| c.name() == "vevent" && c.ns() == NS_XCAL)
        .collect();
    if vevents.is_empty() {
        return None;
    }
    let mut master: Option<VEvent> = None;
    let mut overrides: Vec<VEvent> = Vec::new();
    for vevent in vevents {
        let parsed = parse_vevent_element(item_id, vevent)?;
        if parsed.recurrence_id.is_some() {
            overrides.push(parsed);
        } else if master.is_none() {
            master = Some(parsed);
        } else {
            // Multiple components without RECURRENCE-ID share a UID —
            // unusual but treat the extras as overrides anchored to
            // their own DTSTART to keep all components reachable.
            overrides.push(parsed);
        }
    }
    let master = master?;
    Some(CalendarItem { master, overrides })
}

fn parse_vevent_element(item_id: &str, vevent: &Element) -> Option<VEvent> {
    let summary = xcal_text(vevent, "summary").unwrap_or_default();
    let uid = xcal_text(vevent, "uid").unwrap_or_else(|| item_id.to_string());
    let dtstamp = xcal_text(vevent, "dtstamp").and_then(|s| s.parse().ok());
    let dtstart = xcal_calendar_date(vevent, "dtstart");
    let dtend = xcal_calendar_date(vevent, "dtend");
    let description = xcal_text(vevent, "description");
    let location = xcal_text(vevent, "location");
    let organizer = xcal_text(vevent, "organizer");
    // What is read here is all there is: a second room or marker, which a
    // reader of the first would never see, makes the event unreadable.
    let mut workspaces = vevent
        .children()
        .filter(|child| child.is("workspace", NODE_EVENT_PLANNING));
    let workspace_room = match (workspaces.next(), workspaces.next()) {
        (None, _) => None,
        (Some(workspace), None) => Some(workspace.attr("room")?.parse::<BareJid>().ok()?),
        (Some(_), Some(_)) => return None,
    };
    let mut markers = vevent
        .children()
        .filter(|child| child.is(DEDICATED_ROOM, NS_MEETING));
    let dedicated_room = markers.next().is_some();
    if markers.next().is_some() {
        return None;
    }
    let rrule = xcal_child(vevent, "rrule").and_then(parse_rrule);
    let attendees = vevent
        .children()
        .filter(|c| c.name() == "attendee" && c.ns() == NS_XCAL)
        .filter_map(parse_attendee)
        .collect();
    // A `<recurrence-id/>` makes a `<vevent/>` a changed occurrence, so one
    // that cannot be read does not make it the master.
    let recurrence_id = xcal_calendar_date(vevent, "recurrence-id");
    if recurrence_id.is_none() && xcal_child(vevent, "recurrence-id").is_some() {
        return None;
    }
    let exdates = vevent
        .children()
        .filter(|c| c.name() == "exdate" && c.ns() == NS_XCAL)
        .flat_map(parse_calendar_date_values)
        .collect();
    let event = VEvent {
        uid,
        dtstamp,
        dtstart,
        dtend,
        summary,
        description,
        location,
        organizer,
        workspace_room,
        dedicated_room,
        rrule,
        attendees,
        recurrence_id,
        exdates,
    };
    if has_invalid_date_values(&event) {
        return None;
    }
    Some(event)
}

fn parse_calendar_date_values(property: &Element) -> Vec<CalendarDateValue> {
    let mut values = Vec::new();
    for child in property.children().filter(|child| child.ns() == NS_XCAL) {
        match child.name() {
            "date" => {
                values.extend(calendar_date(child.text().trim()));
            }
            "date-time" => {
                values.extend(calendar_date_time(&child.text()).map(CalendarDateValue::DateTime));
            }
            _ => {}
        }
    }
    if values.is_empty() {
        values.extend(parse_calendar_date_text(&property.text()));
    }
    values
}

fn has_invalid_date_values(event: &VEvent) -> bool {
    has_mixed_date_value_types(event)
        || has_non_positive_end(event)
        || has_all_day_date_time_until(event)
}

fn has_mixed_date_value_types(event: &VEvent) -> bool {
    let Some(expected_kind) = event
        .dtstart
        .or(event.recurrence_id)
        .map(CalendarDateValue::kind)
    else {
        return false;
    };
    event
        .dtend
        .is_some_and(|value| value.kind() != expected_kind)
        || event
            .recurrence_id
            .is_some_and(|value| value.kind() != expected_kind)
        || event
            .exdates
            .iter()
            .any(|value| value.kind() != expected_kind)
}

fn has_non_positive_end(event: &VEvent) -> bool {
    let Some(start) = event.dtstart.or(event.recurrence_id) else {
        return false;
    };
    event
        .dtend
        .is_some_and(|end| !calendar_date_after(end, start))
}

fn has_all_day_date_time_until(event: &VEvent) -> bool {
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

fn parse_attendee(elem: &Element) -> Option<Attendee> {
    let uri = elem.text();
    let uri = uri.trim();
    if uri.is_empty() {
        return None;
    }
    let partstat = elem
        .attr("partstat")
        .and_then(PartStat::from_str_value)
        .unwrap_or(PartStat::NeedsAction);
    let role = elem.attr("role").map(str::to_string);
    let rsvp = elem.attr("rsvp").and_then(|v| match v {
        "TRUE" | "true" => Some(true),
        "FALSE" | "false" => Some(false),
        _ => None,
    });
    Some(Attendee {
        uri: uri.to_string(),
        partstat,
        role,
        rsvp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid date")
    }

    fn day(y: i32, mo: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, mo, d).expect("valid date")
    }

    #[test]
    fn a_calendar_date_has_a_four_digit_year() {
        assert_eq!(
            parse_calendar_date_text("2026-03-02"),
            NaiveDate::from_ymd_opt(2026, 3, 2).map(CalendarDateValue::Date)
        );
        for signed in ["-0500-01-01", "+12345-01-01", "-262143-01-01"] {
            assert_eq!(parse_calendar_date_text(signed), None, "{signed}");
        }
    }

    #[test]
    fn a_date_time_has_a_four_digit_year() {
        let in_range = "9999-12-31T23:59:59Z";
        assert_eq!(
            parse_calendar_date_text(in_range),
            in_range
                .parse::<DateTime<Utc>>()
                .ok()
                .map(CalendarDateValue::DateTime)
        );
        for beyond in [
            "+262142-12-31T00:00:00Z",
            "+10000-01-01T00:00:00Z",
            "-0001-01-01T00:00:00Z",
            "-262143-01-01T00:00:00Z",
            // The last hour of 9999 written with an offset is in the year 10000.
            "9999-12-31T23:59:59-01:00",
        ] {
            assert_eq!(parse_calendar_date_text(beyond), None, "{beyond}");
            assert_eq!(calendar_date_time(beyond), None, "{beyond}");
        }
    }

    #[test]
    fn every_date_of_an_event_has_a_four_digit_year() {
        // As far ahead as an instant goes: nothing can be added to it.
        let far = Utc
            .with_ymd_and_hms(262_142, 12, 31, 0, 0, 0)
            .single()
            .expect("an instant");
        let start = Utc
            .with_ymd_and_hms(2026, 3, 2, 9, 0, 0)
            .single()
            .expect("an instant");
        let mut master = VEvent::new("far", "Far")
            .with_dtstart(start)
            .with_dtend(far)
            .with_exdates([far, start]);
        master.rrule = Some(Rrule::new(Freq::Daily).with_until(far));
        let wire = build_vcalendar_with_item(&CalendarItem::new(master));
        assert!(String::from(&wire).contains("+262142-12-31"));

        let item = parse_vcalendar_item("far", &wire).expect("an event");

        assert_eq!(item.master.dtstart, Some(start.into()));
        assert_eq!(item.master.dtend, None);
        assert_eq!(item.master.rrule.and_then(|rule| rule.end), None);
        assert_eq!(item.master.exdates, vec![start.into()]);
    }

    #[test]
    fn a_changed_occurrence_dated_beyond_the_year_9999_makes_the_event_unreadable() {
        let start = ts(2026, 3, 2, 9, 0);
        let far = Utc
            .with_ymd_and_hms(262_142, 12, 31, 0, 0, 0)
            .single()
            .expect("an instant");
        let master = VEvent::new("far", "Far").with_dtstart(start);
        let changed = VEvent::new("far", "Far")
            .with_recurrence_id(far)
            .with_dtstart(start);
        let wire = build_vcalendar_with_item(&CalendarItem::new(master).add_override(changed));

        // Not read as the master's twin, and not dropped: the whole event
        // is one the service cannot read.
        assert_eq!(parse_vcalendar_item("far", &wire), None);
    }

    #[test]
    fn freq_round_trip() {
        for f in [Freq::Daily, Freq::Weekly, Freq::Monthly, Freq::Yearly] {
            assert_eq!(Freq::from_str_value(f.as_str()), Some(f));
        }
        assert_eq!(Freq::from_str_value("hourly"), None);
    }

    #[test]
    fn weekday_round_trip() {
        for wd in [
            Weekday::Sunday,
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
            Weekday::Saturday,
        ] {
            assert_eq!(Weekday::from_str_value(wd.as_str()), Some(wd));
        }
        assert_eq!(Weekday::from_str_value("nope"), None);
    }

    #[test]
    fn build_and_parse_minimal_event() {
        let event = VEvent::new("evt-1", "Game Night")
            .with_dtstamp(ts(2026, 6, 1, 12, 0))
            .with_dtstart(ts(2026, 6, 15, 19, 0))
            .with_dtend(ts(2026, 6, 15, 22, 0))
            .with_description("Weekly gaming")
            .with_location("Voice #gaming")
            .with_organizer("xmpp:alice@example.com");
        let vcal = build_vcalendar_with_event(&event);
        assert_eq!(vcal.name(), "vcalendar");
        assert_eq!(vcal.ns(), NS_XCAL);

        let parsed = parse_vcalendar_event("evt-1", &vcal).expect("parseable");
        assert_eq!(parsed.uid, "evt-1");
        assert_eq!(parsed.summary, "Game Night");
        assert_eq!(parsed.dtstart, Some(ts(2026, 6, 15, 19, 0).into()));
        assert_eq!(parsed.dtend, Some(ts(2026, 6, 15, 22, 0).into()));
        assert_eq!(parsed.description.as_deref(), Some("Weekly gaming"));
        assert_eq!(parsed.location.as_deref(), Some("Voice #gaming"));
        assert_eq!(parsed.organizer.as_deref(), Some("xmpp:alice@example.com"));
        assert!(parsed.rrule.is_none());
    }

    #[test]
    fn build_and_parse_one_day_all_day_event() {
        let event = VEvent::new("evt-all-day", "Company Holiday")
            .with_dtstart_date(day(2026, 6, 15))
            .with_dtend_date(day(2026, 6, 16));
        let vcal = build_vcalendar_with_event(&event);
        let serialised = String::from(&vcal);
        assert!(serialised.contains("<date>2026-06-15</date>"));
        assert!(!serialised.contains("<date-time>"));

        let parsed = parse_vcalendar_event("evt-all-day", &vcal).expect("parseable");
        assert_eq!(parsed.dtstart, Some(day(2026, 6, 15).into()));
        assert_eq!(parsed.dtend, Some(day(2026, 6, 16).into()));
    }

    #[test]
    fn build_and_parse_multi_day_all_day_event_with_exdate() {
        let event = VEvent::new("evt-retreat", "Retreat")
            .with_dtstart_date(day(2026, 6, 15))
            .with_dtend_date(day(2026, 6, 18))
            .with_exdate_dates([day(2026, 6, 22)]);
        let vcal = build_vcalendar_with_event(&event);
        let parsed = parse_vcalendar_event("evt-retreat", &vcal).expect("parseable");
        assert_eq!(parsed.dtstart, Some(day(2026, 6, 15).into()));
        assert_eq!(parsed.dtend, Some(day(2026, 6, 18).into()));
        assert_eq!(parsed.exdates, vec![day(2026, 6, 22).into()]);
    }

    #[test]
    fn parse_rejects_mixed_date_and_date_time_bounds() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>mixed</uid>
    <dtstart><date>2026-06-15</date></dtstart>
    <dtend><date-time>2026-06-16T00:00:00Z</date-time></dtend>
    <summary>Mixed</summary>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        assert!(parse_vcalendar_event("mixed", &elem).is_none());
    }

    #[test]
    fn parse_rejects_mixed_recurrence_id_and_override_end() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>mixed-override</uid>
    <dtstart><date>2026-06-15</date></dtstart>
    <summary>Mixed override master</summary>
  </vevent>
  <vevent>
    <uid>mixed-override</uid>
    <recurrence-id><date>2026-06-22</date></recurrence-id>
    <dtend><date-time>2026-06-23T00:00:00Z</date-time></dtend>
    <summary>Mixed override</summary>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        assert!(parse_vcalendar_item("mixed-override", &elem).is_none());
    }

    #[test]
    fn parse_preserves_multi_value_exdate_property() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>multi-exdate</uid>
    <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
    <summary>Multi EXDATE</summary>
    <exdate>
      <date-time>2026-06-12T19:00:00Z</date-time>
      <date-time>2026-06-19T19:00:00Z</date-time>
    </exdate>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let parsed = parse_vcalendar_event("multi-exdate", &elem).expect("parseable");
        assert_eq!(
            parsed.exdates,
            vec![ts(2026, 6, 12, 19, 0).into(), ts(2026, 6, 19, 19, 0).into()]
        );
    }

    #[test]
    fn parse_rejects_dtend_not_after_dtstart() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>bad-end</uid>
    <dtstart><date>2026-06-15</date></dtstart>
    <dtend><date>2026-06-15</date></dtend>
    <summary>Bad end</summary>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        assert!(parse_vcalendar_event("bad-end", &elem).is_none());
    }

    #[test]
    fn parse_rejects_all_day_rrule_until_date_time() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>bad-until</uid>
    <dtstart><date>2026-06-15</date></dtstart>
    <summary>Bad until</summary>
    <rrule>
      <freq>DAILY</freq>
      <until>2026-06-30T00:00:00Z</until>
    </rrule>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        assert!(parse_vcalendar_event("bad-until", &elem).is_none());
    }

    #[test]
    fn build_and_parse_weekly_recurring_event_with_count() {
        let rrule = Rrule::new(Freq::Weekly)
            .with_interval(1)
            .with_by_day([Weekday::Friday])
            .with_count(10);
        let event = VEvent::new("evt-weekly", "Friday Game Night")
            .with_dtstart(ts(2026, 6, 5, 19, 0))
            .with_dtend(ts(2026, 6, 5, 22, 0))
            .with_rrule(rrule.clone());
        let vcal = build_vcalendar_with_event(&event);
        let serialised = String::from(&vcal);
        // minidom inherits the xCal namespace from the <vcalendar/>
        // root, so child elements serialise without redundant
        // xmlns= attributes. The wire shape is still correct per
        // RFC 5545 / xCal-Basic.
        assert!(
            serialised.contains(&format!("xmlns='{NS_XCAL}'"))
                || serialised.contains(&format!("xmlns='{NS_XCAL}'")),
            "xCal namespace must be declared on the root: {serialised}"
        );
        assert!(
            serialised.contains("<freq>WEEKLY</freq>"),
            "WEEKLY freq missing: {serialised}"
        );
        assert!(
            serialised.contains("<count>10</count>"),
            "COUNT missing: {serialised}"
        );
        assert!(
            serialised.contains("<weekday>FR</weekday>"),
            "BYDAY=FR missing: {serialised}"
        );

        let parsed = parse_vcalendar_event("evt-weekly", &vcal).expect("parseable");
        assert_eq!(parsed.rrule, Some(rrule));
    }

    #[test]
    fn build_and_parse_monthly_recurring_event_with_until_and_bymonthday() {
        let rrule = Rrule::new(Freq::Monthly)
            .with_by_month_day([1, 15])
            .with_until(ts(2027, 1, 1, 0, 0));
        let event = VEvent::new("evt-monthly", "Book Club")
            .with_dtstart(ts(2026, 6, 1, 18, 0))
            .with_rrule(rrule.clone());
        let vcal = build_vcalendar_with_event(&event);
        let parsed = parse_vcalendar_event("evt-monthly", &vcal).expect("parseable");
        assert_eq!(parsed.rrule, Some(rrule));
    }

    #[test]
    fn parse_minimal_external_xml() {
        // Demonstrate that we can ingest a hand-rolled xCal item
        // matching the ProtoXEP example (Bastille Day Party).
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <version>2.0</version>
  <vevent>
    <uid>fcd5cb18</uid>
    <dtstamp>1997-06-11T19:00:00Z</dtstamp>
    <dtstart><date-time>1997-07-14T17:00:00Z</date-time></dtstart>
    <dtend><date-time>1997-07-15T03:59:59Z</date-time></dtend>
    <summary>Bastille Day Party</summary>
    <organizer>xmpp:a@example.com</organizer>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let event = parse_vcalendar_event("fcd5cb18", &elem).expect("parseable");
        assert_eq!(event.summary, "Bastille Day Party");
        assert_eq!(event.organizer.as_deref(), Some("xmpp:a@example.com"));
    }

    #[test]
    fn parse_tolerates_legacy_flat_date_time_properties() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <version>2.0</version>
  <vevent>
    <uid>legacy-flat</uid>
    <dtstart>2026-06-05T19:00:00Z</dtstart>
    <dtend>2026-06-05T22:00:00Z</dtend>
    <exdate>2026-06-12T19:00:00Z</exdate>
    <summary>Legacy flat event</summary>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let event = parse_vcalendar_event("legacy-flat", &elem).expect("parseable");

        assert_eq!(event.dtstart, Some(ts(2026, 6, 5, 19, 0).into()));
        assert_eq!(event.dtend, Some(ts(2026, 6, 5, 22, 0).into()));
        assert_eq!(event.exdates, vec![ts(2026, 6, 12, 19, 0).into()]);
    }

    #[test]
    fn parse_tolerates_missing_summary_for_overrides() {
        // RFC 5545 makes SUMMARY optional. Overrides that only patch
        // a different field (DTSTART, LOCATION, …) ship without one,
        // so the parser surfaces an empty summary instead of dropping
        // the whole event.
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>no-summary</uid>
    <dtstart><date-time>2026-06-01T00:00:00Z</date-time></dtstart>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let event = parse_vcalendar_event("no-summary", &elem).expect("parseable");
        assert!(event.summary.is_empty());
    }

    #[test]
    fn parse_rejects_non_vcalendar_root() {
        let xml = r#"<event xmlns='urn:xmpp:calendar:0'><summary>Old shape</summary></event>"#;
        let elem: Element = xml.parse().expect("valid xml");
        assert!(parse_vcalendar_event("evt", &elem).is_none());
    }

    #[test]
    fn is_upcoming_matches_dtstart() {
        let future = VEvent::new("e", "Future").with_dtstart(ts(2050, 1, 1, 0, 0));
        assert!(future.is_upcoming());

        let future_all_day = VEvent::new("e", "Future all-day").with_dtstart_date(day(2050, 1, 1));
        assert!(future_all_day.is_upcoming());

        let past = VEvent::new("e", "Past").with_dtstart(ts(2020, 1, 1, 0, 0));
        assert!(!past.is_upcoming());

        let past_all_day = VEvent::new("e", "Past all-day").with_dtstart_date(day(2020, 1, 1));
        assert!(!past_all_day.is_upcoming());
    }

    #[test]
    fn partstat_round_trip_covers_every_state() {
        for ps in [
            PartStat::NeedsAction,
            PartStat::Accepted,
            PartStat::Declined,
            PartStat::Tentative,
        ] {
            assert_eq!(PartStat::from_str_value(ps.as_str()), Some(ps));
        }
        assert_eq!(PartStat::from_str_value("UNKNOWN"), None);
    }

    #[test]
    fn build_and_parse_event_with_attendees() {
        let event = VEvent::new("evt-rsvp", "Game Night")
            .with_dtstart(ts(2026, 6, 5, 19, 0))
            .add_attendee(
                Attendee::new("xmpp:alice@example.com", PartStat::Accepted)
                    .with_role("REQ-PARTICIPANT")
                    .with_rsvp(true),
            )
            .add_attendee(Attendee::new("xmpp:bob@example.com", PartStat::Declined))
            .add_attendee(Attendee::new("xmpp:carol@example.com", PartStat::Tentative));

        let vcal = build_vcalendar_with_event(&event);
        let serialised = String::from(&vcal);
        assert!(
            serialised.contains("partstat='ACCEPTED'")
                || serialised.contains("partstat='ACCEPTED'"),
            "ACCEPTED partstat must appear: {serialised}"
        );
        assert!(
            serialised.contains("xmpp:bob@example.com"),
            "attendee URI must appear: {serialised}"
        );

        let parsed = parse_vcalendar_event("evt-rsvp", &vcal).expect("parseable");
        assert_eq!(parsed.attendees.len(), 3);
        assert_eq!(parsed.attendees[0].uri, "xmpp:alice@example.com");
        assert_eq!(parsed.attendees[0].partstat, PartStat::Accepted);
        assert_eq!(parsed.attendees[0].role.as_deref(), Some("REQ-PARTICIPANT"));
        assert_eq!(parsed.attendees[0].rsvp, Some(true));
        assert_eq!(parsed.attendees[1].partstat, PartStat::Declined);
        assert_eq!(parsed.attendees[2].partstat, PartStat::Tentative);
    }

    #[test]
    fn attendee_without_partstat_defaults_to_needs_action() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
          <vevent>
            <uid>evt-default</uid>
            <summary>Default partstat</summary>
            <attendee>xmpp:alice@example.com</attendee>
          </vevent>
        </vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let event = parse_vcalendar_event("evt-default", &elem).expect("parseable");
        assert_eq!(event.attendees.len(), 1);
        assert_eq!(event.attendees[0].partstat, PartStat::NeedsAction);
    }

    #[test]
    fn attendee_with_empty_uri_is_dropped() {
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
          <vevent>
            <uid>evt-empty</uid>
            <summary>Empty attendee</summary>
            <attendee partstat='ACCEPTED'></attendee>
          </vevent>
        </vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let event = parse_vcalendar_event("evt-empty", &elem).expect("parseable");
        assert!(
            event.attendees.is_empty(),
            "empty URI attendee must be dropped"
        );
    }

    #[test]
    fn build_and_parse_recurring_item_with_overrides_and_exdates() {
        let rrule = Rrule::new(Freq::Weekly)
            .with_by_day([Weekday::Friday])
            .with_count(8);
        let master = VEvent::new("evt-series", "Game Night")
            .with_dtstart(ts(2026, 6, 5, 19, 0))
            .with_dtend(ts(2026, 6, 5, 22, 0))
            .with_rrule(rrule)
            .with_exdates([ts(2026, 6, 19, 19, 0), ts(2026, 7, 3, 19, 0)]);
        let override_a = VEvent::new("evt-series", "Special: Halo")
            .with_dtstart(ts(2026, 6, 12, 20, 0))
            .with_recurrence_id(ts(2026, 6, 12, 19, 0));
        let override_b = VEvent {
            uid: "evt-series".to_string(),
            summary: String::new(),
            location: Some("New venue".to_string()),
            recurrence_id: Some(ts(2026, 6, 26, 19, 0).into()),
            ..VEvent::new("evt-series", "")
        };
        let item = CalendarItem::new(master)
            .add_override(override_a.clone())
            .add_override(override_b.clone());

        let vcal = build_vcalendar_with_item(&item);
        let serialised = String::from(&vcal);
        assert_eq!(serialised.matches("<exdate>").count(), 2);
        assert_eq!(serialised.matches("<recurrence-id>").count(), 2);

        let parsed = parse_vcalendar_item("evt-series", &vcal).expect("parseable");
        assert_eq!(parsed.master.uid, "evt-series");
        assert_eq!(parsed.master.summary, "Game Night");
        assert_eq!(parsed.master.exdates.len(), 2);
        assert_eq!(parsed.master.exdates[0], ts(2026, 6, 19, 19, 0).into());
        assert_eq!(parsed.overrides.len(), 2);
        assert_eq!(
            parsed.overrides[0].recurrence_id,
            Some(ts(2026, 6, 12, 19, 0).into())
        );
        assert_eq!(parsed.overrides[0].summary, "Special: Halo");
        assert_eq!(
            parsed.overrides[1].recurrence_id,
            Some(ts(2026, 6, 26, 19, 0).into())
        );
        assert_eq!(parsed.overrides[1].location.as_deref(), Some("New venue"));
        assert!(parsed.overrides[1].summary.is_empty());
    }

    #[test]
    fn parse_vcalendar_event_returns_master_when_overrides_are_siblings() {
        // External xml with master + override mixed in arbitrary order.
        // The master is the one without RECURRENCE-ID.
        let xml = r#"<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'>
  <vevent>
    <uid>evt-series</uid>
    <recurrence-id><date-time>2026-06-12T19:00:00Z</date-time></recurrence-id>
    <summary>Override</summary>
  </vevent>
  <vevent>
    <uid>evt-series</uid>
    <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
    <summary>Master</summary>
  </vevent>
</vcalendar>"#;
        let elem: Element = xml.parse().expect("valid xml");
        let master = parse_vcalendar_event("evt-series", &elem).expect("parseable");
        assert_eq!(master.summary, "Master");
        assert!(master.recurrence_id.is_none());

        let item = parse_vcalendar_item("evt-series", &elem).expect("parseable");
        assert_eq!(item.overrides.len(), 1);
        assert_eq!(item.overrides[0].summary, "Override");
    }

    #[test]
    fn dedicated_room_marker_round_trips_in_the_meeting_namespace() {
        let event = VEvent::new("standup", "Standup").with_dedicated_room();
        let xml = build_vcalendar_with_event(&event);
        let marker = xml
            .get_child("vevent", NS_XCAL)
            .and_then(|event| event.get_child("dedicated-room", "urn:waddle:meeting:0"));
        assert!(marker.is_some(), "the master carries the marker");
        assert_eq!(
            parse_vcalendar_event("standup", &xml).expect("event"),
            event
        );

        let plain = build_vcalendar_with_event(&VEvent::new("standup", "Standup"));
        assert!(
            !parse_vcalendar_event("standup", &plain)
                .expect("event")
                .dedicated_room
        );
    }

    #[test]
    fn stamping_a_dedicated_room_replaces_the_client_room_on_the_master_only() {
        let room: BareJid = "event-4f0c6c1e-6c0b-4b9a-9d0f-0d6a3f6d2b11@muc.example.test"
            .parse()
            .expect("room");
        let mut master = VEvent::new("series", "Series")
            .with_dtstart(ts(2026, 6, 5, 19, 0))
            .with_rrule(Rrule::new(Freq::Weekly))
            .with_dedicated_room();
        master.workspace_room = Some("elsewhere@muc.example.test".parse().expect("room"));
        let mut changed = VEvent::new("series", "Moved")
            .with_recurrence_id(ts(2026, 6, 12, 19, 0))
            .with_dedicated_room();
        changed.workspace_room = Some("other@muc.example.test".parse().expect("room"));
        let xml = build_vcalendar_with_item(&CalendarItem::new(master).add_override(changed));

        let stamped = stamp_dedicated_room(&xml, Some(&room));
        let item = parse_vcalendar_item("series", &stamped).expect("item");
        assert!(item.master.dedicated_room);
        assert_eq!(item.master.workspace_room.as_ref(), Some(&room));
        assert_eq!(item.master.summary, "Series", "the rest is kept");
        assert!(!item.overrides[0].dedicated_room);
        assert_eq!(item.overrides[0].workspace_room, None);
        assert_eq!(item.overrides[0].summary, "Moved");

        // Before the room exists the marker stands alone.
        let pending = stamp_dedicated_room(&xml, None);
        let item = parse_vcalendar_item("series", &pending).expect("item");
        assert!(item.master.dedicated_room);
        assert_eq!(item.master.workspace_room, None);

        // Stamping again changes nothing.
        assert_eq!(stamp_dedicated_room(&stamped, Some(&room)), stamped);
    }

    #[test]
    fn an_event_with_two_rooms_two_markers_or_an_unreadable_occurrence_date_is_unreadable() {
        let mut event = VEvent::new("standup", "Standup").with_dedicated_room();
        event.workspace_room = Some("standup@muc.example.test".parse().expect("room"));
        let readable = build_vcalendar_with_event(&event);
        assert!(parse_vcalendar_item("standup", &readable).is_some());
        let with = |extra: Element| {
            let mut xml = readable.clone();
            xml.children_mut()
                .find(|child| child.is("vevent", NS_XCAL))
                .expect("vevent")
                .append_child(extra);
            parse_vcalendar_item("standup", &xml)
        };

        let second_room = workspace_element(&"other@muc.elsewhere.test".parse().expect("room"));
        assert_eq!(with(second_room), None);
        assert_eq!(with(dedicated_room_marker()), None);
        let unreadable = Element::builder("recurrence-id", NS_XCAL)
            .append("invalid")
            .build();
        assert_eq!(with(unreadable), None);
    }

    #[test]
    fn planning_workspace_round_trips_in_waddle_namespace() {
        let mut event = VEvent::new("london", "London maintainers");
        event.workspace_room = Some("event-london@muc.example.test".parse().expect("room"));
        let xml = build_vcalendar_with_event(&event);
        assert_eq!(parse_vcalendar_event("london", &xml).expect("event"), event);
        let workspace = xml
            .get_child("vevent", NS_XCAL)
            .and_then(|event| event.get_child("workspace", NODE_EVENT_PLANNING))
            .expect("workspace extension");
        assert_eq!(
            workspace.attr("room"),
            Some("event-london@muc.example.test")
        );
    }
    #[test]
    fn invalid_workspace_address_is_rejected() {
        let xml: Element = "<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'><vevent><uid>london</uid><summary>London</summary><workspace xmlns='urn:waddle:event-planning:0' room='not a jid'/></vevent></vcalendar>".parse().expect("xml");
        assert!(parse_vcalendar_event("london", &xml).is_none());
    }

    #[test]
    fn stamping_the_organiser_replaces_what_the_client_wrote_on_every_vevent() {
        let xml: Element = "<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'><version>2.0</version>\
            <vevent><uid>club</uid><summary>Club</summary>\
            <organizer>xmpp:mallory@example.com</organizer>\
            <organizer>xmpp:eve@example.com</organizer></vevent>\
            <vevent><uid>club</uid><summary>Club, moved</summary></vevent></vcalendar>"
            .parse()
            .expect("xml");
        let bob: BareJid = "bob@example.com".parse().expect("jid");

        let stamped = stamp_event_organizer(&xml, &bob);

        let organizers: Vec<Vec<String>> = stamped
            .children()
            .filter(|child| child.name() == "vevent")
            .map(|vevent| {
                vevent
                    .children()
                    .filter(|child| child.name() == "organizer")
                    .map(Element::text)
                    .collect()
            })
            .collect();
        assert_eq!(
            organizers,
            vec![
                vec!["xmpp:bob@example.com".to_owned()],
                vec!["xmpp:bob@example.com".to_owned()]
            ]
        );
        let event = parse_vcalendar_event("club", &stamped).expect("still an event");
        assert_eq!(event.summary, "Club");
    }

    #[test]
    fn the_stamped_organiser_is_percent_encoded_like_a_mention() {
        let xml: Element =
            "<vcalendar xmlns='urn:ietf:params:xml:ns:xcal'><vevent><uid>club</uid></vevent></vcalendar>"
                .parse()
                .expect("xml");
        let organiser: BareJid = "issue#42@example.com".parse().expect("jid");

        let stamped = stamp_event_organizer(&xml, &organiser);

        let event = parse_vcalendar_event("club", &stamped).expect("event");
        assert_eq!(
            event.organizer.as_deref(),
            Some("xmpp:issue%2342@example.com")
        );
        assert_eq!(
            event
                .organizer
                .as_deref()
                .and_then(crate::xmpp_uri::bare_jid_of_xmpp_uri),
            Some(organiser)
        );
    }

    #[test]
    fn an_item_holds_only_the_event_its_id_names() {
        let text = |name: &str, value: &str| -> Element {
            Element::builder(name, NS_XCAL).append(value).build()
        };
        let vevent = |properties: Vec<Element>| -> Element {
            Element::builder("vevent", NS_XCAL)
                .append_all(properties)
                .build()
        };
        let calendar = |vevents: Vec<Element>| -> Element {
            Element::builder("vcalendar", NS_XCAL)
                .append_all(vevents)
                .build()
        };
        let changed_date =
            |uid: &str| vevent(vec![text("uid", uid), text("recurrence-id", "2026-12-10")]);
        let series = calendar(vec![
            vevent(vec![text("uid", "club"), text("summary", "Club")]),
            changed_date("club"),
        ]);
        assert!(vevents_belong_to_item(&series, "club"));
        assert!(vevents_belong_to_item(
            &calendar(vec![vevent(vec![text("summary", "No uid")])]),
            "club"
        ));
        assert!(!vevents_belong_to_item(&series, "mine"));
        assert!(!vevents_belong_to_item(
            &calendar(vec![
                vevent(vec![text("uid", "mine")]),
                changed_date("club")
            ]),
            "mine"
        ));
        assert!(!vevents_belong_to_item(
            &calendar(vec![vevent(vec![text("uid", "mine"), text("uid", "club")])]),
            "mine"
        ));
    }
}
