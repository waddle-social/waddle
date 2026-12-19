//! A calendar event's dedicated room (#1571, `urn:waddle:meeting:0`), over
//! WebSocket.
//!
//! An event that carries `<dedicated-room/>` is given a room of its own at
//! the tenant's MUC service: the server names it, stamps it into the stored
//! event, makes the organiser its owner and the event's local attendees its
//! members, and admits the community's owners as owners. The room lives and
//! dies with the event: cancelling the event removes a room nobody used and
//! keeps a used one until it is archived; an archived room is read, not
//! written. The periodic sweep is run here through the test route, at a
//! clock the test chooses.
//!
//! Requests are built as typed stanzas and minidom elements and serialized
//! at the socket; replies are parsed back into typed stanzas.

use waddle_ws_test_support as ws_common;

use super::calls_e2e_ws::start_call_server;
use super::proto_calendar_authorship_ws::{
    admin_command, attribute, command_field, date_time, event_id, people_on, property, request_id,
    retract, setup, stored as stored_calendar, vcalendar, People, ACCOUNTS,
};

use tokio::sync::Mutex;
use waddle_xmpp::muc::admin::NS_MUC_ADMIN;
use waddle_xmpp_core::event_planning::NODE_EVENT_PLANNING as NS_EVENT_PLANNING;
use waddle_xmpp_core::meeting::{NS_MEETING, ROOMINFO_ARCHIVED_FIELD};
use waddle_xmpp_core::xcal::{NS_XCAL, PUBSUB_NODE_EVENTS as EVENTS_NODE};
use ws_common::iq::{round_trip, send_iq, send_stanza};
use ws_common::sql::{MeetingSweepReport, Row};
use ws_common::stanza::{
    get, is_error, is_result, parse_frame, pubsub_publish, pubsub_subscribe, result_payload, set,
    NS_PUBSUB,
};
use ws_common::{disco_info_query, sql_params, TestServer, WsXmppClient};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::ns;
use xmpp_parsers::presence::{Presence, Type as PresenceType};
use xmpp_parsers::stanza_error::DefinedCondition;

const DOMAIN: &str = "localhost";
const MUC_DOMAIN: &str = "muc.localhost";
const COMMUNITY_JID: &str = "community.localhost";
const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
const NS_PIN: &str = "urn:waddle:pin:0";
const NS_JINGLE: &str = "urn:xmpp:jingle:1";
const NS_JINGLE_RTP: &str = "urn:xmpp:jingle:apps:rtp:1";
const NS_MUJI: &str = "urn:xmpp:jingle:muji:0";
const NS_LIVEKIT: &str = "urn:waddle:transports:livekit:0";
const NS_CALL_THREAD: &str = "urn:waddle:call-thread:0";

/// The events of this suite take place on 2030-06-05, 19:00 to 20:00 UTC.
/// Their rooms are due to be archived 30 days after they end.
const LONG_AFTER_THE_EVENT_MS: i64 = 1_930_000_000_000; // 2031-02-27
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

/// What a client writes into an event.
#[derive(Default)]
pub(super) struct Draft<'a> {
    pub(super) summary: &'a str,
    /// Accounts to invite.
    pub(super) attendees: &'a [&'a str],
    /// Whether the event asks for a room of its own.
    pub(super) dedicated: bool,
    /// A room the client names itself.
    pub(super) room: Option<&'a str>,
}

/// A one-hour event `uid` on 2030-06-05.
fn vevent(uid: &str, draft: &Draft<'_>) -> Element {
    Element::builder("vevent", NS_XCAL)
        .append(property("uid", uid))
        .append(property("dtstamp", "2030-06-01T12:00:00Z"))
        .append(date_time("dtstart", "2030-06-05T19:00:00Z"))
        .append(date_time("dtend", "2030-06-05T20:00:00Z"))
        .append(property("summary", draft.summary))
        .append_all(draft.attendees.iter().map(|account| {
            Element::builder("attendee", NS_XCAL)
                .attr(attribute("partstat"), "NEEDS-ACTION")
                .append(format!("xmpp:{account}"))
                .build()
        }))
        .append_all(draft.room.map(|room| {
            Element::builder("workspace", NS_EVENT_PLANNING)
                .attr(attribute("room"), room)
                .build()
        }))
        .append_all(
            draft
                .dedicated
                .then(|| Element::builder("dedicated-room", NS_MEETING).build()),
        )
        .build()
}

pub(super) async fn publish(client: &mut WsXmppClient, item_id: &str, draft: &Draft<'_>) -> Iq {
    round_trip(client, publish_request(item_id, draft)).await
}

/// The request [`publish`] makes, for a case that reads what else arrives
/// before the answer.
pub(super) fn publish_request(item_id: &str, draft: &Draft<'_>) -> Iq {
    let payload = pubsub_publish(EVENTS_NODE, item_id, vcalendar([vevent(item_id, draft)]));
    set(&request_id("pub"), COMMUNITY_JID, payload)
}

/// Publishes a meeting: an event that asks for a room of its own.
pub(super) async fn schedule(client: &mut WsXmppClient, item_id: &str, attendees: &[&str]) -> Iq {
    let draft = Draft {
        summary: "Planning",
        attendees,
        dedicated: true,
        room: None,
    };
    publish(client, item_id, &draft).await
}

/// The stored `<vevent/>` of the event `item_id`, or `None`.
pub(super) async fn stored(client: &mut WsXmppClient, item_id: &str) -> Option<Element> {
    stored_calendar(client, item_id)
        .await?
        .get_child("vevent", NS_XCAL)
        .cloned()
}

/// The room a `<vevent/>` names.
pub(super) fn room_of(vevent: &Element) -> Option<String> {
    vevent
        .get_child("workspace", NS_EVENT_PLANNING)?
        .attr("room")
        .map(str::to_owned)
}

fn is_marked(vevent: &Element) -> bool {
    vevent.has_child("dedicated-room", NS_MEETING)
}

/// The room the server gave the stored event `item_id`.
pub(super) async fn meeting_room(client: &mut WsXmppClient, item_id: &str) -> String {
    let event = stored(client, item_id).await.expect("stored event");
    assert!(is_marked(&event), "the stored event keeps the marker");
    let room = room_of(&event).expect("the stored event names its room");
    assert!(
        room.starts_with("event-") && room.ends_with(&format!("@{MUC_DOMAIN}")),
        "a dedicated room is event-<uuid> at the MUC service: {room}"
    );
    room
}

pub(super) fn localpart(room: &str) -> &str {
    room.split('@').next().expect("room localpart")
}

