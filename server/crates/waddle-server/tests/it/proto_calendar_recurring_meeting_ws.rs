//! Recurring scheduled meetings (#1573, `urn:waddle:meeting:0`), over
//! WebSocket.
//!
//! A repeating event has one room, whatever happens to its occurrences: a
//! cancelled date (EXDATE), a moved one (a RECURRENCE-ID override) and every
//! republish resolve to it. The room's archive clock runs from the series'
//! last occurrence. Cancelling the last remaining occurrence is cancelling
//! the event: the publish that would do it is refused with
//! `<not-acceptable/>` and `<last-occurrence/>`, and the retract that follows
//! applies the cancel rule to the room.
//!
//! Events are built as typed xCal values and serialized at the socket;
//! replies are parsed back into typed stanzas and calendar items.

use waddle_ws_test_support as ws_common;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use tokio::sync::Mutex;
use waddle_xmpp_core::meeting::is_last_occurrence_condition;
use waddle_xmpp_core::xcal::{
    build_vcalendar_with_item, parse_vcalendar_item, CalendarItem, Freq, Rrule, VEvent, NS_XCAL,
    PUBSUB_NODE_EVENTS as EVENTS_NODE,
};
use ws_common::iq::{round_trip, send_stanza};
use ws_common::sql::Row;
use ws_common::stanza::{
    get, is_error, is_result, parse_frame, pubsub_publish, pubsub_retract, result_payload, set,
    NS_PUBSUB,
};
use ws_common::{sql_params, TestServer, WsXmppClient};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::jid::BareJid;
use xmpp_parsers::minidom::rxml::NcName;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::ns;
use xmpp_parsers::presence::{Presence, Type as PresenceType};
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const DOMAIN: &str = "localhost";
const MUC_DOMAIN: &str = "muc.localhost";
const COMMUNITY_JID: &str = "community.localhost";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

struct People {
    server: TestServer,
    /// A community owner.
    admin: WsXmppClient,
    /// The organiser.
    bob: WsXmppClient,
}

async fn setup() -> People {
    let server = TestServer::start_with_extra_accounts(&[("bob", "bob-pw")]);
    let admin_password = server.fixed_account_password().to_string();
    let admin = connect(&server, "admin", &admin_password).await;
    let bob = connect(&server, "bob", "bob-pw").await;
    People { server, admin, bob }
}

async fn connect(server: &TestServer, user: &str, password: &str) -> WsXmppClient {
    WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        user,
        password,
        &format!("{user}-{}", uuid::Uuid::new_v4()),
    )
    .await
    .expect("connect")
}

fn event_id() -> String {
    format!("evt-{}", uuid::Uuid::new_v4())
}

fn request_id(kind: &str) -> String {
    format!("{kind}-{}", uuid::Uuid::new_v4())
}

fn attribute(name: &str) -> NcName {
    NcName::try_from(name).expect("valid XML attribute name")
}

/// Now, to the second: what an xCal date-time holds.
fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(0)
}

fn daily() -> Rrule {
    Rrule::new(Freq::Daily)
}

/// A one-hour event `id` whose first occurrence starts at `first`, repeating
/// by `rule`.
fn series(id: &str, first: DateTime<Utc>, rule: Rrule) -> CalendarItem {
    CalendarItem::new(
        VEvent::new(id, "Standup")
            .with_dtstart(first)
            .with_dtend(first + Duration::hours(1))
            .with_rrule(rule),
    )
}

/// `item`, asking for a room of its own.
fn meeting(mut item: CalendarItem) -> CalendarItem {
    item.master = item.master.with_dedicated_room();
    item
}

/// `item` without the occurrences that the rule starts at `cancelled`.
fn without(mut item: CalendarItem, cancelled: &[DateTime<Utc>]) -> CalendarItem {
    item.master = item.master.with_exdates(cancelled.iter().copied());
    item
}

/// When the `nth` occurrence (from 0) of a daily series from `first` ends.
fn end_of(first: DateTime<Utc>, nth: i64) -> DateTime<Utc> {
    first + Duration::days(nth) + Duration::hours(1)
}

