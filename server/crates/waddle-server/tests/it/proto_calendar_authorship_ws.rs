//! Who may change a community event (#2932), over WebSocket.
//!
//! Any member the events node lets publish creates an event and becomes
//! its organiser. Editing it, cancelling one of its dates (both a
//! republish of the item) and cancelling it (a retract) are for the
//! organiser and for community owners. The organiser is the account that
//! created the item, whatever `<organizer/>` the client wrote.
//!
//! Requests are built as typed IQs and minidom elements and serialized at
//! the socket; replies are parsed back into typed IQs.

use waddle_ws_test_support as ws_common;

use jid::BareJid;
use tokio::sync::Mutex;
use waddle_server::pubsub::DatabasePubSubStorage;
use waddle_xmpp::pubsub::{PubSubItem, PubSubStorage};
use waddle_xmpp_core::xcal::{NS_XCAL, PUBSUB_NODE_EVENTS as EVENTS_NODE};
use ws_common::iq::round_trip;
use ws_common::stanza::{
    get, is_error, is_result, pubsub_publish, pubsub_retract, result_payload, set, NS_PUBSUB,
};
use ws_common::{TestServer, WsXmppClient};
use xmpp_parsers::iq::Iq;
use xmpp_parsers::minidom::rxml::NcName;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::stanza_error::DefinedCondition;

const DOMAIN: &str = "localhost";
const COMMUNITY_JID: &str = "community.localhost";

static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

struct People {
    _server: TestServer,
    /// A community owner.
    admin: WsXmppClient,
    bob: WsXmppClient,
    carol: WsXmppClient,
}

async fn setup() -> People {
    let server = TestServer::start_with_extra_accounts(&[("bob", "bob-pw"), ("carol", "carol-pw")]);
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
    People {
        _server: server,
        admin,
        bob,
        carol,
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

/// A `<vcalendar/>` holding `vevents`.
fn vcalendar(vevents: impl IntoIterator<Item = Element>) -> Element {
    Element::builder("vcalendar", NS_XCAL)
        .append(property("version", "2.0"))
        .append_all(vevents)
        .build()
}

/// A one-off event `uid` on 2026-06-05, naming `organizer` if given.
fn single_event(uid: &str, summary: &str, organizer: Option<&str>) -> Element {
    Element::builder("vevent", NS_XCAL)
        .append(property("uid", uid))
        .append(property("dtstamp", "2026-06-01T12:00:00Z"))
        .append(date_time("dtstart", "2026-06-05T19:00:00Z"))
        .append(property("summary", summary))
        .append_all(organizer.map(|uri| property("organizer", uri)))
        .build()
}

/// A weekly series `uid`, whose date of 2026-06-12 is moved when `moved`
/// names its new summary.
fn weekly_series(uid: &str, moved: Option<&str>) -> Vec<Element> {
    let master = Element::builder("vevent", NS_XCAL)
        .append(property("uid", uid))
        .append(property("dtstamp", "2026-06-01T12:00:00Z"))
        .append(date_time("dtstart", "2026-06-05T19:00:00Z"))
        .append(
            Element::builder("rrule", NS_XCAL)
                .append(
                    Element::builder("recur", NS_XCAL)
                        .append(property("freq", "WEEKLY"))
                        .build(),
                )
                .build(),
        )
        .append(property("summary", "Weekly club"))
        .build();
    std::iter::once(master)
        .chain(moved.map(|summary| one_date(uid, summary)))
        .collect()
}

/// A change to the 2026-06-12 date of the series `uid`.
fn one_date(uid: &str, summary: &str) -> Element {
    Element::builder("vevent", NS_XCAL)
        .append(property("uid", uid))
        .append(date_time("recurrence-id", "2026-06-12T19:00:00Z"))
        .append(date_time("dtstart", "2026-06-12T20:00:00Z"))
        .append(property("summary", summary))
        .build()
}

/// Publishes a one-off event and returns the server's answer.
async fn publish(
    client: &mut WsXmppClient,
    item_id: &str,
    summary: &str,
    organizer: Option<&str>,
) -> Iq {
    publish_vevents(client, item_id, [single_event(item_id, summary, organizer)]).await
}

/// Publishes the `<vevent/>`s `vevents` as the item `item_id`.
async fn publish_vevents(
    client: &mut WsXmppClient,
    item_id: &str,
    vevents: impl IntoIterator<Item = Element>,
) -> Iq {
    let payload = pubsub_publish(EVENTS_NODE, item_id, vcalendar(vevents));
    round_trip(client, set(&request_id("pub"), COMMUNITY_JID, payload)).await
}

async fn retract(client: &mut WsXmppClient, item_id: &str) -> Iq {
    let payload = pubsub_retract(EVENTS_NODE, item_id);
    round_trip(client, set(&request_id("ret"), COMMUNITY_JID, payload)).await
}

/// The stored `<vcalendar/>` of the event `item_id`, or `None`.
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
        .find_map(|item| item.get_child("vcalendar", NS_XCAL))
        .cloned()
}

/// The text of every `name` property of every `<vevent/>` in `calendar`.
fn properties(calendar: &Element, name: &str) -> Vec<String> {
    calendar
        .children()
        .filter(|child| child.is("vevent", NS_XCAL))
        .flat_map(|vevent| vevent.children().filter(|child| child.is(name, NS_XCAL)))
        .map(Element::text)
        .collect()
}

fn accepted(answer: &Iq) -> bool {
    is_result(answer)
}

fn forbidden(answer: &Iq) -> bool {
    is_error(answer, DefinedCondition::Forbidden)
}

#[tokio::test]
async fn a_member_creates_an_event_and_is_its_organiser() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();

    let answer = publish(&mut people.bob, &id, "Bob's picnic", None).await;
    assert!(accepted(&answer), "a member creates an event: {answer:?}");

    let event = stored(&mut people.carol, &id).await.expect("stored event");
    assert_eq!(properties(&event, "summary"), ["Bob's picnic"]);
    assert_eq!(
        properties(&event, "organizer"),
        ["xmpp:bob@localhost"],
        "the server names the creator as organiser"
    );
}