/// The meeting columns of the channel row of `room`: event id, organiser,
/// archive due time, cancelled at, archived at. `None` without a meeting row.
pub(super) async fn meeting_row(server: &TestServer, room: &str) -> Option<Row> {
    server
        .sql_query(
            "SELECT meeting_event_id, meeting_organizer_jid, meeting_archive_due_ms, \
             meeting_cancelled_at_ms, archived_at_ms FROM channels \
             WHERE id = ? AND channel_type = 'meeting'",
            &sql_params![localpart(room)],
        )
        .await
        .into_iter()
        .next()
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

/// How many permission tuples are recorded for `room`.
pub(super) async fn permission_tuples(server: &TestServer, room: &str) -> i64 {
    server
        .sql_query(
            "SELECT COUNT(*) FROM permission_tuples WHERE object_id = ?",
            &sql_params![localpart(room)],
        )
        .await[0]
        .get_i64(0)
}

/// Asks to enter `room` as `nick`: the occupant's own presence, or the
/// error that refused it.
pub(super) async fn enter(client: &mut WsXmppClient, room: &str, nick: &str) -> Element {
    let occupant = format!("{room}/{nick}");
    let presence = Presence::new(PresenceType::None)
        .with_to(occupant.parse::<xmpp_parsers::jid::Jid>().expect("JID"))
        .with_payloads(vec![Element::builder("x", ns::MUC).build()]);
    send_stanza(client, presence).await;
    let frame = client
        .recv_matching(|frame| {
            parse_frame(frame).is_some_and(|stanza| {
                stanza.name() == "presence"
                    && stanza
                        .attr("from")
                        .is_some_and(|from| from == occupant || from == room)
            })
        })
        .await
        .expect("the join is answered");
    parse_frame(&frame).expect("presence")
}

/// The affiliation an occupant's own presence reports.
pub(super) fn affiliation(presence: &Element) -> Option<&str> {
    assert_ne!(presence.attr("type"), Some("error"), "{presence:?}");
    presence
        .get_child("x", ns::MUC_USER)?
        .get_child("item", ns::MUC_USER)?
        .attr("affiliation")
}

pub(super) fn refused(presence: &Element) -> bool {
    presence.attr("type") == Some("error")
}

/// A groupchat message to `room` holding `children`.
fn groupchat(room: &str, id: &str, children: impl IntoIterator<Item = Element>) -> Element {
    Element::builder("message", ns::DEFAULT_NS)
        .attr(attribute("to"), room)
        .attr(attribute("type"), "groupchat")
        .attr(attribute("id"), id)
        .append_all(children)
        .build()
}

pub(super) fn body(text: &str) -> Element {
    Element::builder("body", ns::DEFAULT_NS)
        .append(text)
        .build()
}

/// Sends a groupchat message and returns what came back under its id: its
/// reflection, or an error.
pub(super) async fn say(client: &mut WsXmppClient, room: &str, children: Vec<Element>) -> Element {
    let id = request_id("msg");
    send_stanza(client, groupchat(room, &id, children)).await;
    let frame = client
        .recv_matching(|frame| frame.contains(&id))
        .await
        .expect("the message is answered");
    parse_frame(&frame).expect("message")
}

/// Whether a refused message or presence carries the archived condition.
fn says_archived(stanza: &Element) -> bool {
    stanza.attr("type") == Some("error")
        && stanza
            .get_child("error", ns::DEFAULT_NS)
            .is_some_and(|error| {
                error.has_child("not-allowed", ns::XMPP_STANZAS)
                    && error.has_child("archived", NS_MEETING)
            })
}

/// Whether an IQ was refused with the archived condition.
fn refused_as_archived(answer: &Iq) -> bool {
    match answer {
        Iq::Error { error, .. } => {
            error.defined_condition == DefinedCondition::NotAllowed
                && error
                    .other
                    .as_ref()
                    .is_some_and(|other| other.is("archived", NS_MEETING))
        }
        _ => false,
    }
}

/// Subscribes `client` to the calendar.
async fn subscribe(client: &mut WsXmppClient, account: &str) {
    let answer = round_trip(
        client,
        set(
            &request_id("sub"),
            COMMUNITY_JID,
            pubsub_subscribe(EVENTS_NODE, account),
        ),
    )
    .await;
    assert!(is_result(&answer), "{answer:?}");
}

/// The next calendar notification about `item_id` that `client` receives.
async fn notification(client: &mut WsXmppClient, item_id: &str) -> Element {
    let frame = client
        .recv_matching(|frame| {
            frame.contains("http://jabber.org/protocol/pubsub#event") && frame.contains(item_id)
        })
        .await
        .expect("a calendar notification");
    parse_frame(&frame).expect("notification")
}

/// A planning object of the room's workspace.
fn planning_publish(item_id: &str, title: &str) -> Element {
    let item = Element::builder("item", NS_EVENT_PLANNING)
        .attr(attribute("id"), item_id)
        .attr(attribute("kind"), "decision")
        .append(
            Element::builder("title", NS_EVENT_PLANNING)
                .append(title)
                .build(),
        )
        .build();
    pubsub_publish(NS_EVENT_PLANNING, item_id, item)
}

/// The ids of the planning objects `client` reads in `room`.
async fn planning_items(client: &mut WsXmppClient, room: &str) -> Vec<String> {
    let request = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("items", NS_PUBSUB)
                .attr(attribute("node"), NS_EVENT_PLANNING)
                .build(),
        )
        .build();
    let answer = round_trip(client, get(&request_id("plan"), room, request)).await;
    result_payload(&answer)
        .and_then(|payload| payload.get_child("items", NS_PUBSUB))
        .map(|items| {
            items
                .children()
                .filter_map(|item| item.attr("id").map(str::to_owned))
                .collect()
        })
        .unwrap_or_else(|| panic!("the workspace is read: {answer:?}"))
}

/// Runs one sweep at `now_ms`.
pub(super) async fn sweep(server: &TestServer, now_ms: i64) -> MeetingSweepReport {
    server.sweep_meeting_rooms(now_ms).await
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Records a call in `room` that started at `started_at_ms` and, unless
/// `ended` is `None`, ended with that reason a second later.
async fn record_call(server: &TestServer, room: &str, started_at_ms: i64, ended: Option<&str>) {
    // A tenant has one accepting provider; the test server may have none.
    let provider = match server
        .sql_query("SELECT provider_id FROM call_sfu_providers LIMIT 1", &[])
        .await
        .first()
    {
        Some(row) => row.get_str(0).to_owned(),
        None => {
            server
                .sql_execute(
                    "INSERT INTO call_sfu_providers \
                     (provider_id, kind, ws_url, api_key, state, created_at_ms) \
                     VALUES ('meeting-suite', 'shared', 'wss://sfu.invalid/', 'key', 'accepting', 1)",
                    &[],
                )
                .await;
            "meeting-suite".to_owned()
        }
    };
    let binding = uuid::Uuid::new_v4().to_string();
    server
        .sql_execute(
            "INSERT INTO call_sfu_bindings \
             (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms) \
             VALUES (?, ?, ?, ?, ?)",
            &sql_params![
                binding.as_str(),
                room,
                provider.as_str(),
                started_at_ms,
                started_at_ms
            ],
        )
        .await;
    if let Some(reason) = ended {
        end_calls(server, room, started_at_ms + 1000, reason).await;
    }
}

async fn end_calls(server: &TestServer, room: &str, ended_at_ms: i64, reason: &str) {
    server
        .sql_execute(
            "UPDATE call_sfu_bindings SET ended_at_ms = ?, end_reason = ? \
             WHERE call_id = ? AND ended_at_ms IS NULL",
            &sql_params![ended_at_ms, reason, room],
        )
        .await;
}

#[tokio::test]
async fn an_event_names_only_a_room_of_its_own_muc_service() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;

    let elsewhere = event_id();
    let draft = Draft {
        summary: "Elsewhere",
        room: Some("standup@muc.elsewhere.example"),
        ..Draft::default()
    };
    let answer = publish(&mut people.bob, &elsewhere, &draft).await;
    assert!(
        is_error(&answer, DefinedCondition::NotAcceptable),
        "a room on another domain is refused: {answer:?}"
    );
    assert!(stored(&mut people.bob, &elsewhere).await.is_none());

    let here = event_id();
    let room = format!("standup@{MUC_DOMAIN}");
    let draft = Draft {
        summary: "Here",
        room: Some(&room),
        ..Draft::default()
    };
    let answer = publish(&mut people.bob, &here, &draft).await;
    assert!(is_result(&answer), "{answer:?}");
    let event = stored(&mut people.bob, &here).await.expect("stored event");
    assert_eq!(room_of(&event).as_deref(), Some(room.as_str()));
    assert!(
        !is_marked(&event),
        "naming a room asks for no dedicated one"
    );
    assert!(meeting_row(&people.server, &room).await.is_none());
}

