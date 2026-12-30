//! Keeping rooms in step with a followed Space: the diff, notifications and
//! re-reads.

use minidom::Element;

use crate::discovery::CLIENT_NS;
use crate::pubsub_event::{parse_pubsub_events, PubsubEvent};
use crate::remote_spaces::{
    diff_space_rooms, space_room_change, RemoteSpaceEvent, SpaceJoin, SpaceRoomChange,
};

use super::fake::{bare, client, el, room, space, FakeDriver, SPACES};

const NS_EVENT: &str = "http://jabber.org/protocol/pubsub#event";
const NS_BOOKMARKS: &str = "urn:xmpp:bookmarks:1";

fn notification(from: &str, node: &str, items: Vec<Element>) -> PubsubEvent {
    let message = el(
        "message",
        CLIENT_NS,
        &[("type", "headline"), ("from", from)],
        vec![el(
            "event",
            NS_EVENT,
            &[],
            vec![el("items", NS_EVENT, &[("node", node)], items)],
        )],
    );
    parse_pubsub_events(&message)
        .into_iter()
        .next()
        .expect("one event")
}

fn published(jid: &str, name: Option<&str>) -> Element {
    let attrs: Vec<(&str, &str)> = name.iter().map(|name| ("name", *name)).collect();
    el(
        "item",
        NS_EVENT,
        &[("id", jid)],
        vec![el("conference", NS_BOOKMARKS, &attrs, Vec::new())],
    )
}

fn retracted(jid: &str) -> Element {
    el("retract", NS_EVENT, &[("id", jid)], Vec::new())
}

async fn following() -> (FakeDriver, crate::remote_spaces::RemoteSpaces) {
    let driver = FakeDriver::remote(&[(
        "general",
        "General",
        &[
            ("chat@muc.remote.test", Some("Chat")),
            ("dev@muc.remote.test", Some("Dev")),
        ],
    )]);
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), Some("General"))
        .await
        .expect("followed");
    (driver, spaces)
}

#[test]
fn the_diff_names_what_the_listing_gained_lost_and_renamed() {
    let known = [
        room("a@m.test", Some("A")),
        room("b@m.test", Some("B")),
        room("c@m.test", None),
    ];
    let listed = [
        room("a@m.test", Some("Alpha")),
        room("c@m.test", None),
        room("d@m.test", Some("D")),
    ];

    let diff = diff_space_rooms(&known, &listed);

    assert_eq!(diff.added, [room("d@m.test", Some("D"))]);
    assert_eq!(diff.removed, [bare("b@m.test")]);
    assert_eq!(diff.renamed, [room("a@m.test", Some("Alpha"))]);
    assert!(diff_space_rooms(&listed, &listed).is_empty());
}

#[test]
fn a_listing_that_gives_no_name_does_not_rename_a_room() {
    let known = [room("a@m.test", Some("A"))];
    let listed = [room("a@m.test", None)];

    assert!(diff_space_rooms(&known, &listed).is_empty());
}

#[test]
fn a_notification_reads_as_published_and_retracted_rooms() {
    let event = notification(
        SPACES,
        "general",
        vec![
            published("new@muc.remote.test", Some("New")),
            retracted("old@muc.remote.test"),
            // Not a room: ignored.
            el(
                "item",
                NS_EVENT,
                &[("id", "urn:xmpp:spaces:avatar:metadata:0")],
                Vec::new(),
            ),
            // Not a bare JID with a localpart: ignored.
            published("muc.remote.test", None),
        ],
    );

    let change = space_room_change(&event).expect("a room change");

    assert_eq!(
        change,
        SpaceRoomChange {
            space: space("general"),
            upserts: vec![room("new@muc.remote.test", Some("New"))],
            retracts: vec![bare("old@muc.remote.test")],
        }
    );
}

#[test]
fn a_notification_without_room_items_is_no_change() {
    let event = notification(
        SPACES,
        "general",
        vec![el("item", NS_EVENT, &[("id", "x")], Vec::new())],
    );

    assert_eq!(space_room_change(&event), None);
}