#[tokio::test]
async fn the_organiser_is_the_creator_whatever_the_client_wrote() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();

    let answer = publish(&mut people.bob, &id, "Launch", Some("xmpp:carol@localhost")).await;
    assert!(accepted(&answer), "{answer:?}");

    let event = stored(&mut people.admin, &id).await.expect("stored event");
    assert_eq!(properties(&event, "organizer"), ["xmpp:bob@localhost"]);
    // Carol was named by Bob, which gives her nothing.
    assert!(forbidden(&retract(&mut people.carol, &id).await));
}

#[tokio::test]
async fn the_organiser_edits_and_cancels_their_event() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.bob, &id, "Draft", None).await
    ));

    let edit = publish(&mut people.bob, &id, "Final", None).await;
    assert!(accepted(&edit), "the organiser edits: {edit:?}");
    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert_eq!(properties(&event, "summary"), ["Final"]);

    let cancel = retract(&mut people.bob, &id).await;
    assert!(accepted(&cancel), "the organiser cancels: {cancel:?}");
    assert!(stored(&mut people.bob, &id).await.is_none());
}

#[tokio::test]
async fn a_member_who_is_neither_cannot_edit_or_cancel() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.bob, &id, "Bob's", None).await
    ));

    let edit = publish(&mut people.carol, &id, "Carol's now", None).await;
    assert!(forbidden(&edit), "another member's edit: {edit:?}");
    let takeover = publish(
        &mut people.carol,
        &id,
        "Carol's now",
        Some("xmpp:carol@localhost"),
    )
    .await;
    assert!(forbidden(&takeover), "{takeover:?}");
    let cancel = retract(&mut people.carol, &id).await;
    assert!(forbidden(&cancel), "another member's cancel: {cancel:?}");

    let event = stored(&mut people.carol, &id).await.expect("still there");
    assert_eq!(properties(&event, "summary"), ["Bob's"]);
    assert_eq!(properties(&event, "organizer"), ["xmpp:bob@localhost"]);
}

#[tokio::test]
async fn a_cancel_by_the_former_organiser_spares_a_new_event_under_the_same_id() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.bob, &id, "Bob's", None).await
    ));
    assert!(accepted(&retract(&mut people.admin, &id).await));
    assert!(accepted(
        &publish(&mut people.carol, &id, "Carol's", None).await
    ));

    // Bob's cancel of his old event arrives late.
    let late = retract(&mut people.bob, &id).await;
    assert!(forbidden(&late), "{late:?}");
    let event = stored(&mut people.carol, &id).await.expect("still there");
    assert_eq!(properties(&event, "organizer"), ["xmpp:carol@localhost"]);
}

/// The handler reads the item only to choose its error; the delete must
/// itself check the organiser, or a cancel that read Bob's event could
/// delete Carol's event created under the same id in between. The store
/// is the one a deployment runs.
#[tokio::test]
async fn a_members_cancel_deletes_only_an_event_they_still_organise() {
    let storage = DatabasePubSubStorage::open(Some("sqlite::memory:"))
        .await
        .expect("PubSub store");
    let community: BareJid = COMMUNITY_JID.parse().expect("community");
    let bob: BareJid = "bob@localhost".parse().expect("bob");
    let carol: BareJid = "carol@localhost".parse().expect("carol");
    let id = event_id();
    let item = PubSubItem {
        id: Some(id.clone()),
        publisher: Some(carol.clone()),
        payload: Some(vcalendar([single_event(&id, "Carol's", None)])),
    };
    storage
        .publish_item(&community, EVENTS_NODE, &item, Some(&carol), true)
        .await
        .expect("publish");

    assert!(!storage
        .retract_item_if_publisher(&community, EVENTS_NODE, &id, &bob)
        .await
        .expect("conditional retract by another member"));
    let left = storage
        .get_items(&community, EVENTS_NODE, None, std::slice::from_ref(&id))
        .await
        .expect("items");
    assert_eq!(left.len(), 1, "Carol's event is kept");

    assert!(storage
        .retract_item_if_publisher(&community, EVENTS_NODE, &id, &carol)
        .await
        .expect("conditional retract by the organiser"));
    assert!(storage
        .get_items(&community, EVENTS_NODE, None, std::slice::from_ref(&id))
        .await
        .expect("items")
        .is_empty());
}