#[tokio::test]
async fn a_marked_event_gets_a_room_of_its_own() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    subscribe(&mut people.carol, "carol@localhost").await;
    let id = event_id();

    // The client names a room itself; the room is the server's to name.
    let draft = Draft {
        summary: "Planning",
        attendees: &["carol@localhost", "erin@elsewhere.example"],
        dedicated: true,
        room: Some("spoof@muc.localhost"),
    };
    let answer = publish(&mut people.bob, &id, &draft).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut people.bob, &id).await;

    // Subscribers are told of the event as stored, with its room.
    let told = notification(&mut people.carol, &id).await;
    let told = String::from(&told);
    assert!(
        told.contains(&room),
        "the notification names the room: {told}"
    );
    assert!(told.contains("dedicated-room"), "{told}");
    assert!(!told.contains("spoof@"), "{told}");

    let row = meeting_row(&people.server, &room)
        .await
        .expect("a channel row of type meeting");
    assert_eq!(row.get_str(0), id);
    assert_eq!(row.get_str(1), "bob@localhost");
    assert!(row.get_i64_opt(2).is_some(), "an archive due time is set");
    assert!(row.is_null(3) && row.is_null(4));

    // The community service and the room say they do meetings; the room is
    // described to those a join would admit, before anyone enters it.
    let service = disco_info_query(&mut people.dave, COMMUNITY_JID, "disco-community")
        .await
        .expect("community disco#info");
    assert!(service.contains(NS_MEETING), "{service}");
    let described = disco_info_query(&mut people.carol, &room, "disco-member")
        .await
        .expect("room disco#info");
    assert!(described.contains(NS_MEETING), "{described}");
    assert!(described.contains(ROOMINFO_ARCHIVED_FIELD), "{described}");
    let hidden = disco_info_query(&mut people.dave, &room, "disco-outsider")
        .await
        .expect("room disco#info");
    assert!(hidden.contains("item-not-found"), "{hidden}");

    let bob = enter(&mut people.bob, &room, "bob").await;
    assert_eq!(affiliation(&bob), Some("owner"), "the organiser owns it");
    let admin = enter(&mut people.admin, &room, "admin").await;
    assert_eq!(
        affiliation(&admin),
        Some("owner"),
        "a community owner is admitted as owner without being invited"
    );
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"), "a local attendee");
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert!(refused(&dave), "a member who was not invited: {dave:?}");

    // Publishing the event again changes nothing about its room, and an
    // attendee added by an edit becomes a member.
    let answer = schedule(&mut people.bob, &id, &["carol@localhost"]).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);
    let answer = schedule(&mut people.bob, &id, &["carol@localhost", "dave@localhost"]).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(meeting_room(&mut people.dave, &id).await, room);
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert_eq!(affiliation(&dave), Some("member"), "{dave:?}");

    assert_eq!(
        audit_count(&people.server, "meeting_scheduled", &id).await,
        1
    );
    assert_eq!(audit_count(&people.server, "meeting_edited", &id).await, 2);
    assert_eq!(
        audit_count(&people.server, "meeting_room_created", &id).await,
        1
    );
}

#[tokio::test]
async fn cancelling_removes_a_room_nobody_used() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    subscribe(&mut people.dave, "dave@localhost").await;
    let id = event_id();
    assert!(is_result(
        &schedule(&mut people.bob, &id, &["carol@localhost"]).await
    ));
    let room = meeting_room(&mut people.bob, &id).await;
    notification(&mut people.dave, &id).await;
    // Entering a room is not using it.
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"));
    assert!(
        permission_tuples(&people.server, &room).await >= 2,
        "owner and member tuples"
    );

    let cancel = retract(&mut people.bob, &id).await;
    assert!(is_result(&cancel), "{cancel:?}");

    // Subscribers are told the event is gone.
    let told = String::from(&notification(&mut people.dave, &id).await);
    assert!(told.contains("<retract"), "{told}");

    assert!(meeting_row(&people.server, &room).await.is_none());
    assert_eq!(
        permission_tuples(&people.server, &room).await,
        0,
        "no tuple is left"
    );
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert!(refused(&dave), "the room is gone: {dave:?}");
    assert_eq!(
        audit_count(&people.server, "meeting_cancelled", &id).await,
        1
    );
    assert_eq!(
        audit_count(&people.server, "meeting_room_removed", &id).await,
        1
    );

    // The same event id, scheduled again, is a new event with a new room.
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    assert_ne!(meeting_room(&mut people.bob, &id).await, room);
}

#[tokio::test]
async fn cancelling_keeps_a_used_room_until_it_is_archived() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let (talked, called, rang) = (event_id(), event_id(), event_id());
    for id in [&talked, &called, &rang] {
        assert!(is_result(&schedule(&mut people.bob, id, &[]).await));
    }
    let talked_room = meeting_room(&mut people.bob, &talked).await;
    let called_room = meeting_room(&mut people.bob, &called).await;
    let rang_room = meeting_room(&mut people.bob, &rang).await;

    // One room has a message in its archive, one had a call, and in one a
    // call was started that nobody answered.
    enter(&mut people.bob, &talked_room, "bob").await;
    let reflected = say(&mut people.bob, &talked_room, vec![body("minutes")]).await;
    assert_ne!(reflected.attr("type"), Some("error"), "{reflected:?}");
    let before = now_ms();
    record_call(&people.server, &called_room, before, Some("completed")).await;
    record_call(&people.server, &rang_room, before, Some("cancelled")).await;

    for id in [&talked, &called, &rang] {
        let cancel = retract(&mut people.bob, id).await;
        assert!(is_result(&cancel), "{cancel:?}");
    }

    for room in [&talked_room, &called_room] {
        let row = meeting_row(&people.server, room)
            .await
            .expect("a used room is kept");
        let cancelled_at = row.get_i64_opt(3).expect("marked cancelled");
        assert!(cancelled_at >= before);
        // The event never took place, so the 30 days count from the cancel.
        assert_eq!(row.get_i64_opt(2), Some(cancelled_at + 30 * DAY_MS));
        assert!(row.is_null(4), "not archived yet");
    }
    assert!(
        meeting_row(&people.server, &rang_room).await.is_none(),
        "an unanswered call is not use"
    );
    assert_eq!(
        audit_count(&people.server, "meeting_room_removed", &rang).await,
        1
    );
    assert_eq!(
        audit_count(&people.server, "meeting_room_removed", &talked).await,
        0
    );

    // The kept room still opens, and a new event under the old id does not
    // get it back.
    let carol = enter(&mut people.admin, &talked_room, "admin").await;
    assert_eq!(affiliation(&carol), Some("owner"));
    assert!(is_result(&schedule(&mut people.bob, &talked, &[]).await));
    let fresh = meeting_room(&mut people.bob, &talked).await;
    assert_ne!(fresh, talked_room);
    assert!(meeting_row(&people.server, &talked_room).await.is_some());

    // Once due, the cancelled room is archived.
    let report = sweep(&people.server, now_ms() + 31 * DAY_MS).await;
    assert_eq!(report.archived, 2, "{report:?}");
    let row = meeting_row(&people.server, &talked_room)
        .await
        .expect("row");
    assert!(row.get_i64_opt(4).is_some());
    assert!(
        meeting_row(&people.server, &fresh)
            .await
            .expect("row")
            .is_null(4),
        "the new event's room is not due"
    );
}