async fn publish(client: &mut WsXmppClient, item: &CalendarItem) -> Iq {
    let id = &item.master.uid;
    let payload = pubsub_publish(EVENTS_NODE, id, build_vcalendar_with_item(item));
    round_trip(client, set(&request_id("pub"), COMMUNITY_JID, payload)).await
}

async fn retract(client: &mut WsXmppClient, item_id: &str) -> Iq {
    let payload = pubsub_retract(EVENTS_NODE, item_id);
    round_trip(client, set(&request_id("ret"), COMMUNITY_JID, payload)).await
}

/// The event `item_id` as the calendar stores it, or `None`.
async fn stored(client: &mut WsXmppClient, item_id: &str) -> Option<CalendarItem> {
    let request = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("items", NS_PUBSUB)
                .attr(attribute("node"), EVENTS_NODE)
                .append(
                    Element::builder("item", NS_PUBSUB)
                        .attr(attribute("id"), item_id)
                        .build(),
                )
                .build(),
        )
        .build();
    let answer = round_trip(client, get(&request_id("get"), COMMUNITY_JID, request)).await;
    let vcalendar = result_payload(&answer)?
        .get_child("items", NS_PUBSUB)?
        .children()
        .filter(|item| item.is("item", NS_PUBSUB) && item.attr("id") == Some(item_id))
        .find_map(|item| item.get_child("vcalendar", NS_XCAL))?;
    parse_vcalendar_item(item_id, vcalendar)
}

/// The room the server gave the stored event `item_id`.
async fn meeting_room(client: &mut WsXmppClient, item_id: &str) -> BareJid {
    let event = stored(client, item_id).await.expect("stored event");
    assert!(event.master.dedicated_room, "the event keeps the marker");
    let room = event.master.workspace_room.expect("the event names a room");
    assert!(
        room.node()
            .is_some_and(|node| node.as_str().starts_with("event-")),
        "{room}"
    );
    assert_eq!(room.domain().as_str(), MUC_DOMAIN);
    room
}

/// The meeting columns of the channel row of `room`: event id, archive due
/// time, cancelled at, archived at. `None` without a meeting row.
async fn meeting_row(server: &TestServer, room: &BareJid) -> Option<Row> {
    let channel = room.node().expect("room localpart").to_string();
    server
        .sql_query(
            "SELECT meeting_event_id, meeting_archive_due_ms, meeting_cancelled_at_ms, \
             archived_at_ms FROM channels WHERE id = ? AND channel_type = 'meeting'",
            &sql_params![channel.as_str()],
        )
        .await
        .into_iter()
        .next()
}

/// When the room of `room` is due to be archived.
async fn archive_due(server: &TestServer, room: &BareJid) -> Option<i64> {
    meeting_row(server, room)
        .await
        .expect("a meeting row")
        .get_i64_opt(1)
}

fn thirty_days_after(end: DateTime<Utc>) -> Option<i64> {
    Some(end.timestamp_millis() + 30 * DAY_MS)
}

/// How many meeting rooms the event `item_id` has ever had.
async fn rooms_of(server: &TestServer, item_id: &str) -> i64 {
    server
        .sql_query(
            "SELECT COUNT(*) FROM channels WHERE meeting_event_id = ?",
            &sql_params![item_id],
        )
        .await[0]
        .get_i64(0)
}

/// How many audit records of `event_type` name the event `item_id`.
async fn audit_count(server: &TestServer, event_type: &str, item_id: &str) -> i64 {
    server
        .sql_query(
            "SELECT COUNT(*) FROM audit_records WHERE kind = 'meeting' AND event_type = ? \
             AND json_extract(payload_json, '$.event_id') = ?",
            &sql_params![event_type, item_id],
        )
        .await[0]
        .get_i64(0)
}

