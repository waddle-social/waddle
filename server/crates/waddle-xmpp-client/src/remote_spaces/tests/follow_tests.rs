//! Following a Space, adding channels, Spaces and whole servers.

use std::sync::Arc;

use crate::remote_spaces::SpaceJoin;

use super::fake::{bare, client, client_with, space, CountingStore, FakeDriver, ACCOUNT, SPACES};

fn general() -> FakeDriver {
    FakeDriver::remote(&[(
        "general",
        "General",
        &[
            ("chat@muc.remote.test", Some("Chat")),
            ("dev@muc.remote.test", Some("Dev")),
            ("elsewhere@muc.other.test", Some("Elsewhere")),
        ],
    )])
}

#[tokio::test]
async fn following_a_space_subscribes_then_joins_its_hosted_rooms_explicitly() {
    let driver = general();
    let store = Arc::new(CountingStore::default());
    let spaces = client_with(Arc::clone(&store));

    let outcome = spaces
        .add_space(&driver, &space("general"), Some("General"))
        .await
        .expect("followed");

    // The account's bare JID is subscribed (XEP-0060 §6.1.1).
    driver.with(|server| {
        assert_eq!(
            server.subscriptions,
            [(SPACES.to_owned(), "general".to_owned(), "sub-1".to_owned())]
        );
        let subscribe = server
            .iqs
            .iter()
            .find_map(|iq| {
                iq.get_child("pubsub", crate::discovery::PUBSUB_NS)?
                    .get_child("subscribe", crate::discovery::PUBSUB_NS)
            })
            .expect("subscribe sent");
        assert_eq!(subscribe.attr("jid"), Some(ACCOUNT));
    });
    // Each hosted room is its own join; the other-server room is left alone.
    assert_eq!(
        driver.joins(),
        ["chat@muc.remote.test/alice", "dev@muc.remote.test/alice"]
    );
    assert_eq!(outcome.followed, [space("general")]);
    assert_eq!(
        outcome.joined,
        [bare("chat@muc.remote.test"), bare("dev@muc.remote.test")]
    );
    assert_eq!(outcome.other_server, [bare("elsewhere@muc.other.test")]);
    assert!(outcome.failed.is_empty());
    // Joined rooms carry an autojoin bookmark (XEP-0402).
    assert_eq!(
        driver.bookmarked("chat@muc.remote.test"),
        Some((Some("Chat".to_owned()), true))
    );
    assert_eq!(driver.bookmarked("elsewhere@muc.other.test"), None);
    // The record keeps every listed room, the subscription id and the choice.
    let followed = spaces.followed();
    assert_eq!(followed.len(), 1);
    assert_eq!(followed[0].name.as_deref(), Some("General"));
    assert_eq!(followed[0].subscription_id.as_deref(), Some("sub-1"));
    assert!(followed[0].join_new);
    assert_eq!(followed[0].rooms.len(), 3);
    assert!(store.saves() >= 1);
}

#[tokio::test]
async fn the_followed_record_survives_a_new_session() {
    let driver = general();
    let store = Arc::new(CountingStore::default());
    client_with(Arc::clone(&store))
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");

    let restarted = client_with(store);

    assert_eq!(restarted.followed().len(), 1);
    assert_eq!(restarted.followed()[0].address, space("general"));
}

#[tokio::test]
async fn following_only_joins_nothing_and_does_not_join_rooms_added_later() {
    let driver = general();
    let spaces = client();

    let outcome = spaces
        .follow_space(&driver, &space("general"), None, SpaceJoin::FollowOnly)
        .await
        .expect("followed");

    assert!(driver.joins().is_empty());
    assert!(driver.bookmarks().is_empty());
    assert!(outcome.joined.is_empty());
    assert!(!spaces.followed()[0].join_new);
    assert_eq!(spaces.followed()[0].rooms.len(), 3);
}

#[tokio::test]
async fn a_refused_subscription_records_and_joins_nothing() {
    let driver = general();
    driver.with(|server| server.subscribe_error = Some("forbidden".to_owned()));
    let spaces = client();

    let result = spaces.add_space(&driver, &space("general"), None).await;

    assert!(result.is_err());
    assert!(spaces.followed().is_empty());
    assert!(driver.joins().is_empty());
}