#[tokio::test]
async fn the_owners_and_admins_of_a_meeting_room_cancel_its_event() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(
        &schedule(&mut people.bob, &id, &["carol@localhost", "dave@localhost"]).await
    ));
    let room = meeting_room(&mut people.bob, &id).await;
    enter(&mut people.bob, &room, "bob").await;
    let grant = Element::builder("query", NS_MUC_ADMIN)
        .append(
            Element::builder("item", NS_MUC_ADMIN)
                .attr(attribute("jid"), "carol@localhost")
                .attr(attribute("affiliation"), "admin")
                .build(),
        )
        .build();
    let granted = round_trip(&mut people.bob, set(&request_id("aff"), &room, grant)).await;
    assert!(is_result(&granted), "{granted:?}");

    let edit = schedule(&mut people.carol, &id, &[]).await;
    assert!(
        is_error(&edit, DefinedCondition::Forbidden),
        "a room admin does not edit the event: {edit:?}"
    );
    let cancel = retract(&mut people.dave, &id).await;
    assert!(
        is_error(&cancel, DefinedCondition::Forbidden),
        "a member does not cancel: {cancel:?}"
    );
    let cancel = retract(&mut people.carol, &id).await;
    assert!(is_result(&cancel), "the room's admin cancels: {cancel:?}");
    assert!(stored(&mut people.bob, &id).await.is_none());
    assert!(meeting_row(&people.server, &room).await.is_none());
}

#[tokio::test]
async fn a_meeting_room_is_removed_only_by_cancelling_its_event() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let room = meeting_room(&mut people.bob, &id).await;
    enter(&mut people.bob, &room, "bob").await;

    let destroy = Element::builder("query", NS_MUC_OWNER)
        .append(Element::builder("destroy", NS_MUC_OWNER).build())
        .build();
    let answer = round_trip(&mut people.bob, set(&request_id("destroy"), &room, destroy)).await;
    assert!(
        is_error(&answer, DefinedCondition::NotAllowed),
        "the owner's destroy is refused: {answer:?}"
    );
    let Iq::Error { error, .. } = &answer else {
        unreachable!("checked above");
    };
    assert!(
        error
            .texts
            .values()
            .any(|text| text.contains("Cancel the event")),
        "the refusal says what to do: {error:?}"
    );

    let answer = admin_command(
        &mut people.admin,
        "urn:waddle:admin:channels:delete:0",
        &[("channel_jid", &room), ("confirm", "yes")],
    )
    .await;
    assert!(
        is_error(&answer, DefinedCondition::NotAllowed),
        "the admin console's delete is refused: {answer:?}"
    );

    assert!(meeting_row(&people.server, &room).await.is_some());
    let admin = enter(&mut people.admin, &room, "admin").await;
    assert_eq!(
        affiliation(&admin),
        Some("owner"),
        "the room is still there"
    );
}

#[tokio::test]
async fn an_organiser_has_at_most_fifty_open_meeting_rooms() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let first = event_id();
    assert!(is_result(&schedule(&mut people.bob, &first, &[]).await));
    let room = meeting_room(&mut people.bob, &first).await;
    // Forty-nine more rooms of Bob's, as their rows.
    for _ in 0..49 {
        let copy = format!("event-{}", uuid::Uuid::new_v4());
        people
            .server
            .sql_execute(
                "INSERT INTO channels (tenant_id, id, name, channel_type, position, is_default, \
                 pin_permission, members_only, public_room, created_at, updated_at, \
                 meeting_event_id, meeting_organizer_jid) \
                 SELECT tenant_id, ?, name, channel_type, position, is_default, pin_permission, \
                 members_only, public_room, created_at, updated_at, ?, meeting_organizer_jid \
                 FROM channels WHERE id = ?",
                &sql_params![copy.as_str(), event_id(), localpart(&room)],
            )
            .await;
    }

    let over = event_id();
    let answer = schedule(&mut people.bob, &over, &[]).await;
    assert!(
        is_error(&answer, DefinedCondition::ResourceConstraint),
        "the fifty-first room is refused: {answer:?}"
    );
    assert!(stored(&mut people.bob, &over).await.is_none());

    // The limit is checked where the room is created, so the sweep keeps it
    // too for a marked event that reached the calendar some other way.
    let raced = event_id();
    let marked = Draft {
        summary: "Raced",
        dedicated: true,
        ..Draft::default()
    };
    store_item(&people.server, &raced, Some("bob@localhost"), &marked).await;
    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.provisioned, 0, "{report:?}");
    assert_eq!(rooms_of_event(&people.server, &raced).await, 0);
    people
        .server
        .sql_execute(
            "DELETE FROM pubsub_items WHERE item_id = ?",
            &sql_params![raced.as_str()],
        )
        .await;

    // The limit is the organiser's own, and on rooms: Bob still schedules an
    // event without one, and Carol a meeting.
    let plain = Draft {
        summary: "No room",
        ..Draft::default()
    };
    assert!(is_result(
        &publish(&mut people.bob, &event_id(), &plain).await
    ));
    assert!(is_result(
        &schedule(&mut people.carol, &event_id(), &[]).await
    ));
    // Cancelling one frees a place.
    assert!(is_result(&retract(&mut people.bob, &first).await));
    assert!(is_result(&schedule(&mut people.bob, &over, &[]).await));
}

/// A Muji `session-initiate` for a call in `room`.
fn join_call(client: &WsXmppClient, room: &str) -> Element {
    let initiator = client.full_jid.clone().expect("bound");
    Element::builder("jingle", NS_JINGLE)
        .attr(attribute("action"), "session-initiate")
        .attr(attribute("initiator"), initiator)
        .attr(attribute("sid"), request_id("sid"))
        .append(
            Element::builder("muji", NS_MUJI)
                .attr(attribute("room"), room)
                .build(),
        )
        .append(
            Element::builder("content", NS_JINGLE)
                .attr(attribute("creator"), "initiator")
                .attr(attribute("name"), "audio")
                .append(
                    Element::builder("description", NS_JINGLE_RTP)
                        .attr(attribute("media"), "audio")
                        .build(),
                )
                .append(Element::builder("transport", NS_LIVEKIT).build())
                .build(),
        )
        .build()
}

/// The message bodies `client` reads from the archive of `room`.
pub(super) async fn archive_of(client: &mut WsXmppClient, room: &str) -> String {
    let id = request_id("mam");
    let query = Element::builder("query", NS_MAM)
        .attr(attribute("queryid"), id.as_str())
        .build();
    send_iq(client, set(&id, room, query)).await;
    client
        .recv_until(|frame| {
            parse_frame(frame).is_some_and(|stanza| {
                stanza.name() == "iq" && stanza.attr("id") == Some(id.as_str())
            })
        })
        .await
        .expect("the archive query is answered")
        .concat()
}

/// What an archived room refuses and what it still does, for an occupant.
async fn assert_closed_but_readable(owner: &mut WsXmppClient, room: &str) {
    let message = say(owner, room, vec![body("too late")]).await;
    assert!(says_archived(&message), "a message: {message:?}");
    let pin = Element::builder("pinned", NS_PIN)
        .attr(attribute("target"), "some-stanza-id")
        .build();
    let pinned = say(owner, room, vec![pin]).await;
    assert!(says_archived(&pinned), "a pin: {pinned:?}");
    let call = join_call(owner, room);
    let calls = format!("calls.{DOMAIN}");
    let answer = round_trip(owner, set(&request_id("muji"), &calls, call)).await;
    assert!(refused_as_archived(&answer), "joining a call: {answer:?}");
    let answer = round_trip(
        owner,
        set(
            &request_id("plan"),
            room,
            planning_publish("late", "Too late"),
        ),
    )
    .await;
    assert!(
        refused_as_archived(&answer),
        "a planning object: {answer:?}"
    );

    assert_eq!(planning_items(owner, room).await, ["agreed"]);
    let archive = archive_of(owner, room).await;
    assert!(
        archive.contains("minutes"),
        "the history is read: {archive}"
    );
    assert!(!archive.contains("too late"), "{archive}");
    let info = disco_info_query(owner, room, &request_id("disco"))
        .await
        .expect("room disco#info");
    let info = parse_frame(&info).expect("disco#info");
    let archived = info
        .get_child("query", ns::DISCO_INFO)
        .into_iter()
        .flat_map(|query| query.children())
        .filter(|form| form.is("x", ns::DATA_FORMS))
        .flat_map(|form| form.children())
        .find(|field| field.attr("var") == Some(ROOMINFO_ARCHIVED_FIELD))
        .and_then(|field| field.get_child("value", ns::DATA_FORMS))
        .map(Element::text);
    assert_eq!(archived.as_deref(), Some("1"), "the room says so: {info:?}");
}