/// Enters `room` as `nick` and returns the affiliation the room reports.
async fn enter(client: &mut WsXmppClient, room: &BareJid, nick: &str) -> Option<String> {
    let occupant = format!("{room}/{nick}");
    let presence = Presence::new(PresenceType::None)
        .with_to(occupant.parse::<xmpp_parsers::jid::Jid>().expect("JID"))
        .with_payloads(vec![Element::builder("x", ns::MUC).build()]);
    send_stanza(client, presence).await;
    let frame = client
        .recv_matching(|frame| {
            parse_frame(frame).is_some_and(|stanza| {
                stanza.name() == "presence" && stanza.attr("from") == Some(occupant.as_str())
            })
        })
        .await
        .expect("the join is answered");
    let presence = parse_frame(&frame).expect("presence");
    assert_ne!(presence.attr("type"), Some("error"), "{presence:?}");
    presence
        .get_child("x", ns::MUC_USER)?
        .get_child("item", ns::MUC_USER)?
        .attr("affiliation")
        .map(str::to_owned)
}

/// Says something in `room`, which makes it a used room.
async fn say(client: &mut WsXmppClient, room: &BareJid, text: &str) {
    let id = request_id("msg");
    let message = Element::builder("message", ns::DEFAULT_NS)
        .attr(attribute("to"), room.to_string())
        .attr(attribute("type"), "groupchat")
        .attr(attribute("id"), id.as_str())
        .append(
            Element::builder("body", ns::DEFAULT_NS)
                .append(text)
                .build(),
        )
        .build();
    send_stanza(client, message).await;
    let frame = client
        .recv_matching(|frame| frame.contains(&id))
        .await
        .expect("the message is answered");
    let reflected = parse_frame(&frame).expect("message");
    assert_ne!(reflected.attr("type"), Some("error"), "{reflected:?}");
}

/// Whether a publish was refused as cancelling the last remaining
/// occurrence: a modify `not-acceptable` with the meeting condition.
fn refused_as_last_occurrence(answer: &Iq) -> bool {
    match answer {
        Iq::Error { error, .. } => {
            error.defined_condition == DefinedCondition::NotAcceptable
                && error.type_ == ErrorType::Modify
                && error
                    .other
                    .as_ref()
                    .is_some_and(is_last_occurrence_condition)
        }
        _ => false,
    }
}

#[tokio::test]
async fn every_occurrence_of_a_recurring_meeting_resolves_to_its_one_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let first = now() + Duration::days(7);
    let four_days = || meeting(series(&id, first, daily().with_count(4)));

    let answer = publish(&mut people.bob, &four_days()).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &id).await;
    assert_eq!(rooms_of(&people.server, &id).await, 1);

    // One occurrence cancelled: the event and its room are as they were.
    let second = first + Duration::days(1);
    let answer = publish(&mut people.bob, &without(four_days(), &[second])).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);
    let row = meeting_row(&people.server, &room).await.expect("row");
    assert_eq!(row.get_str(0), id);
    assert!(
        row.is_null(2) && row.is_null(3),
        "neither cancelled nor archived"
    );
    assert_eq!(
        enter(&mut people.bob, &room, "bob").await.as_deref(),
        Some("owner")
    );

    // One occurrence moved, by an override that asks for a room of its own
    // and names another: an occurrence has no room but the meeting's.
    let third = first + Duration::days(2);
    let elsewhere: BareJid = format!("elsewhere@{MUC_DOMAIN}").parse().expect("room");
    let mut moved = VEvent::new(id.as_str(), "Standup, later")
        .with_recurrence_id(third)
        .with_dtstart(third + Duration::hours(3))
        .with_dtend(third + Duration::hours(4))
        .with_dedicated_room();
    moved.workspace_room = Some(elsewhere);
    let changed = without(four_days(), &[second]).add_override(moved);
    let answer = publish(&mut people.bob, &changed).await;
    assert!(is_result(&answer), "{answer:?}");
    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert_eq!(event.master.workspace_room.as_ref(), Some(&room));
    assert!(event.master.dedicated_room);
    assert_eq!(event.master.exdates.len(), 1);
    let [changed] = event.overrides.as_slice() else {
        panic!("one changed occurrence: {event:?}");
    };
    assert_eq!(changed.dtstart, Some((third + Duration::hours(3)).into()));
    assert_eq!(changed.workspace_room, None, "an occurrence names no room");
    assert!(!changed.dedicated_room, "an occurrence asks for no room");

    // However often it is published, the event has had one room.
    let answer = publish(&mut people.bob, &four_days()).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);
    assert_eq!(rooms_of(&people.server, &id).await, 1);
    assert_eq!(
        audit_count(&people.server, "meeting_room_created", &id).await,
        1
    );
}

