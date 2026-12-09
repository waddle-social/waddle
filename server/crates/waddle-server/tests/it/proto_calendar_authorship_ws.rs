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
    let iq_id = format!("pub-{}", uuid::Uuid::new_v4());
    let organizer = organizer
        .map(|uri| format!("<organizer>{uri}</organizer>"))
        .unwrap_or_default();
    client
        .send(&format!(
            r#"<iq type="set" id="{iq_id}" to="{COMMUNITY_JID}">
              <pubsub xmlns="http://jabber.org/protocol/pubsub">
                <publish node="{EVENTS_NODE}">
                  <item id="{item_id}">
                    <vcalendar xmlns="{NS_XCAL}">
                      <version>2.0</version>
                      <vevent>
                        <uid>{item_id}</uid>
                        <dtstamp>2026-06-01T12:00:00Z</dtstamp>
                        <dtstart><date-time>2026-06-05T19:00:00Z</date-time></dtstart>
                        <summary>{summary}</summary>
                        {organizer}
                      </vevent>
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