#[tokio::test]
async fn the_sweep_archives_a_room_that_is_due_and_it_stays_readable() {
    let _guard = TEST_SERIAL.lock().await;
    let db_dir = tempfile::tempdir().expect("temp db dir");
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        db_dir.path().join("waddle.db").display()
    );
    let mut people = people_on(TestServer::start_persistent_with_extra_accounts(
        &database_url,
        &ACCOUNTS,
    ))
    .await;
    let id = event_id();
    assert!(is_result(
        &schedule(&mut people.bob, &id, &["carol@localhost"]).await
    ));
    let room = meeting_room(&mut people.bob, &id).await;
    let row = meeting_row(&people.server, &room).await.expect("row");
    // 2030-06-05T20:00:00Z, the end of the event, and 30 days.
    assert_eq!(row.get_i64_opt(2), Some(1_906_920_000_000 + 30 * DAY_MS));

    enter(&mut people.bob, &room, "bob").await;
    let reflected = say(&mut people.bob, &room, vec![body("minutes")]).await;
    assert_ne!(reflected.attr("type"), Some("error"), "{reflected:?}");
    let planned = round_trip(
        &mut people.bob,
        set(
            &request_id("plan"),
            &room,
            planning_publish("agreed", "Ship it"),
        ),
    )
    .await;
    assert!(is_result(&planned), "{planned:?}");

    // Not before it is due, and not while a call is in progress.
    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.archived, 0, "{report:?}");
    record_call(&people.server, &room, LONG_AFTER_THE_EVENT_MS - 1000, None).await;
    let report = sweep(&people.server, LONG_AFTER_THE_EVENT_MS).await;
    assert_eq!(report.archived, 0, "a call is in progress: {report:?}");
    let open = say(&mut people.bob, &room, vec![body("still talking")]).await;
    assert_ne!(open.attr("type"), Some("error"), "{open:?}");

    end_calls(&people.server, &room, LONG_AFTER_THE_EVENT_MS, "completed").await;
    let report = sweep(&people.server, LONG_AFTER_THE_EVENT_MS + 1).await;
    assert_eq!(report.archived, 1, "{report:?}");
    let row = meeting_row(&people.server, &room).await.expect("row");
    assert_eq!(row.get_i64_opt(4), Some(LONG_AFTER_THE_EVENT_MS + 1));
    assert_eq!(
        audit_count(&people.server, "meeting_room_archived", &id).await,
        1
    );
    let again = sweep(&people.server, LONG_AFTER_THE_EVENT_MS + 2).await;
    assert_eq!(again.archived, 0, "archived once: {again:?}");

    // The loaded room is closed to new activity; joining and reading work.
    assert_closed_but_readable(&mut people.bob, &room).await;
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"), "a member still enters");

    // The event may still be edited; its room stays archived.
    assert!(is_result(
        &schedule(&mut people.bob, &id, &["carol@localhost"]).await
    ));
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);

    // Archived is on the room's row: it survives a restart.
    drop(people);
    let mut people = people_on(TestServer::start_persistent_with_extra_accounts(
        &database_url,
        &ACCOUNTS,
    ))
    .await;
    let bob = enter(&mut people.bob, &room, "bob").await;
    assert_eq!(affiliation(&bob), Some("owner"));
    assert_closed_but_readable(&mut people.bob, &room).await;
}

#[tokio::test]
async fn the_sweep_finishes_what_a_publish_or_cancel_left_undone() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    subscribe(&mut people.carol, "carol@localhost").await;

    // A cancel that deleted the event but never reached its room.
    let orphaned = event_id();
    assert!(is_result(&schedule(&mut people.bob, &orphaned, &[]).await));
    let orphan = meeting_room(&mut people.bob, &orphaned).await;
    notification(&mut people.carol, &orphaned).await;
    // A publish that stored a marked event but never gave it a room.
    let roomless = event_id();
    assert!(is_result(
        &schedule(&mut people.bob, &roomless, &["carol@localhost"]).await
    ));
    let lost = meeting_room(&mut people.bob, &roomless).await;
    notification(&mut people.carol, &roomless).await;
    people
        .server
        .sql_execute(
            "DELETE FROM pubsub_items WHERE node_name = ? AND item_id = ?",
            &sql_params![EVENTS_NODE, orphaned.as_str()],
        )
        .await;
    people
        .server
        .sql_execute(
            "DELETE FROM channels WHERE id = ?",
            &sql_params![localpart(&lost)],
        )
        .await;

    let now = now_ms();
    let report = sweep(&people.server, now).await;
    assert_eq!(report.provisioned, 1, "{report:?}");
    assert_eq!(
        report.cancelled, 0,
        "an event missing for a moment may be a publish in flight: {report:?}"
    );
    let given = meeting_room(&mut people.bob, &roomless).await;
    assert_ne!(given, lost);
    assert!(meeting_row(&people.server, &given).await.is_some());
    let told = String::from(&notification(&mut people.carol, &roomless).await);
    assert!(told.contains(&given), "subscribers learn the room: {told}");
    let carol = enter(&mut people.carol, &given, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"), "attendees are invited");

    assert!(meeting_row(&people.server, &orphan).await.is_some());
    let report = sweep(&people.server, now + 6 * 60 * 1000).await;
    assert_eq!(report.cancelled, 1, "{report:?}");
    assert_eq!(report.provisioned, 0, "{report:?}");
    assert!(
        meeting_row(&people.server, &orphan).await.is_none(),
        "the unused room of a missing event is removed"
    );
    assert!(meeting_row(&people.server, &given).await.is_some());
}

/// Writes `draft` as the stored payload of the calendar item `item_id`,
/// published by `publisher`, behind the server's back.
pub(super) async fn store_item(
    server: &TestServer,
    item_id: &str,
    publisher: Option<&str>,
    draft: &Draft<'_>,
) {
    let payload = String::from(&vcalendar([vevent(item_id, draft)]));
    let publisher = publisher.map_or(ws_common::sql::SqlValue::NULL, Into::into);
    let params = sql_params![payload.as_str(), publisher, EVENTS_NODE, item_id];
    let updated = server
        .sql_execute(
            "UPDATE pubsub_items SET payload_xml = ?, publisher_jid = ? \
             WHERE node_name = ? AND item_id = ?",
            &params,
        )
        .await;
    if updated == 0 {
        server
            .sql_execute(
                "INSERT INTO pubsub_items \
                 (payload_xml, publisher_jid, node_name, item_id, owner_jid, published_at_ms) \
                 VALUES (?, ?, ?, ?, 'community.localhost', 1)",
                &params,
            )
            .await;
    }
}

/// How many meeting rooms, cancelled or not, the event `item_id` has had.
async fn rooms_of_event(server: &TestServer, item_id: &str) -> i64 {
    server
        .sql_query(
            "SELECT COUNT(*) FROM channels WHERE meeting_event_id = ?",
            &sql_params![item_id],
        )
        .await[0]
        .get_i64(0)
}