#[tokio::test]
async fn the_archive_clock_starts_at_the_last_occurrence() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let first = now() + Duration::days(2);
    let (counted, dated, open) = (event_id(), event_id(), event_id());
    let four_days = || meeting(series(&counted, first, daily().with_count(4)));
    let until = |last: i64| daily().with_until(first + Duration::days(last));

    for item in [
        four_days(),
        meeting(series(&dated, first, until(2))),
        meeting(series(&open, first, daily())),
    ] {
        let answer = publish(&mut people.bob, &item).await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let counted_room = meeting_room(&mut people.bob, &counted).await;
    let dated_room = meeting_room(&mut people.bob, &dated).await;
    let open_room = meeting_room(&mut people.bob, &open).await;

    // A bounded series is due 30 days after its last occurrence ends; a
    // series without an end is never due.
    assert_eq!(
        archive_due(&people.server, &counted_room).await,
        thirty_days_after(end_of(first, 3))
    );
    assert_eq!(
        archive_due(&people.server, &dated_room).await,
        thirty_days_after(end_of(first, 2))
    );
    assert_eq!(archive_due(&people.server, &open_room).await, None);

    // Cancelling the last occurrence moves the clock back to the one before.
    let last = first + Duration::days(3);
    let answer = publish(&mut people.bob, &without(four_days(), &[last])).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(
        archive_due(&people.server, &counted_room).await,
        thirty_days_after(end_of(first, 2))
    );
    // So does shortening the series, and giving an open one an end.
    let answer = publish(
        &mut people.bob,
        &meeting(series(&counted, first, daily().with_count(2))),
    )
    .await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(
        archive_due(&people.server, &counted_room).await,
        thirty_days_after(end_of(first, 1))
    );
    let answer = publish(&mut people.bob, &meeting(series(&open, first, until(5)))).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(
        archive_due(&people.server, &open_room).await,
        thirty_days_after(end_of(first, 5))
    );
    // And taking the end away again stops the clock.
    let answer = publish(&mut people.bob, &meeting(series(&open, first, daily()))).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(archive_due(&people.server, &open_room).await, None);

    // The sweep archives each room when its own clock runs out: the
    // shortened series first, the open one never.
    let counted_due = end_of(first, 1).timestamp_millis() + 30 * DAY_MS;
    let report = people.server.sweep_meeting_rooms(counted_due - 1).await;
    assert_eq!(report.archived, 0, "{report:?}");
    let report = people.server.sweep_meeting_rooms(counted_due).await;
    assert_eq!(report.archived, 1, "{report:?}");
    let archived = |row: Option<Row>| row.expect("row").get_i64_opt(3);
    assert_eq!(
        archived(meeting_row(&people.server, &counted_room).await),
        Some(counted_due)
    );
    let years_later = counted_due + 3 * 365 * DAY_MS;
    let report = people.server.sweep_meeting_rooms(years_later).await;
    assert_eq!(report.archived, 1, "the series that ended: {report:?}");
    assert!(archived(meeting_row(&people.server, &dated_room).await).is_some());
    assert_eq!(
        archived(meeting_row(&people.server, &open_room).await),
        None,
        "a series without an end is not archived"
    );
}

