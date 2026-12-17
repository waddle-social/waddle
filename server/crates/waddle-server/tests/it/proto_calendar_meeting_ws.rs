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

use tokio::sync::Mutex;
use waddle_xmpp::muc::admin::NS_MUC_ADMIN;
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp_core::event_planning::NODE_EVENT_PLANNING as NS_EVENT_PLANNING;
use waddle_xmpp_core::meeting::{NS_MEETING, ROOMINFO_ARCHIVED_FIELD};
use waddle_xmpp_core::xcal::{NS_XCAL, PUBSUB_NODE_EVENTS as EVENTS_NODE};
use ws_common::iq::{round_trip, send_iq, send_stanza};
use ws_common::sql::{MeetingSweepReport, Row};
use ws_common::stanza::{
    get, is_error, is_result, parse_frame, pubsub_publish, pubsub_retract, pubsub_subscribe,
    result_payload, set, NS_PUBSUB,
};
use ws_common::{disco_info_query, sql_params, TestServer, WsXmppClient};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::minidom::rxml::NcName;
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

/// The events of this suite take place on 2030-06-05, 19:00 to 20:00 UTC.
/// Their rooms are due to be archived 30 days after they end.
const LONG_AFTER_THE_EVENT_MS: i64 = 1_930_000_000_000; // 2031-02-27
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

struct People {
    server: TestServer,
    /// A community owner.
    admin: WsXmppClient,
    bob: WsXmppClient,
    carol: WsXmppClient,
    dave: WsXmppClient,
}

const ACCOUNTS: [(&str, &str); 3] = [
    ("bob", "bob-pw"),
    ("carol", "carol-pw"),
    ("dave", "dave-pw"),
];

async fn setup() -> People {
    people_on(TestServer::start_with_extra_accounts(&ACCOUNTS)).await
}

/// Everyone, signed in to `server`.
async fn people_on(server: TestServer) -> People {
    let admin_password = server.fixed_account_password().to_string();
    let connect = |user: &'static str, password: String| {
        let url = server.ws_url();
        async move {
            WsXmppClient::connect_and_auth(
                &url,
                DOMAIN,
                user,
                &password,
                &format!("{user}-{}", uuid::Uuid::new_v4()),
            )
            .await
            .expect("connect")
        }
    };
    let admin = connect("admin", admin_password).await;
    let bob = connect("bob", "bob-pw".to_owned()).await;
    let carol = connect("carol", "carol-pw".to_owned()).await;
    let dave = connect("dave", "dave-pw".to_owned()).await;
    People {
        server,
        admin,
        bob,
        carol,
        dave,
    }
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

/// An xCal property holding text.
fn property(name: &str, value: &str) -> Element {
    Element::builder(name, NS_XCAL).append(value).build()
}

/// An xCal property holding one `<date-time/>`.
fn date_time(name: &str, value: &str) -> Element {
    Element::builder(name, NS_XCAL)
        .append(property("date-time", value))
        .build()
}

/// A `<vcalendar/>` holding one `<vevent/>`.
fn vcalendar(vevent: Element) -> Element {
    Element::builder("vcalendar", NS_XCAL)
        .append(property("version", "2.0"))
        .append(vevent)
        .build()
}

/// What a client writes into an event.
#[derive(Default)]
struct Draft<'a> {
    summary: &'a str,
    /// Accounts to invite.
    attendees: &'a [&'a str],
    /// Whether the event asks for a room of its own.
    dedicated: bool,
    /// A room the client names itself.
    room: Option<&'a str>,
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

async fn publish(client: &mut WsXmppClient, item_id: &str, draft: &Draft<'_>) -> Iq {
    let payload = pubsub_publish(EVENTS_NODE, item_id, vcalendar(vevent(item_id, draft)));
    round_trip(client, set(&request_id("pub"), COMMUNITY_JID, payload)).await
}

/// Publishes a meeting: an event that asks for a room of its own.
async fn schedule(client: &mut WsXmppClient, item_id: &str, attendees: &[&str]) -> Iq {
    let draft = Draft {
        summary: "Planning",
        attendees,
        dedicated: true,
        room: None,
    };
    publish(client, item_id, &draft).await
}