/// A reply (`<uid>-rsvp-<localpart>`) is written by the attendee it names,
/// not by an organiser: it is never an event, whatever it carries.
#[tokio::test]
async fn a_reply_never_gets_a_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let reply_id = format!("{id}-rsvp-carol");
    let marked = Draft {
        summary: "Smuggled",
        attendees: &["dave@localhost"],
        dedicated: true,
        room: None,
    };

    // A reply is one <vevent/>: a second one would be read as an event.
    let reply = Element::builder("vevent", NS_XCAL)
        .append(property("uid", &id))
        .append(
            Element::builder("attendee", NS_XCAL)
                .attr(attribute("partstat"), "ACCEPTED")
                .append("xmpp:carol@localhost")
                .build(),
        )
        .build();
    let smuggled = pubsub_publish(
        EVENTS_NODE,
        &reply_id,
        vcalendar([reply.clone(), vevent(&reply_id, &marked)]),
    );
    let answer = round_trip(
        &mut people.carol,
        set(&request_id("pub"), COMMUNITY_JID, smuggled),
    )
    .await;
    assert!(
        is_error(&answer, DefinedCondition::Forbidden),
        "a reply with two vevents: {answer:?}"
    );
    let honest = pubsub_publish(EVENTS_NODE, &reply_id, vcalendar([reply]));
    let answer = round_trip(
        &mut people.carol,
        set(&request_id("pub"), COMMUNITY_JID, honest),
    )
    .await;
    assert!(is_result(&answer), "a reply of one vevent: {answer:?}");

    // However a marked reply-shaped item, or a marked item nobody
    // organises, came to be stored, the sweep gives it no room.
    let orphan = event_id();
    store_item(&people.server, &reply_id, Some("carol@localhost"), &marked).await;
    store_item(&people.server, &orphan, None, &marked).await;
    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.provisioned, 0, "{report:?}");
    assert_eq!(rooms_of_event(&people.server, &reply_id).await, 0);
    assert_eq!(rooms_of_event(&people.server, &orphan).await, 0);
}

/// A cancel deletes the event before it settles the room. Whoever publishes
/// the freed id in between has a new event: it must not get the old room.
#[tokio::test]
async fn a_new_event_under_a_cancelled_id_does_not_adopt_the_old_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let old = cancelled_with_its_room_left_live(&mut people, &id).await;

    let answer = schedule(&mut people.carol, &id, &["dave@localhost"]).await;
    assert!(is_result(&answer), "{answer:?}");
    let new = meeting_room(&mut people.carol, &id).await;
    assert_ne!(new, old, "the new event has a room of its own");
    let row = meeting_row(&people.server, &new).await.expect("row");
    assert_eq!(row.get_str(1), "carol@localhost");
    let row = meeting_row(&people.server, &old).await.expect("old row");
    assert_eq!(row.get_str(1), "bob@localhost");
    assert!(
        row.get_i64_opt(3).is_some(),
        "the old room was settled by the cancel rule"
    );

    // The newcomers got nothing in the old room, and their own instead.
    for (client, nick) in [(&mut people.carol, "carol"), (&mut people.dave, "dave")] {
        let presence = enter(client, &old, nick).await;
        assert!(refused(&presence), "{nick} in the old room: {presence:?}");
    }
    let dave = enter(&mut people.dave, &new, "dave").await;
    assert_eq!(affiliation(&dave), Some("member"));
    let bob = enter(&mut people.bob, &new, "bob").await;
    assert!(refused(&bob), "the old organiser in the new room: {bob:?}");
}

/// Provisioning that stopped after the row was written (no owner, no
/// members, no stamp) is finished by the sweep.
#[tokio::test]
async fn the_sweep_finishes_a_provisioning_that_stopped_after_the_row() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let attendees = ["carol@localhost"];
    assert!(is_result(&schedule(&mut people.bob, &id, &attendees).await));
    let room = meeting_room(&mut people.bob, &id).await;
    people
        .server
        .sql_execute(
            "DELETE FROM permission_tuples WHERE object_id = ?",
            &sql_params![localpart(&room)],
        )
        .await;
    let unstamped = Draft {
        summary: "Planning",
        attendees: &attendees,
        dedicated: true,
        room: None,
    };
    store_item(&people.server, &id, Some("bob@localhost"), &unstamped).await;
    assert!(room_of(&stored(&mut people.bob, &id).await.expect("event")).is_none());

    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.provisioned, 1, "{report:?}");
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);
    assert_eq!(rooms_of_event(&people.server, &id).await, 1);
    let bob = enter(&mut people.bob, &room, "bob").await;
    assert_eq!(affiliation(&bob), Some("owner"), "the organiser owns it");
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"), "attendees are invited");
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert!(refused(&dave), "{dave:?}");

    // Nothing is left to finish.
    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.provisioned, 0, "{report:?}");
}

/// The type, membership and visibility columns of the channel row of `room`,
/// and whether it has a password.
async fn channel_shape(server: &TestServer, room: &str) -> (String, i64, i64, bool) {
    let rows = server
        .sql_query(
            "SELECT channel_type, members_only, public_room, room_secret_hash IS NOT NULL \
             FROM channels WHERE id = ?",
            &sql_params![localpart(room)],
        )
        .await;
    let row = rows.first().expect("channel row");
    (
        row.get_str(0).to_owned(),
        row.get_i64(1),
        row.get_i64(2),
        row.get_i64(3) != 0,
    )
}

/// A data-form field of a room configuration form.
fn config_field(var: &str, value: &str) -> Element {
    Element::builder("field", ns::DATA_FORMS)
        .attr(attribute("var"), var)
        .append(
            Element::builder("value", ns::DATA_FORMS)
                .append(value)
                .build(),
        )
        .build()
}

#[tokio::test]
async fn no_form_makes_a_meeting_room_anything_else() {
    const UPDATE: &str = "urn:waddle:admin:channels:update:0";
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(
        &schedule(&mut people.bob, &id, &["carol@localhost"]).await
    ));
    let room = meeting_room(&mut people.bob, &id).await;
    enter(&mut people.bob, &room, "bob").await;
    let closed = ("meeting".to_owned(), 1, 0, false);

    let retype = admin_command(
        &mut people.admin,
        UPDATE,
        &[("channel_jid", &room), ("channel_type", "text")],
    )
    .await;
    assert!(
        is_error(&retype, DefinedCondition::NotAllowed),
        "the admin console does not change its type: {retype:?}"
    );
    let created = admin_command(
        &mut people.admin,
        "urn:waddle:admin:channels:create:0",
        &[("name", "standup")],
    )
    .await;
    assert!(is_result(&created), "{created:?}");
    let standup = command_field(&created, "channel_jid").expect("channel_jid in the answer");
    let retype = admin_command(
        &mut people.admin,
        UPDATE,
        &[("channel_jid", &standup), ("channel_type", "meeting")],
    )
    .await;
    assert!(
        is_error(&retype, DefinedCondition::NotAllowed),
        "nor makes another channel a meeting room: {retype:?}"
    );
    let open = admin_command(
        &mut people.admin,
        UPDATE,
        &[
            ("channel_jid", &room),
            ("name", "Renamed"),
            // A form round-trip echoes the type it was shown.
            ("channel_type", "meeting"),
            ("members_only", "false"),
            ("is_public", "true"),
            ("password", "open-sesame"),
        ],
    )
    .await;
    assert!(is_result(&open), "a rename is allowed: {open:?}");
    assert_eq!(channel_shape(&people.server, &room).await, closed);
    let name = people
        .server
        .sql_query(
            "SELECT name FROM channels WHERE id = ?",
            &sql_params![localpart(&room)],
        )
        .await;
    assert_eq!(name[0].get_str(0), "Renamed");

    let form = Element::builder("x", ns::DATA_FORMS)
        .attr(attribute("type"), "submit")
        .append(config_field(
            "FORM_TYPE",
            "http://jabber.org/protocol/muc#roomconfig",
        ))
        .append(config_field("muc#roomconfig_membersonly", "0"))
        .append(config_field("muc#roomconfig_publicroom", "1"))
        .append(config_field("muc#roomconfig_passwordprotectedroom", "1"))
        .append(config_field("muc#roomconfig_roomsecret", "open-sesame"))
        .build();
    let query = Element::builder("query", NS_MUC_OWNER).append(form).build();
    let answer = round_trip(&mut people.bob, set(&request_id("cfg"), &room, query)).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(channel_shape(&people.server, &room).await, closed);

    // Still members-only, and without a password.
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert!(refused(&dave), "{dave:?}");
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"));
    assert!(meeting_row(&people.server, &room).await.is_some());
}