#[tokio::test]
async fn cancelling_a_series_midway_counts_from_the_last_occurrence_that_ended() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    // Ten days of a daily hour: three have ended, the fourth ended an hour
    // ago, the fifth starts in 22 hours.
    let first = now() - Duration::days(3) - Duration::hours(2);
    let answer = publish(
        &mut people.bob,
        &meeting(series(&id, first, daily().with_count(10))),
    )
    .await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &id).await;
    assert_eq!(
        archive_due(&people.server, &room).await,
        thirty_days_after(end_of(first, 9)),
        "while it runs, the clock is at the end of the series"
    );
    enter(&mut people.bob, &room, "bob").await;
    say(&mut people.bob, &room, "minutes").await;

    let cancel = retract(&mut people.bob, &id).await;
    assert!(is_result(&cancel), "{cancel:?}");

    let row = meeting_row(&people.server, &room)
        .await
        .expect("a used room is kept");
    assert!(row.get_i64_opt(2).is_some(), "marked cancelled");
    let due = thirty_days_after(end_of(first, 3));
    assert_eq!(row.get_i64_opt(1), due);
    let due = due.expect("due");
    let report = people.server.sweep_meeting_rooms(due - 1).await;
    assert_eq!(report.archived, 0, "{report:?}");
    let report = people.server.sweep_meeting_rooms(due).await;
    assert_eq!(report.archived, 1, "{report:?}");
}

#[tokio::test]
async fn cancelling_the_last_remaining_occurrence_is_refused_and_the_retract_cancels() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let first = now() + Duration::days(1);
    let second = first + Duration::days(1);
    let (unused, used) = (event_id(), event_id());
    let two_days = |id: &str| meeting(series(id, first, daily().with_count(2)));

    for id in [&unused, &used] {
        let answer = publish(&mut people.bob, &two_days(id)).await;
        assert!(is_result(&answer), "{answer:?}");
        // One of the two: the event goes on.
        let answer = publish(&mut people.bob, &without(two_days(id), &[first])).await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let unused_room = meeting_room(&mut people.bob, &unused).await;
    let used_room = meeting_room(&mut people.bob, &used).await;
    enter(&mut people.bob, &used_room, "bob").await;
    say(&mut people.bob, &used_room, "minutes").await;

    for (id, room) in [(&unused, &unused_room), (&used, &used_room)] {
        // The other one too: that is cancelling the event, and is refused,
        // for the organiser and for a community owner.
        let none_left = without(two_days(id), &[first, second]);
        for client in [&mut people.bob, &mut people.admin] {
            let answer = publish(client, &none_left).await;
            assert!(refused_as_last_occurrence(&answer), "{answer:?}");
        }
        // Nothing was stored, and the room is as it was.
        let event = stored(&mut people.bob, id).await.expect("stored event");
        assert_eq!(event.master.exdates, vec![first.into()]);
        assert_eq!(event.master.workspace_room.as_ref(), Some(room));
        let row = meeting_row(&people.server, room).await.expect("row");
        assert!(row.is_null(2), "not cancelled");
        assert_eq!(
            row.get_i64_opt(1),
            thirty_days_after(end_of(first, 1)),
            "the clock still counts the occurrence that is left"
        );
        assert_eq!(audit_count(&people.server, "meeting_edited", id).await, 1);
        assert_eq!(
            audit_count(&people.server, "meeting_cancelled", id).await,
            0
        );

        // The client cancels the event instead.
        let cancel = retract(&mut people.bob, id).await;
        assert!(is_result(&cancel), "{cancel:?}");
        assert!(stored(&mut people.bob, id).await.is_none());
        assert_eq!(
            audit_count(&people.server, "meeting_cancelled", id).await,
            1
        );
    }

    // The cancel rule: a room nobody used is removed, a used one is kept and
    // due 30 days after the cancellation, as no occurrence took place.
    assert!(meeting_row(&people.server, &unused_room).await.is_none());
    assert_eq!(
        audit_count(&people.server, "meeting_room_removed", &unused).await,
        1
    );
    let row = meeting_row(&people.server, &used_room)
        .await
        .expect("a used room is kept");
    let cancelled_at = row.get_i64_opt(2).expect("marked cancelled");
    assert_eq!(row.get_i64_opt(1), Some(cancelled_at + 30 * DAY_MS));
}