#[tokio::test]
async fn a_community_owner_edits_and_cancels_a_members_event() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.bob, &id, "Bob's", None).await
    ));

    let edit = publish(
        &mut people.admin,
        &id,
        "Moved to Friday",
        Some("xmpp:admin@localhost"),
    )
    .await;
    assert!(accepted(&edit), "an owner edits: {edit:?}");
    let event = stored(&mut people.admin, &id).await.expect("stored event");
    assert_eq!(properties(&event, "summary"), ["Moved to Friday"]);
    assert_eq!(
        properties(&event, "organizer"),
        ["xmpp:bob@localhost"],
        "an owner's edit keeps the organiser"
    );
    // So the organiser still edits it afterwards.
    assert!(accepted(
        &publish(&mut people.bob, &id, "Friday it is", None).await
    ));

    let cancel = retract(&mut people.admin, &id).await;
    assert!(accepted(&cancel), "an owner cancels: {cancel:?}");
    assert!(stored(&mut people.admin, &id).await.is_none());
}

#[tokio::test]
async fn an_owners_own_event_is_not_a_members_to_change() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.admin, &id, "Town hall", None).await
    ));

    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert_eq!(properties(&event, "organizer"), ["xmpp:admin@localhost"]);
    assert!(forbidden(
        &publish(&mut people.bob, &id, "Mine", None).await
    ));
    assert!(forbidden(&retract(&mut people.bob, &id).await));
}

#[tokio::test]
async fn a_member_cannot_create_an_item_named_like_a_reply() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish(&mut people.admin, &id, "Town hall", None).await
    ));

    // An event item under the id of Carol's reply would read as her reply.
    let forged = publish(&mut people.bob, &format!("{id}-rsvp-carol"), "Yes", None).await;
    assert!(forbidden(&forged), "{forged:?}");
    let own = publish(&mut people.bob, &format!("{id}-rsvp-bob"), "Yes", None).await;
    assert!(forbidden(&own), "{own:?}");
}

#[tokio::test]
async fn a_member_cannot_publish_another_item_as_someone_elses_event() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let bobs = event_id();
    assert!(accepted(
        &publish(&mut people.bob, &bobs, "Bob's", None).await
    ));

    // A new item carrying Bob's uid would show in place of his event, and
    // Carol, its organiser, would be offered Edit and Cancel on it.
    let shadow = event_id();
    let impostor = Element::builder("vevent", NS_XCAL)
        .append(property("uid", &bobs))
        .append(property("summary", "Carol's now"))
        .build();
    let answer = publish_vevents(&mut people.carol, &shadow, [impostor]).await;
    assert!(forbidden(&answer), "{answer:?}");
    assert!(stored(&mut people.carol, &shadow).await.is_none());
}

#[tokio::test]
async fn a_member_cannot_change_one_date_of_someone_elses_series() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let bobs = event_id();
    assert!(accepted(
        &publish_vevents(&mut people.bob, &bobs, weekly_series(&bobs, None)).await
    ));

    // Only that date, as an item of her own.
    let shadow = event_id();
    let answer = publish_vevents(&mut people.carol, &shadow, [one_date(&bobs, "Cancelled")]).await;
    assert!(forbidden(&answer), "{answer:?}");
    // Or next to an event of her own.
    let carols = event_id();
    let mixed = weekly_series(&carols, None)
        .into_iter()
        .chain([one_date(&bobs, "Cancelled")]);
    let answer = publish_vevents(&mut people.carol, &carols, mixed).await;
    assert!(forbidden(&answer), "{answer:?}");
    assert!(stored(&mut people.carol, &carols).await.is_none());

    let event = stored(&mut people.carol, &bobs).await.expect("still there");
    assert!(!properties(&event, "summary").contains(&"Cancelled".to_owned()));
}

#[tokio::test]
async fn the_organiser_and_an_owner_change_one_date_of_a_series() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish_vevents(&mut people.bob, &id, weekly_series(&id, None)).await
    ));

    let answer = publish_vevents(
        &mut people.bob,
        &id,
        weekly_series(&id, Some("An hour later")),
    )
    .await;
    assert!(
        accepted(&answer),
        "the organiser moves one date: {answer:?}"
    );

    let answer = publish_vevents(
        &mut people.admin,
        &id,
        weekly_series(&id, Some("Two hours later")),
    )
    .await;
    assert!(accepted(&answer), "an owner moves one date: {answer:?}");
    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert!(properties(&event, "summary").contains(&"Two hours later".to_owned()));
    assert_eq!(
        properties(&event, "organizer"),
        ["xmpp:bob@localhost", "xmpp:bob@localhost"],
        "the organiser is kept on the series and its changed date"
    );
}