/// Schedules a meeting as Bob, uses its room, cancels it, and puts the row
/// back as the id's live room: a cancel whose room step never ran.
async fn cancelled_with_its_room_left_live(people: &mut People, id: &str) -> String {
    assert!(is_result(&schedule(&mut people.bob, id, &[]).await));
    let old = meeting_room(&mut people.bob, id).await;
    enter(&mut people.bob, &old, "bob").await;
    let reflected = say(&mut people.bob, &old, vec![body("private")]).await;
    assert_ne!(reflected.attr("type"), Some("error"), "{reflected:?}");
    assert!(is_result(&retract(&mut people.bob, id).await));
    let restored = people
        .server
        .sql_execute(
            "UPDATE channels SET meeting_cancelled_at_ms = NULL WHERE id = ?",
            &sql_params![localpart(&old)],
        )
        .await;
    assert_eq!(restored, 1);
    old
}

/// The organiser's own new event under the id they just cancelled is a new
/// event too: the old room is settled, not carried over.
#[tokio::test]
async fn the_same_organisers_new_event_under_a_cancelled_id_gets_a_new_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let old = cancelled_with_its_room_left_live(&mut people, &id).await;

    let answer = schedule(&mut people.bob, &id, &["carol@localhost"]).await;
    assert!(is_result(&answer), "{answer:?}");
    let new = meeting_room(&mut people.bob, &id).await;
    assert_ne!(new, old, "the new event has a room of its own");
    let row = meeting_row(&people.server, &old).await.expect("old row");
    assert!(
        row.get_i64_opt(3).is_some(),
        "the old room was settled by the cancel rule"
    );
    let carol = enter(&mut people.carol, &old, "carol").await;
    assert!(
        refused(&carol),
        "the new attendee in the old room: {carol:?}"
    );
    let carol = enter(&mut people.carol, &new, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"));
}

#[tokio::test]
async fn a_community_owners_edit_leaves_the_meeting_room_as_it_is() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let attendees = ["carol@localhost"];
    assert!(is_result(&schedule(&mut people.bob, &id, &attendees).await));
    let room = meeting_room(&mut people.bob, &id).await;
    let tuples = permission_tuples(&people.server, &room).await;

    let edit = Draft {
        summary: "Moved to Friday",
        attendees: &attendees,
        dedicated: true,
        room: None,
    };
    let answer = publish(&mut people.admin, &id, &edit).await;
    assert!(is_result(&answer), "an owner edits: {answer:?}");

    assert_eq!(meeting_room(&mut people.admin, &id).await, room);
    let row = meeting_row(&people.server, &room).await.expect("row");
    assert_eq!(row.get_str(1), "bob@localhost", "the organiser is kept");
    assert_eq!(rooms_of_event(&people.server, &id).await, 1);
    assert_eq!(
        permission_tuples(&people.server, &room).await,
        tuples,
        "the editor gets no tuple and nobody loses theirs"
    );
    let bob = enter(&mut people.bob, &room, "bob").await;
    assert_eq!(affiliation(&bob), Some("owner"));
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"));
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert!(refused(&dave), "{dave:?}");
}

/// A grant that failed leaves the event unstamped; this is that state, with
/// the owner and one attendee on record and another attendee left out.
#[tokio::test]
async fn the_sweep_admits_an_attendee_a_failed_grant_left_out() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let attendees = ["carol@localhost", "dave@localhost"];
    assert!(is_result(&schedule(&mut people.bob, &id, &attendees).await));
    let room = meeting_room(&mut people.bob, &id).await;
    let removed = people
        .server
        .sql_execute(
            "DELETE FROM permission_tuples WHERE object_id = ? AND subject_id = ?",
            &sql_params![localpart(&room), "dave@localhost"],
        )
        .await;
    assert_eq!(removed, 1);
    let unstamped = Draft {
        summary: "Planning",
        attendees: &attendees,
        dedicated: true,
        room: None,
    };
    store_item(&people.server, &id, Some("bob@localhost"), &unstamped).await;

    let report = sweep(&people.server, now_ms()).await;
    assert_eq!(report.provisioned, 1, "{report:?}");
    assert_eq!(meeting_room(&mut people.bob, &id).await, room);
    let dave = enter(&mut people.dave, &room, "dave").await;
    assert_eq!(affiliation(&dave), Some("member"), "{dave:?}");
    let carol = enter(&mut people.carol, &room, "carol").await;
    assert_eq!(affiliation(&carol), Some("member"));
}

/// A real call: Bob advertises Muji content in the room, which archives the
/// call's anchor there, and nobody ever connects to it.
#[tokio::test]
async fn cancelling_removes_a_room_whose_only_call_nobody_joined() {
    let _guard = TEST_SERIAL.lock().await;
    let (_sfu, server) = start_call_server(&ACCOUNTS).await;
    let mut people = people_on(server).await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let room = meeting_room(&mut people.bob, &id).await;
    enter(&mut people.bob, &room, "bob").await;

    let calling = Presence::new(PresenceType::None)
        .with_to(
            format!("{room}/bob")
                .parse::<xmpp_parsers::jid::Jid>()
                .expect("JID"),
        )
        .with_payloads(vec![
            Element::builder("x", ns::MUC).build(),
            Element::builder("muji", NS_MUJI)
                .append(
                    Element::builder("content", NS_MUJI)
                        .attr(attribute("creator"), "initiator")
                        .attr(attribute("name"), "audio")
                        .append(
                            Element::builder("description", NS_JINGLE_RTP)
                                .attr(attribute("media"), "audio")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        ]);
    send_stanza(&mut people.bob, calling).await;
    people
        .bob
        .recv_matching(|frame| {
            parse_frame(frame).is_some_and(|stanza| {
                stanza.name() == "message" && stanza.has_child("call-thread", NS_CALL_THREAD)
            })
        })
        .await
        .expect("the call's anchor is broadcast");
    let archived = people
        .server
        .sql_query(
            "SELECT from_jid FROM mam_messages WHERE room_jid = ?",
            &sql_params![room.as_str()],
        )
        .await;
    assert_eq!(archived.len(), 1, "the anchor is in the archive");
    assert_eq!(archived[0].get_str(0), room, "written by the room itself");

    assert!(is_result(&retract(&mut people.bob, &id).await));
    assert!(
        meeting_row(&people.server, &room).await.is_none(),
        "a call nobody joined is not use"
    );
}

/// A `<vevent/>` that changes one occurrence has no room of its own, on an
/// event with a dedicated room or without.
#[tokio::test]
async fn a_changed_occurrence_never_carries_a_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let created = admin_command(
        &mut people.admin,
        "urn:waddle:admin:channels:create:0",
        &[("name", "standup")],
    )
    .await;
    assert!(is_result(&created), "{created:?}");
    let channel = format!("standup@{MUC_DOMAIN}");
    let id = event_id();
    let master = Draft {
        summary: "Standup",
        room: Some(&channel),
        ..Draft::default()
    };
    let moved = Draft {
        summary: "Standup, moved",
        room: Some(&channel),
        dedicated: true,
        ..Draft::default()
    };
    let mut occurrence = vevent(&id, &moved);
    occurrence.append_child(date_time("recurrence-id", "2030-06-05T19:00:00Z"));
    let payload = pubsub_publish(
        EVENTS_NODE,
        &id,
        vcalendar([vevent(&id, &master), occurrence]),
    );
    let answer = round_trip(
        &mut people.bob,
        set(&request_id("pub"), COMMUNITY_JID, payload),
    )
    .await;
    assert!(is_result(&answer), "{answer:?}");

    let calendar = stored_calendar(&mut people.bob, &id).await.expect("stored");
    let vevents: Vec<&Element> = calendar
        .children()
        .filter(|child| child.is("vevent", NS_XCAL))
        .collect();
    assert_eq!(vevents.len(), 2);
    assert_eq!(room_of(vevents[0]).as_deref(), Some(channel.as_str()));
    assert!(!is_marked(vevents[0]));
    assert_eq!(room_of(vevents[1]), None, "{:?}", vevents[1]);
    assert!(!is_marked(vevents[1]), "{:?}", vevents[1]);
    assert_eq!(rooms_of_event(&people.server, &id).await, 0);
}

/// A community owner is an owner of every meeting room without a tuple, so
/// that the room is theirs only for as long as the community is.
#[tokio::test]
async fn configuring_a_meeting_room_records_no_owner() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let room = meeting_room(&mut people.bob, &id).await;
    let tuples = permission_tuples(&people.server, &room).await;
    let admin = enter(&mut people.admin, &room, "admin").await;
    assert_eq!(affiliation(&admin), Some("owner"));

    let form = Element::builder("x", ns::DATA_FORMS)
        .attr(attribute("type"), "submit")
        .append(config_field(
            "FORM_TYPE",
            "http://jabber.org/protocol/muc#roomconfig",
        ))
        .append(config_field("muc#roomconfig_roomname", "Renamed"))
        .build();
    let query = Element::builder("query", NS_MUC_OWNER).append(form).build();
    let answer = round_trip(&mut people.admin, set(&request_id("cfg"), &room, query)).await;
    assert!(is_result(&answer), "{answer:?}");

    assert_eq!(
        permission_tuples(&people.server, &room).await,
        tuples,
        "the community owner gets no tuple of their own"
    );
}