#[tokio::test]
async fn the_last_occurrence_rule_covers_every_event_and_only_a_cancelled_date() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;

    // An event without a room: three days, of which one has ended.
    let plain = event_id();
    let first = now() - Duration::days(1) - Duration::hours(2);
    let three_days = || series(&plain, first, daily().with_count(3));
    let answer = publish(&mut people.bob, &three_days()).await;
    assert!(is_result(&answer), "{answer:?}");
    let (second, third) = (first + Duration::days(1), first + Duration::days(2));
    let answer = publish(&mut people.bob, &without(three_days(), &[second])).await;
    assert!(is_result(&answer), "one still to come: {answer:?}");
    // The occurrence that took place does not keep the event going.
    let answer = publish(&mut people.bob, &without(three_days(), &[second, third])).await;
    assert!(refused_as_last_occurrence(&answer), "{answer:?}");
    let event = stored(&mut people.bob, &plain).await.expect("stored event");
    assert_eq!(event.master.exdates, vec![second.into()]);
    // Moved to a later day, the last occurrence is still to come, so the
    // one before it can go.
    let later = VEvent::new(plain.as_str(), "Standup")
        .with_recurrence_id(second)
        .with_dtstart(second + Duration::days(7))
        .with_dtend(second + Duration::days(7) + Duration::hours(1));
    let answer = publish(
        &mut people.bob,
        &without(three_days(), &[third]).add_override(later),
    )
    .await;
    assert!(is_result(&answer), "{answer:?}");

    // A series whose dates have all passed is still edited, as long as the
    // edit cancels no date.
    let past = event_id();
    let long_ago = now() - Duration::days(30);
    let over = |summary: &str| {
        let mut item = series(&past, long_ago, daily().with_count(2));
        item.master.summary = summary.to_owned();
        item
    };
    for summary in ["Retro", "Retrospective"] {
        let answer = publish(&mut people.bob, &over(summary)).await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let answer = publish(&mut people.bob, &without(over("Retro"), &[long_ago])).await;
    assert!(refused_as_last_occurrence(&answer), "{answer:?}");
    let event = stored(&mut people.bob, &past).await.expect("stored event");
    assert_eq!(event.master.summary, "Retrospective");
    assert!(event.master.exdates.is_empty());

    // An event that does not repeat has no occurrence to cancel one by one:
    // a cancelled date on it means nothing, to the rule or to the clock.
    let single = event_id();
    let start = now() + Duration::days(1);
    let once = || {
        let mut item = meeting(series(&single, start, daily()));
        item.master.rrule = None;
        item
    };
    let answer = publish(&mut people.bob, &once()).await;
    assert!(is_result(&answer), "{answer:?}");
    let answer = publish(&mut people.bob, &without(once(), &[start])).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &single).await;
    assert_eq!(
        archive_due(&people.server, &room).await,
        thirty_days_after(end_of(start, 0))
    );
}

#[tokio::test]
async fn only_someone_who_may_change_the_event_is_told_about_its_last_occurrence() {
    let _guard = TEST_SERIAL.lock().await;
    let server = TestServer::start_with_extra_accounts(&[("bob", "bob-pw"), ("carol", "carol-pw")]);
    let mut bob = connect(&server, "bob", "bob-pw").await;
    let mut carol = connect(&server, "carol", "carol-pw").await;
    let id = event_id();
    let first = now() + Duration::days(1);
    let two_days = || series(&id, first, daily().with_count(2));
    let answer = publish(&mut bob, &two_days()).await;
    assert!(is_result(&answer), "{answer:?}");
    let none_left = without(two_days(), &[first, first + Duration::days(1)]);

    // A member who is not the organiser may not change the event at all,
    // and is told that, whatever the change would have done.
    let answer = publish(&mut carol, &none_left).await;
    assert!(is_error(&answer, DefinedCondition::Forbidden), "{answer:?}");
    assert!(!refused_as_last_occurrence(&answer), "{answer:?}");
    let answer = publish(&mut carol, &without(two_days(), &[first])).await;
    assert!(is_error(&answer, DefinedCondition::Forbidden), "{answer:?}");

    let answer = publish(&mut bob, &none_left).await;
    assert!(refused_as_last_occurrence(&answer), "{answer:?}");
    let event = stored(&mut bob, &id).await.expect("stored event");
    assert!(event.master.exdates.is_empty());
}