#[tokio::test]
async fn a_published_room_appears_is_joined_and_bookmarked() {
    let (driver, spaces) = following().await;
    let event = notification(
        SPACES,
        "general",
        vec![published("new@muc.remote.test", Some("New"))],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(
        events,
        [RemoteSpaceEvent::RoomAdded {
            space: space("general"),
            room: bare("new@muc.remote.test"),
            name: Some("New".to_owned()),
            joined: true,
        }]
    );
    assert!(driver
        .joins()
        .contains(&"new@muc.remote.test/alice".to_owned()));
    assert_eq!(
        driver.bookmarked("new@muc.remote.test"),
        Some((Some("New".to_owned()), true))
    );
    assert_eq!(spaces.followed()[0].rooms.len(), 3);
}

#[tokio::test]
async fn the_same_notification_told_twice_changes_nothing_the_second_time() {
    let (driver, spaces) = following().await;
    let event = notification(
        SPACES,
        "general",
        vec![published("new@muc.remote.test", Some("New"))],
    );
    spaces.handle_pubsub_event(&driver, &event).await;
    let joins = driver.joins().len();
    let iqs = driver.iq_count();

    let again = spaces.handle_pubsub_event(&driver, &event).await;

    assert!(again.is_empty());
    assert_eq!(driver.joins().len(), joins);
    assert_eq!(driver.iq_count(), iqs);
}

#[tokio::test]
async fn a_retracted_room_is_left_and_its_bookmark_deleted() {
    let (driver, spaces) = following().await;
    let event = notification(SPACES, "general", vec![retracted("dev@muc.remote.test")]);

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(
        events,
        [RemoteSpaceEvent::RoomRemoved {
            space: space("general"),
            room: bare("dev@muc.remote.test"),
        }]
    );
    assert_eq!(driver.leaves(), ["dev@muc.remote.test/alice"]);
    assert!(driver.bookmarked("dev@muc.remote.test").is_none());
    assert!(driver.bookmarked("chat@muc.remote.test").is_some());
    assert_eq!(
        spaces.followed()[0].rooms,
        [room("chat@muc.remote.test", Some("Chat"))]
    );
}

#[tokio::test]
async fn retracting_every_room_by_notification_is_trusted() {
    let (driver, spaces) = following().await;
    let event = notification(
        SPACES,
        "general",
        vec![
            retracted("chat@muc.remote.test"),
            retracted("dev@muc.remote.test"),
        ],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(events.len(), 2);
    assert!(driver.bookmarks().is_empty());
}

#[tokio::test]
async fn a_renamed_room_takes_the_new_name_in_its_bookmark() {
    let (driver, spaces) = following().await;
    let event = notification(
        SPACES,
        "general",
        vec![published("chat@muc.remote.test", Some("Lobby"))],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(
        events,
        [RemoteSpaceEvent::RoomRenamed {
            space: space("general"),
            room: bare("chat@muc.remote.test"),
            name: Some("Lobby".to_owned()),
        }]
    );
    // The bookmark keeps its autojoin.
    assert_eq!(
        driver.bookmarked("chat@muc.remote.test"),
        Some((Some("Lobby".to_owned()), true))
    );
}

/// XEP-0223: the bookmark holds the nickname and password, so a sync on a
/// server without publish-options rewrites nothing.
#[tokio::test]
async fn a_rename_is_not_written_where_the_server_ignores_publish_options() {
    let (driver, spaces) = following().await;
    driver.with(|server| server.account_without_publish_options = true);
    let before = driver.bookmarked("chat@muc.remote.test");
    let event = notification(
        SPACES,
        "general",
        vec![published("chat@muc.remote.test", Some("Lobby"))],
    );

    let _ = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(driver.bookmarked("chat@muc.remote.test"), before);
}

#[tokio::test]
async fn renaming_a_room_the_user_removed_does_not_bookmark_it_again() {
    let (driver, spaces) = following().await;
    spaces
        .remove_channel(&driver, &bare("chat@muc.remote.test"))
        .await
        .expect("removed");
    let event = notification(
        SPACES,
        "general",
        vec![published("chat@muc.remote.test", Some("Lobby"))],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(events.len(), 1);
    assert!(driver.bookmarked("chat@muc.remote.test").is_none());
}

#[tokio::test]
async fn a_room_listed_on_another_server_is_reported_but_never_joined() {
    let (driver, spaces) = following().await;
    let event = notification(
        SPACES,
        "general",
        vec![published("far@muc.other.test", Some("Far"))],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert_eq!(
        events,
        [RemoteSpaceEvent::RoomAdded {
            space: space("general"),
            room: bare("far@muc.other.test"),
            name: Some("Far".to_owned()),
            joined: false,
        }]
    );
    assert!(!driver
        .joins()
        .contains(&"far@muc.other.test/alice".to_owned()));
    assert!(driver.bookmarked("far@muc.other.test").is_none());
}

#[tokio::test]
async fn a_space_followed_without_joining_does_not_join_rooms_it_adds() {
    let driver = FakeDriver::remote(&[("general", "General", &[("chat@muc.remote.test", None)])]);
    let spaces = client();
    spaces
        .follow_space(&driver, &space("general"), None, SpaceJoin::FollowOnly)
        .await
        .expect("followed");
    let event = notification(
        SPACES,
        "general",
        vec![published("new@muc.remote.test", None)],
    );

    let events = spaces.handle_pubsub_event(&driver, &event).await;

    assert!(matches!(
        events.as_slice(),
        [RemoteSpaceEvent::RoomAdded { joined: false, .. }]
    ));
    assert!(driver.joins().is_empty());
}

#[tokio::test]
async fn notifications_from_spaces_that_are_not_followed_are_ignored() {
    let (driver, spaces) = following().await;
    let iqs = driver.iq_count();

    let other_node = notification(SPACES, "ops", vec![published("new@muc.remote.test", None)]);
    let other_service = notification(
        "spaces.other.test",
        "general",
        vec![published("new@muc.remote.test", None)],
    );

    assert!(spaces
        .handle_pubsub_event(&driver, &other_node)
        .await
        .is_empty());
    assert!(spaces
        .handle_pubsub_event(&driver, &other_service)
        .await
        .is_empty());
    assert_eq!(driver.iq_count(), iqs);
}

#[tokio::test]
async fn reading_a_space_again_applies_what_changed_while_the_device_was_away() {
    let (driver, spaces) = following().await;
    driver.set_space_rooms(
        "general",
        &[
            ("chat@muc.remote.test", Some("Lobby")),
            ("new@muc.remote.test", Some("New")),
        ],
    );

    let events = spaces
        .sync_space(&driver, &space("general"))
        .await
        .expect("sync");

    assert_eq!(
        events,
        [
            RemoteSpaceEvent::RoomRemoved {
                space: space("general"),
                room: bare("dev@muc.remote.test"),
            },
            RemoteSpaceEvent::RoomRenamed {
                space: space("general"),
                room: bare("chat@muc.remote.test"),
                name: Some("Lobby".to_owned()),
            },
            RemoteSpaceEvent::RoomAdded {
                space: space("general"),
                room: bare("new@muc.remote.test"),
                name: Some("New".to_owned()),
                joined: true,
            },
        ]
    );
    let mut bookmarks = driver.bookmarks();
    bookmarks.sort();
    assert_eq!(bookmarks, ["chat@muc.remote.test", "new@muc.remote.test"]);
    // Reading it again is a no-op.
    let again = spaces
        .sync_space(&driver, &space("general"))
        .await
        .expect("sync");
    assert!(again.is_empty());
}

#[tokio::test]
async fn an_empty_reading_removes_no_rooms() {
    let (driver, spaces) = following().await;
    driver.set_space_rooms("general", &[]);

    let events = spaces
        .sync_space(&driver, &space("general"))
        .await
        .expect("sync");

    assert!(events.is_empty());
    assert!(driver.leaves().is_empty());
    assert_eq!(driver.bookmarks().len(), 2);
    assert_eq!(spaces.followed()[0].rooms.len(), 2);
}

#[tokio::test]
async fn a_space_that_cannot_be_read_changes_nothing() {
    let (driver, spaces) = following().await;
    driver.with(|server| {
        server
            .unreadable
            .insert((SPACES.to_owned(), "general".to_owned()));
    });

    assert!(spaces.sync_space(&driver, &space("general")).await.is_err());
    assert!(spaces.sync_all(&driver).await.is_empty());
    assert_eq!(spaces.followed()[0].rooms.len(), 2);
}

#[tokio::test]
async fn syncing_all_reads_every_followed_space() {
    let driver = FakeDriver::remote(&[
        ("general", "General", &[("chat@muc.remote.test", None)]),
        ("ops", "Operations", &[("alerts@muc.remote.test", None)]),
    ]);
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    spaces
        .add_space(&driver, &space("ops"), None)
        .await
        .expect("followed");
    driver.set_space_rooms(
        "general",
        &[("chat@muc.remote.test", None), ("g2@muc.remote.test", None)],
    );
    driver.set_space_rooms(
        "ops",
        &[
            ("alerts@muc.remote.test", None),
            ("o2@muc.remote.test", None),
        ],
    );

    let events = spaces.sync_all(&driver).await;

    assert_eq!(events.len(), 2);
    assert!(driver.bookmarked("g2@muc.remote.test").is_some());
    assert!(driver.bookmarked("o2@muc.remote.test").is_some());
}
