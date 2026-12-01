//! Removing a channel, a Space and a whole server.

use super::fake::{bare, client, space, FakeDriver};

fn two_servers() -> FakeDriver {
    let driver = FakeDriver::remote(&[(
        "general",
        "General",
        &[
            ("chat@muc.remote.test", Some("Chat")),
            ("dev@muc.remote.test", Some("Dev")),
        ],
    )]);
    driver.set_muc_rooms(&[("lounge@muc.remote.test", "Lounge")]);
    driver
}

#[tokio::test]
async fn removing_a_channel_leaves_it_and_deletes_its_bookmark() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_channel(&driver, &bare("lounge@muc.remote.test"), None)
        .await
        .expect("added");

    spaces
        .remove_channel(&driver, &bare("lounge@muc.remote.test"))
        .await
        .expect("removed");

    assert_eq!(driver.leaves(), ["lounge@muc.remote.test/alice"]);
    assert!(driver.bookmarks().is_empty());
}

#[tokio::test]
async fn removing_a_channel_without_a_bookmark_still_leaves_it() {
    let driver = two_servers();

    client()
        .remove_channel(&driver, &bare("lounge@muc.remote.test"))
        .await
        .expect("removed");

    assert_eq!(driver.leaves(), ["lounge@muc.remote.test/alice"]);
}

#[tokio::test]
async fn a_room_a_space_lists_does_not_come_back_after_the_user_removes_it() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    spaces
        .remove_channel(&driver, &bare("dev@muc.remote.test"))
        .await
        .expect("removed");

    let events = spaces
        .sync_space(&driver, &space("general"))
        .await
        .expect("sync");

    assert!(events.is_empty());
    assert!(driver.bookmarked("dev@muc.remote.test").is_none());
}

#[tokio::test]
async fn removing_a_space_unsubscribes_leaves_its_rooms_and_deletes_their_bookmarks() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    spaces
        .add_channel(&driver, &bare("lounge@muc.remote.test"), None)
        .await
        .expect("added");

    let outcome = spaces.remove_space(&driver, &space("general")).await;

    assert_eq!(outcome.unfollowed, [space("general")]);
    assert!(outcome.unsubscribe_failed.is_empty());
    assert_eq!(
        outcome.removed,
        [bare("chat@muc.remote.test"), bare("dev@muc.remote.test")]
    );
    assert!(spaces.followed().is_empty());
    driver.with(|server| assert!(server.subscriptions.is_empty()));
    assert_eq!(
        driver.leaves(),
        ["chat@muc.remote.test/alice", "dev@muc.remote.test/alice"]
    );
    // A channel the user added on its own stays.
    assert_eq!(driver.bookmarks(), ["lounge@muc.remote.test"]);
}

#[tokio::test]
async fn removing_a_space_whose_host_cannot_be_told_still_removes_it_here() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_space(&driver, &space("general"), None)
        .await
        .expect("followed");
    driver.with(|server| server.unsubscribe_error = Some("remote-server-timeout".to_owned()));

    let outcome = spaces.remove_space(&driver, &space("general")).await;

    assert_eq!(outcome.unsubscribe_failed, [space("general")]);
    assert!(spaces.followed().is_empty());
    assert_eq!(outcome.removed.len(), 2);
    assert!(driver.bookmarks().is_empty());
}

#[tokio::test]
async fn removing_a_server_removes_its_spaces_and_every_bookmarked_room_on_it() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_everything(&driver, "remote.test")
        .await
        .expect("added");
    // A room on another server stays.
    spaces
        .add_channel(&driver, &bare("other@muc.other.test"), None)
        .await
        .expect("added");

    let outcome = spaces
        .remove_server(&driver, "remote.test")
        .await
        .expect("removed");

    assert_eq!(outcome.unfollowed, [space("general")]);
    assert_eq!(
        outcome.removed,
        [
            bare("chat@muc.remote.test"),
            bare("dev@muc.remote.test"),
            bare("lounge@muc.remote.test"),
        ]
    );
    assert!(outcome.failed.is_empty());
    assert!(spaces.followed().is_empty());
    assert_eq!(driver.bookmarks(), ["other@muc.other.test"]);
    driver.with(|server| assert!(server.subscriptions.is_empty()));
}

#[tokio::test]
async fn removing_a_server_given_a_service_host_removes_the_server() {
    let driver = two_servers();
    let spaces = client();
    spaces
        .add_everything(&driver, "remote.test")
        .await
        .expect("added");

    let outcome = spaces
        .remove_server(&driver, "muc.remote.test")
        .await
        .expect("removed");

    assert_eq!(outcome.unfollowed, [space("general")]);
    assert!(driver.bookmarks().is_empty());
}

#[tokio::test]
async fn removing_something_that_is_not_a_server_is_refused() {
    let driver = two_servers();

    let result = client().remove_server(&driver, "not a domain").await;

    assert!(result.is_err());
    assert_eq!(driver.iq_count(), 0);
}