#[tokio::test]
async fn the_archive_clock_follows_moved_dates_and_stops_for_what_it_cannot_see() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let first = now() + Duration::days(2);
    let second = first + Duration::days(1);

    // An occurrence moved to a later day ends the series where it was
    // moved to.
    let moved = event_id();
    let two_days = || meeting(series(&moved, first, daily().with_count(2)));
    let answer = publish(&mut people.bob, &two_days()).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &moved).await;
    assert_eq!(
        archive_due(&people.server, &room).await,
        thirty_days_after(end_of(first, 1))
    );
    let later = VEvent::new(moved.as_str(), "Standup")
        .with_recurrence_id(second)
        .with_dtstart(second + Duration::days(7))
        .with_dtend(second + Duration::days(7) + Duration::hours(1));
    let answer = publish(&mut people.bob, &two_days().add_override(later)).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(
        archive_due(&people.server, &room).await,
        thirty_days_after(end_of(first, 8))
    );

    // A bounded series that ends more than five years from now is taken to
    // go on: no due time, and a date of it can always be cancelled.
    let long = event_id();
    let twenty_years = || {
        meeting(series(
            &long,
            first,
            Rrule::new(Freq::Yearly).with_count(20),
        ))
    };
    let answer = publish(&mut people.bob, &twenty_years()).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &long).await;
    assert_eq!(archive_due(&people.server, &room).await, None);
    let answer = publish(&mut people.bob, &without(twenty_years(), &[first])).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(archive_due(&people.server, &room).await, None);

    // An event created with every date already cancelled has no occurrence:
    // its room is due 30 days from now, not never.
    let empty = event_id();
    let before = Utc::now().timestamp_millis();
    let none = without(
        meeting(series(&empty, first, daily().with_count(2))),
        &[first, second],
    );
    let answer = publish(&mut people.bob, &none).await;
    assert!(is_result(&answer), "{answer:?}");
    let after = Utc::now().timestamp_millis();
    let room = meeting_room(&mut people.bob, &empty).await;
    let due = archive_due(&people.server, &room)
        .await
        .expect("a due time");
    assert!(
        (before + 30 * DAY_MS..=after + 30 * DAY_MS).contains(&due),
        "{due} is 30 days after the publish"
    );
}

#[tokio::test]
async fn a_date_beyond_the_year_9999_is_not_read_and_stops_nothing() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let first = now() + Duration::days(2);
    // As far ahead as an instant goes: 30 days cannot be added to it.
    let far = DateTime::<Utc>::MAX_UTC - Duration::days(1);

    // A meeting that says it ends then, alone and as a series that also
    // runs until then and has one date moved there.
    let single = event_id();
    let mut ends_far = meeting(CalendarItem::new(
        VEvent::new(single.as_str(), "Standup").with_dtstart(first),
    ));
    ends_far.master = ends_far.master.with_dtend(far);
    let answer = publish(&mut people.bob, &ends_far).await;
    assert!(is_result(&answer), "{answer:?}");
    // The end is not read, so the event is over when it starts.
    let single_room = meeting_room(&mut people.bob, &single).await;
    let single_due = thirty_days_after(first);
    assert_eq!(archive_due(&people.server, &single_room).await, single_due);

    let repeating = event_id();
    let moved_far = VEvent::new(repeating.as_str(), "Standup")
        .with_recurrence_id(first)
        .with_dtstart(first)
        .with_dtend(far);
    let runs_far =
        meeting(series(&repeating, first, daily().with_until(far))).add_override(moved_far);
    let answer = publish(&mut people.bob, &runs_far).await;
    assert!(is_result(&answer), "{answer:?}");
    // UNTIL is not read either: the series has no end, so no due time.
    let repeating_room = meeting_room(&mut people.bob, &repeating).await;
    assert_eq!(archive_due(&people.server, &repeating_room).await, None);

    // The sweep goes on working with both on the calendar.
    let due = single_due.expect("a due time");
    let report = people.server.sweep_meeting_rooms(due - 1).await;
    assert_eq!(report.archived, 0, "{report:?}");
    let report = people.server.sweep_meeting_rooms(due).await;
    assert_eq!(report.archived, 1, "{report:?}");
    // And so does the calendar.
    let answer = retract(&mut people.bob, &repeating).await;
    assert!(is_result(&answer), "{answer:?}");
}