#[tokio::test]
async fn a_space_whose_rooms_cannot_be_read_is_followed_and_filled_in_by_the_next_sync() {
    let driver = general();
    driver.with(|server| {
        server
            .unreadable
            .insert((SPACES.to_owned(), "general".to_owned()));
    });
    let spaces = client();

    let outcome = spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");

    assert_eq!(outcome.followed.len(), 1);
    assert!(driver.joins().is_empty());
    assert!(spaces.followed()[0].rooms.is_empty());

    driver.with(|server| server.unreadable.clear());
    let events = spaces
        .sync_space(&driver, &space("general"))
        .await
        .expect("sync");

    assert_eq!(events.len(), 3);
    assert_eq!(
        driver.joins(),
        ["chat@muc.remote.test/alice", "dev@muc.remote.test/alice"]
    );
}

#[tokio::test]
async fn unfollowing_ends_the_subscription_by_its_id_and_leaves_the_rooms() {
    let driver = general();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");

    spaces
        .unfollow_space(&driver, &space("general"))
        .await
        .expect("unfollowed");

    driver.with(|server| {
        assert!(server.subscriptions.is_empty());
        let unsubscribe = server
            .iqs
            .iter()
            .find_map(|iq| {
                iq.get_child("pubsub", crate::discovery::PUBSUB_NS)?
                    .get_child("unsubscribe", crate::discovery::PUBSUB_NS)
            })
            .expect("unsubscribe sent");
        assert_eq!(unsubscribe.attr("subid"), Some("sub-1"));
    });
    assert!(spaces.followed().is_empty());
    // The rooms are ordinary channels now.
    assert!(driver.leaves().is_empty());
    assert!(driver.bookmarked("chat@muc.remote.test").is_some());
}

#[tokio::test]
async fn unfollowing_a_space_the_host_holds_no_subscription_for_is_done() {
    let driver = general();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    driver.with(|server| server.unsubscribe_error = Some("unexpected-request".to_owned()));

    spaces
        .unfollow_space(&driver, &space("general"))
        .await
        .expect("done");

    assert!(spaces.followed().is_empty());
}

#[tokio::test]
async fn an_unfollow_the_host_refuses_keeps_the_space_followed() {
    let driver = general();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    driver.with(|server| server.unsubscribe_error = Some("service-unavailable".to_owned()));

    let result = spaces.unfollow_space(&driver, &space("general")).await;

    assert!(result.is_err());
    assert_eq!(spaces.followed().len(), 1);
}

#[tokio::test]
async fn adding_a_channel_joins_it_and_bookmarks_it_with_autojoin() {
    let driver = general();
    let spaces = client();

    spaces
        .add_channel(&driver, &bare("lounge@muc.remote.test"), Some("Lounge"))
        .await
        .expect("added");

    assert_eq!(driver.joins(), ["lounge@muc.remote.test/alice"]);
    assert_eq!(
        driver.bookmarked("lounge@muc.remote.test"),
        Some((Some("Lounge".to_owned()), true))
    );
    // A channel is not a Space.
    assert!(spaces.followed().is_empty());
    assert!(driver.with(|server| server.subscriptions.is_empty()));
}

#[tokio::test]
async fn adding_a_channel_keeps_the_nick_another_client_stored_in_its_bookmark() {
    let driver = general();
    driver.with(|server| {
        server.bookmarks.insert(
            "lounge@muc.remote.test".to_owned(),
            (Some("Old".to_owned()), false, Some("ally".to_owned())),
        );
    });
    let spaces = client();

    spaces
        .add_channel(&driver, &bare("lounge@muc.remote.test"), None)
        .await
        .expect("added");

    assert_eq!(driver.joins(), ["lounge@muc.remote.test/ally"]);
    assert_eq!(
        driver.bookmarked("lounge@muc.remote.test"),
        Some((Some("Old".to_owned()), true))
    );
    driver.with(|server| {
        assert_eq!(
            server.bookmarks["lounge@muc.remote.test"].2.as_deref(),
            Some("ally")
        );
    });
}

