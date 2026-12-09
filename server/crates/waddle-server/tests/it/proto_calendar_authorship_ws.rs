//! Who may change a community event (#2932), over WebSocket.
//!
//! Any member the events node lets publish creates an event and becomes
//! its organiser. Editing it, cancelling one of its dates (both a
//! republish of the item) and cancelling it (a retract) are for the
//! organiser and for community owners. The organiser is the account that
//! created the item, whatever `<organizer/>` the client wrote.

use waddle_ws_test_support as ws_common;

use tokio::sync::Mutex;
use ws_common::{TestServer, WsXmppClient};

const DOMAIN: &str = "localhost";
const COMMUNITY_JID: &str = "community.localhost";
const EVENTS_NODE: &str = "urn:xmpp:calendar:0";
const NS_XCAL: &str = "urn:ietf:params:xml:ns:xcal";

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

/// Publishes an event item and returns the server's answer.
async fn publish(
    client: &mut WsXmppClient,
    item_id: &str,
    summary: &str,
    organizer: Option<&str>,
) -> String {
    let organizer = organizer
        .map(|uri| format!("<organizer>{uri}</organizer>"))
        .unwrap_or_default();
    publish_vevents(
        client,
        item_id,
        &format!(
            r#"<vevent>
                 <uid>{item_id}</uid>
                 <dtstamp>2026-06-01T12:00:00Z</dtstamp>
                 <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
                 <summary>{summary}</summary>
                 {organizer}
               </vevent>"#
        ),
    )
    .await
}

/// A weekly series stored at `item_id`, whose date of 2026-06-12 is
/// moved when `moved` names its new summary.
fn weekly_series(uid: &str, moved: Option<&str>) -> String {
    let master = format!(
        r#"<vevent>
             <uid>{uid}</uid>
             <dtstamp>2026-06-01T12:00:00Z</dtstamp>
             <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
             <rrule><recur><freq>WEEKLY</freq></recur></rrule>
             <summary>Weekly club</summary>
           </vevent>"#
    );
    let moved = moved
        .map(|summary| one_date(uid, summary))
        .unwrap_or_default();
    format!("{master}{moved}")
}

/// A change to the 2026-06-12 date of the series `uid`.
fn one_date(uid: &str, summary: &str) -> String {
    format!(
        r#"<vevent>
             <uid>{uid}</uid>
             <recurrence-id><date-time>2026-06-12T19:00:00Z</date-time></recurrence-id>
             <dtstart><date-time>2026-06-12T20:00:00Z</date-time></dtstart>
             <summary>{summary}</summary>
           </vevent>"#
    )
}

/// Publishes the `<vevent/>`s `vevents` as the item `item_id`.
async fn publish_vevents(client: &mut WsXmppClient, item_id: &str, vevents: &str) -> String {
    let iq_id = format!("pub-{}", uuid::Uuid::new_v4());
    client
        .send(&format!(
            r#"<iq type="set" id="{iq_id}" to="{COMMUNITY_JID}">
              <pubsub xmlns="http://jabber.org/protocol/pubsub">
                <publish node="{EVENTS_NODE}">
                  <item id="{item_id}">
                    <vcalendar xmlns="{NS_XCAL}">
                      <version>2.0</version>
                      {vevents}
                    </vcalendar>
                  </item>
                </publish>
              </pubsub>
            </iq>"#
        ))
        .await
        .expect("send publish");
    client
        .recv_matching(|frame| frame.contains(&iq_id))
        .await
        .expect("publish answer")
}

async fn retract(client: &mut WsXmppClient, item_id: &str) -> String {
    let iq_id = format!("ret-{}", uuid::Uuid::new_v4());
    client
        .send(&format!(
            r#"<iq type="set" id="{iq_id}" to="{COMMUNITY_JID}">
              <pubsub xmlns="http://jabber.org/protocol/pubsub">
                <retract node="{EVENTS_NODE}"><item id="{item_id}"/></retract>
              </pubsub>
            </iq>"#
        ))
        .await
        .expect("send retract");
    client
        .recv_matching(|frame| frame.contains(&iq_id))
        .await
        .expect("retract answer")
}

/// The stored event `item_id` as the node returns it, or `None`.
async fn stored(client: &mut WsXmppClient, item_id: &str) -> Option<String> {
    let iq_id = format!("get-{}", uuid::Uuid::new_v4());
    client
        .send(&format!(
            r#"<iq type="get" id="{iq_id}" to="{COMMUNITY_JID}">
              <pubsub xmlns="http://jabber.org/protocol/pubsub">
                <items node="{EVENTS_NODE}"><item id="{item_id}"/></items>
              </pubsub>
            </iq>"#
        ))
        .await
        .expect("send items");
    let answer = client
        .recv_matching(|frame| frame.contains(&iq_id))
        .await
        .expect("items answer");
    answer.contains("<vevent").then_some(answer)
}

fn accepted(answer: &str) -> bool {
    answer.contains("type='result'")
}

fn forbidden(answer: &str) -> bool {
    answer.contains("type='error'") && answer.contains("<forbidden")
}