/// A member's publish over someone else's event is refused as that, before
/// the meeting rules say anything about what it carries.
#[tokio::test]
async fn publishing_over_anothers_event_is_forbidden_whatever_it_carries() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    let plain = Draft {
        summary: "Bob's",
        ..Draft::default()
    };
    assert!(is_result(&publish(&mut people.bob, &id, &plain).await));

    let elsewhere = Draft {
        summary: "Carol's",
        room: Some("standup@muc.elsewhere.example"),
        ..Draft::default()
    };
    let answer = publish(&mut people.carol, &id, &elsewhere).await;
    assert!(
        is_error(&answer, DefinedCondition::Forbidden),
        "not not-acceptable: {answer:?}"
    );
    let answer = schedule(&mut people.carol, &id, &[]).await;
    assert!(is_error(&answer, DefinedCondition::Forbidden), "{answer:?}");

    let event = stored(&mut people.bob, &id).await.expect("stored");
    assert!(!is_marked(&event));
    assert_eq!(rooms_of_event(&people.server, &id).await, 0);
}

/// The catalog knows a room is archived before an actor loaded on another
/// node is told; a call is refused on the catalog's word.
#[tokio::test]
async fn a_call_is_refused_in_a_room_only_the_catalog_knows_is_archived() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let room = meeting_room(&mut people.bob, &id).await;
    enter(&mut people.bob, &room, "bob").await;
    let archived = people
        .server
        .sql_execute(
            "UPDATE channels SET archived_at_ms = ? WHERE id = ?",
            &sql_params![now_ms(), localpart(&room)],
        )
        .await;
    assert_eq!(archived, 1);

    let call = join_call(&people.bob, &room);
    let calls = format!("calls.{DOMAIN}");
    let answer = round_trip(&mut people.bob, set(&request_id("muji"), &calls, call)).await;
    assert!(refused_as_archived(&answer), "{answer:?}");
}

/// Publishes `vevents` as the calendar item `id`.
async fn publish_vevents(client: &mut WsXmppClient, id: &str, vevents: Vec<Element>) -> Iq {
    let payload = pubsub_publish(EVENTS_NODE, id, vcalendar(vevents));
    round_trip(client, set(&request_id("pub"), COMMUNITY_JID, payload)).await
}

fn workspace(room: &str) -> Element {
    Element::builder("workspace", NS_EVENT_PLANNING)
        .attr(attribute("room"), room)
        .build()
}

/// A `<vevent/>` that changes the occurrence of 2030-06-05.
fn occurrence(uid: &str, draft: &Draft<'_>) -> Element {
    let mut changed = vevent(uid, draft);
    changed.append_child(date_time("recurrence-id", "2030-06-05T19:00:00Z"));
    changed
}

/// An edit the service cannot read as an event is refused, so it cannot be
/// stored without the room and the marker the service would have stamped.
#[tokio::test]
async fn an_edit_the_service_cannot_read_does_not_detach_the_room() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(is_result(&schedule(&mut people.bob, &id, &[]).await));
    let room = meeting_room(&mut people.bob, &id).await;
    let plain = Draft {
        summary: "Detached",
        ..Draft::default()
    };

    let mut no_room = vevent(&id, &plain);
    no_room.append_child(workspace("a@b@c"));
    let mut no_date = vevent(&id, &plain);
    no_date.append_child(property("recurrence-id", "invalid"));
    let two_rooms = {
        let mut event = vevent(&id, &plain);
        event.append_child(workspace(&room));
        event.append_child(workspace("standup@muc.elsewhere.example"));
        event
    };
    let edits = [
        ("a room that is no address", vec![no_room]),
        ("only a changed occurrence", vec![occurrence(&id, &plain)]),
        ("an occurrence date that is none", vec![no_date]),
        ("two rooms", vec![two_rooms]),
    ];
    for (what, vevents) in edits {
        let answer = publish_vevents(&mut people.bob, &id, vevents).await;
        assert!(
            is_error(&answer, DefinedCondition::BadRequest),
            "{what}: {answer:?}"
        );
        assert_eq!(meeting_room(&mut people.bob, &id).await, room, "{what}");
    }
    assert!(meeting_row(&people.server, &room).await.is_some());
}

/// Nor is a new event stored that way, with a room or a marker the rules
/// would have refused or dropped.
#[tokio::test]
async fn an_event_the_service_cannot_read_is_not_stored() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let elsewhere = Draft {
        summary: "Elsewhere",
        room: Some("standup@muc.elsewhere.example"),
        dedicated: true,
        ..Draft::default()
    };
    let local = format!("standup@{MUC_DOMAIN}");
    let here = Draft {
        summary: "Here",
        room: Some(&local),
        ..Draft::default()
    };

    let only_an_occurrence = event_id();
    let two_rooms = event_id();
    let mut event = vevent(&two_rooms, &here);
    event.append_child(workspace("standup@muc.elsewhere.example"));
    let attempts = [
        (
            &only_an_occurrence,
            vec![occurrence(&only_an_occurrence, &elsewhere)],
        ),
        (&two_rooms, vec![event]),
    ];
    for (id, vevents) in attempts {
        let answer = publish_vevents(&mut people.carol, id, vevents).await;
        assert!(
            is_error(&answer, DefinedCondition::BadRequest),
            "{answer:?}"
        );
        assert!(stored_calendar(&mut people.carol, id).await.is_none());
        assert_eq!(rooms_of_event(&people.server, id).await, 0);
    }
}