async fn retract(client: &mut WsXmppClient, item_id: &str) -> Iq {
    let payload = pubsub_retract(EVENTS_NODE, item_id);
    round_trip(client, set(&request_id("ret"), COMMUNITY_JID, payload)).await
}

/// The stored `<vevent/>` of the event `item_id`, or `None`.
async fn stored(client: &mut WsXmppClient, item_id: &str) -> Option<Element> {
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
    result_payload(&answer)?
        .get_child("items", NS_PUBSUB)?
        .children()
        .filter(|item| item.is("item", NS_PUBSUB) && item.attr("id") == Some(item_id))
        .find_map(|item| item.get_child("vcalendar", NS_XCAL))?
        .get_child("vevent", NS_XCAL)
        .cloned()
}

/// The room a `<vevent/>` names.
fn room_of(vevent: &Element) -> Option<String> {
    vevent
        .get_child("workspace", NS_EVENT_PLANNING)?
        .attr("room")
        .map(str::to_owned)
}

fn is_marked(vevent: &Element) -> bool {
    vevent.has_child("dedicated-room", NS_MEETING)
}

/// The room the server gave the stored event `item_id`.
async fn meeting_room(client: &mut WsXmppClient, item_id: &str) -> String {
    let event = stored(client, item_id).await.expect("stored event");
    assert!(is_marked(&event), "the stored event keeps the marker");
    let room = room_of(&event).expect("the stored event names its room");
    assert!(
        room.starts_with("event-") && room.ends_with(&format!("@{MUC_DOMAIN}")),
        "a dedicated room is event-<uuid> at the MUC service: {room}"
    );
    room
}

fn localpart(room: &str) -> &str {
    room.split('@').next().expect("room localpart")
}

/// The meeting columns of the channel row of `room`: event id, organiser,
/// archive due time, cancelled at, archived at. `None` without a meeting row.
async fn meeting_row(server: &TestServer, room: &str) -> Option<Row> {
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
async fn permission_tuples(server: &TestServer, room: &str) -> i64 {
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
async fn enter(client: &mut WsXmppClient, room: &str, nick: &str) -> Element {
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
fn affiliation(presence: &Element) -> Option<&str> {
    assert_ne!(presence.attr("type"), Some("error"), "{presence:?}");
    presence
        .get_child("x", ns::MUC_USER)?
        .get_child("item", ns::MUC_USER)?
        .attr("affiliation")
}

fn refused(presence: &Element) -> bool {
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

fn body(text: &str) -> Element {
    Element::builder("body", ns::DEFAULT_NS)
        .append(text)
        .build()
}

/// Sends a groupchat message and returns what came back under its id: its
/// reflection, or an error.
async fn say(client: &mut WsXmppClient, room: &str, children: Vec<Element>) -> Element {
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

/// A data-form `<field/>` with one value.
fn form_field(var: &str, value: &str, hidden: bool) -> Element {
    let field = Element::builder("field", ns::DATA_FORMS).attr(attribute("var"), var);
    let field = if hidden {
        field.attr(attribute("type"), "hidden")
    } else {
        field
    };
    field
        .append(
            Element::builder("value", ns::DATA_FORMS)
                .append(value)
                .build(),
        )
        .build()
}

/// Runs the admin command `node` with the text fields `fields`.
async fn admin_command(client: &mut WsXmppClient, node: &str, fields: &[(&str, &str)]) -> Iq {
    let form = Element::builder("x", ns::DATA_FORMS)
        .attr(attribute("type"), "submit")
        .append(form_field("FORM_TYPE", node, true))
        .append_all(
            fields
                .iter()
                .map(|(var, value)| form_field(var, value, false)),
        )
        .build();
    let command = Element::builder("command", NS_COMMANDS)
        .attr(attribute("node"), node)
        .attr(attribute("action"), "execute")
        .append(form)
        .build();
    round_trip(client, set(&request_id("cmd"), DOMAIN, command)).await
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
async fn sweep(server: &TestServer, now_ms: i64) -> MeetingSweepReport {
    server.sweep_meeting_rooms(now_ms).await
}

fn now_ms() -> i64 {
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
async fn archive_of(client: &mut WsXmppClient, room: &str) -> String {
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