#[tokio::test]
async fn a_member_creates_an_event_and_is_its_organiser() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();

    let answer = publish(&mut people.bob, &id, "Bob's picnic", None).await;
    assert!(accepted(&answer), "a member creates an event: {answer}");

    let event = stored(&mut people.carol, &id).await.expect("stored event");
    assert!(event.contains("Bob's picnic") || event.contains("Bob&apos;s picnic"));
    assert!(
        event.contains("<organizer>xmpp:bob@localhost</organizer>"),
        "the server names the creator as organiser: {event}"
    );
}

#[tokio::test]
async fn the_organiser_is_the_creator_whatever_the_client_wrote() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();

    let answer = publish(&mut people.bob, &id, "Launch", Some("xmpp:carol@localhost")).await;
    assert!(accepted(&answer), "{answer}");

    let event = stored(&mut people.admin, &id).await.expect("stored event");
    assert!(event.contains("<organizer>xmpp:bob@localhost</organizer>"));
    assert!(!event.contains("carol@localhost"), "{event}");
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
    assert!(accepted(&edit), "the organiser edits: {edit}");
    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert!(event.contains("Final"));

    let cancel = retract(&mut people.bob, &id).await;
    assert!(accepted(&cancel), "the organiser cancels: {cancel}");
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
    assert!(forbidden(&edit), "another member's edit: {edit}");
    let takeover = publish(
        &mut people.carol,
        &id,
        "Carol's now",
        Some("xmpp:carol@localhost"),
    )
    .await;
    assert!(forbidden(&takeover), "{takeover}");
    let cancel = retract(&mut people.carol, &id).await;
    assert!(forbidden(&cancel), "another member's cancel: {cancel}");

    let event = stored(&mut people.carol, &id).await.expect("still there");
    assert!(event.contains("Bob's") || event.contains("Bob&apos;s"));
    assert!(event.contains("<organizer>xmpp:bob@localhost</organizer>"));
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
    assert!(accepted(&edit), "an owner edits: {edit}");
    let event = stored(&mut people.admin, &id).await.expect("stored event");
    assert!(event.contains("Moved to Friday"));
    assert!(
        event.contains("<organizer>xmpp:bob@localhost</organizer>"),
        "an owner's edit keeps the organiser: {event}"
    );
    // So the organiser still edits it afterwards.
    assert!(accepted(
        &publish(&mut people.bob, &id, "Friday it is", None).await
    ));

    let cancel = retract(&mut people.admin, &id).await;
    assert!(accepted(&cancel), "an owner cancels: {cancel}");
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
    assert!(event.contains("<organizer>xmpp:admin@localhost</organizer>"));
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
    assert!(forbidden(&forged), "{forged}");
    let own = publish(&mut people.bob, &format!("{id}-rsvp-bob"), "Yes", None).await;
    assert!(forbidden(&own), "{own}");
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
    let answer = publish_vevents(
        &mut people.carol,
        &shadow,
        &format!("<vevent><uid>{bobs}</uid><summary>Carol's now</summary></vevent>"),
    )
    .await;
    assert!(forbidden(&answer), "{answer}");
    assert!(stored(&mut people.carol, &shadow).await.is_none());
}

#[tokio::test]
async fn a_member_cannot_change_one_date_of_someone_elses_series() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let bobs = event_id();
    assert!(accepted(
        &publish_vevents(&mut people.bob, &bobs, &weekly_series(&bobs, None)).await
    ));

    // Only that date, as an item of her own.
    let shadow = event_id();
    let answer = publish_vevents(&mut people.carol, &shadow, &one_date(&bobs, "Cancelled")).await;
    assert!(forbidden(&answer), "{answer}");
    // Or next to an event of her own.
    let carols = event_id();
    let mixed = format!(
        "{}{}",
        weekly_series(&carols, None),
        one_date(&bobs, "Cancelled")
    );
    let answer = publish_vevents(&mut people.carol, &carols, &mixed).await;
    assert!(forbidden(&answer), "{answer}");
    assert!(stored(&mut people.carol, &carols).await.is_none());

    let event = stored(&mut people.carol, &bobs).await.expect("still there");
    assert!(!event.contains("Cancelled"), "{event}");
}

#[tokio::test]
async fn the_organiser_and_an_owner_change_one_date_of_a_series() {
    let _guard = TEST_SERIAL.lock().await;
    let mut people = setup().await;
    let id = event_id();
    assert!(accepted(
        &publish_vevents(&mut people.bob, &id, &weekly_series(&id, None)).await
    ));

    let answer = publish_vevents(
        &mut people.bob,
        &id,
        &weekly_series(&id, Some("An hour later")),
    )
    .await;
    assert!(accepted(&answer), "the organiser moves one date: {answer}");

    let answer = publish_vevents(
        &mut people.admin,
        &id,
        &weekly_series(&id, Some("Two hours later")),
    )
    .await;
    assert!(accepted(&answer), "an owner moves one date: {answer}");
    let event = stored(&mut people.bob, &id).await.expect("stored event");
    assert!(event.contains("Two hours later"), "{event}");
    assert_eq!(
        event
            .matches("<organizer>xmpp:bob@localhost</organizer>")
            .count(),
        2,
        "the organiser is kept on the series and its changed date: {event}"
    );
}