#[tokio::test]
async fn adding_everything_follows_every_space_and_joins_each_hosted_room_once() {
    let driver = FakeDriver::remote(&[
        (
            "general",
            "General",
            &[
                ("chat@muc.remote.test", Some("Chat")),
                ("elsewhere@muc.other.test", None),
            ],
        ),
        (
            "ops",
            "Operations",
            &[
                ("chat@muc.remote.test", Some("Chat")),
                ("alerts@muc.remote.test", Some("Alerts")),
            ],
        ),
    ]);
    driver.set_muc_rooms(&[
        ("chat@muc.remote.test", "Chat"),
        ("alerts@muc.remote.test", "Alerts"),
        ("lounge@muc.remote.test", "Lounge"),
    ]);
    let spaces = client();

    let outcome = spaces
        .add_everything(&driver, "remote.test")
        .await
        .expect("added");

    assert_eq!(outcome.followed, [space("general"), space("ops")]);
    assert_eq!(
        outcome.joined,
        [
            bare("chat@muc.remote.test"),
            bare("alerts@muc.remote.test"),
            bare("lounge@muc.remote.test"),
        ]
    );
    assert_eq!(outcome.other_server, [bare("elsewhere@muc.other.test")]);
    assert_eq!(driver.joins().len(), 3);
    assert_eq!(driver.bookmarks().len(), 3);
    assert_eq!(spaces.followed().len(), 2);
    driver.with(|server| assert_eq!(server.subscriptions.len(), 2));
}

#[tokio::test]
async fn adding_everything_reports_a_space_the_host_refuses_and_carries_on() {
    let driver = FakeDriver::remote(&[
        ("general", "General", &[("chat@muc.remote.test", None)]),
        ("ops", "Operations", &[("alerts@muc.remote.test", None)]),
    ]);
    driver.set_muc_rooms(&[("lounge@muc.remote.test", "Lounge")]);
    driver.with(|server| server.subscribe_error = Some("forbidden".to_owned()));
    let spaces = client();

    let outcome = spaces
        .add_everything(&driver, "remote.test")
        .await
        .expect("added");

    assert!(outcome.followed.is_empty());
    assert_eq!(
        outcome.failed,
        [bare("chat@muc.remote.test"), bare("alerts@muc.remote.test")]
    );
    // The loose room is still added.
    assert_eq!(outcome.joined, [bare("lounge@muc.remote.test")]);
}

/// XEP-0223 §6: a bookmark is private data, so it is not written where the
/// server ignores publish-options. The join is the room host's business and
/// is still sent, and the room is reported as joined but not saved.
#[tokio::test]
async fn a_channel_is_joined_but_not_bookmarked_where_the_server_ignores_publish_options() {
    let driver = general();
    driver.with(|server| server.account_without_publish_options = true);
    let spaces = client();

    let joined = spaces
        .add_channel(&driver, &bare("chat@muc.remote.test"), Some("Chat"))
        .await
        .expect("joined");

    assert_eq!(joined, crate::remote_spaces::Joined::NotSaved);
    assert_eq!(driver.joins(), ["chat@muc.remote.test/alice"]);
    assert_eq!(driver.bookmarked("chat@muc.remote.test"), None);
}

#[tokio::test]
async fn a_followed_space_joins_its_rooms_unsaved_where_the_server_ignores_publish_options() {
    let driver = general();
    driver.with(|server| server.account_without_publish_options = true);
    let spaces = client();

    let outcome = spaces
        .add_space(&driver, &space("general"), Some("General"))
        .await
        .expect("followed");

    assert_eq!(outcome.followed, [space("general")]);
    assert!(outcome.joined.is_empty());
    assert_eq!(
        outcome.joined_unsaved,
        [bare("chat@muc.remote.test"), bare("dev@muc.remote.test")]
    );
    assert!(outcome.failed.is_empty());
    assert!(driver.bookmarks().is_empty());
}

#[tokio::test]
async fn a_channel_is_saved_where_the_server_honours_publish_options() {
    let driver = general();
    let spaces = client();

    let joined = spaces
        .add_channel(&driver, &bare("chat@muc.remote.test"), None)
        .await
        .expect("joined");

    assert_eq!(joined, crate::remote_spaces::Joined::Saved);
    assert!(driver.bookmarked("chat@muc.remote.test").is_some());
}
