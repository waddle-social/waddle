//! Browsing a server: its services, Spaces, rooms and loose rooms.

use crate::discovery::{DiscoIdentity, DiscoInfoResult, MUC_NS, PUBSUB_NS, SPACES_NS};
use crate::remote_spaces::{
    browse_server, choose_services, parse_server_domain, room_is_hosted_by, server_domain,
    RemoteSpaceError, RoomHosting,
};

use super::fake::{bare, FakeDriver, MUC, SPACES};

fn info(identity: (&str, &str), features: &[&str]) -> DiscoInfoResult {
    DiscoInfoResult {
        jid: String::new(),
        node: None,
        identities: vec![DiscoIdentity {
            category: identity.0.to_owned(),
            identity_type: identity.1.to_owned(),
            name: None,
        }],
        features: features
            .iter()
            .map(|feature| (*feature).to_owned())
            .collect(),
        forms: Vec::new(),
    }
}

#[tokio::test]
async fn browsing_lists_spaces_with_their_rooms_and_the_rooms_no_space_holds() {
    let driver = FakeDriver::remote(&[
        (
            "general",
            "General",
            &[
                ("chat@muc.remote.test", Some("Chat")),
                ("dev@muc.remote.test", None),
            ],
        ),
        (
            "ops",
            "Operations",
            &[("alerts@muc.remote.test", Some("Alerts"))],
        ),
    ]);
    driver.set_muc_rooms(&[
        ("chat@muc.remote.test", "Chat"),
        ("dev@muc.remote.test", "Dev"),
        ("alerts@muc.remote.test", "Alerts"),
        ("lounge@muc.remote.test", "Lounge"),
    ]);

    let listing = browse_server(&driver, "Remote.Test.")
        .await
        .expect("browse");

    assert_eq!(listing.services.domain.as_str(), "remote.test");
    assert_eq!(listing.services.muc, Some(bare(MUC)));
    assert_eq!(listing.services.spaces, Some(bare(SPACES)));
    let titles: Vec<_> = listing
        .spaces
        .iter()
        .map(|space| (space.address.node.as_str(), space.title.as_deref()))
        .collect();
    assert_eq!(
        titles,
        [("general", Some("General")), ("ops", Some("Operations"))]
    );
    assert_eq!(
        listing.spaces[0].description.as_deref(),
        Some("About General")
    );
    let general = listing.spaces[0].rooms.as_ref().expect("rooms read");
    // The Space's image item is not a room.
    assert_eq!(general.len(), 2);
    assert_eq!(general[0].jid, bare("chat@muc.remote.test"));
    assert_eq!(general[0].name.as_deref(), Some("Chat"));
    assert_eq!(general[1].name, None);
    assert!(general.iter().all(|room| room.joinable()));
    // Only the room no Space holds is loose.
    let loose: Vec<_> = listing
        .loose_rooms
        .iter()
        .map(|room| room.jid.clone())
        .collect();
    assert_eq!(loose, [bare("lounge@muc.remote.test")]);
    assert_eq!(listing.loose_rooms[0].name.as_deref(), Some("Lounge"));
}

#[tokio::test]
async fn a_room_a_space_lists_on_another_server_is_flagged_not_joinable() {
    let driver = FakeDriver::remote(&[(
        "general",
        "General",
        &[
            ("chat@muc.remote.test", Some("Chat")),
            ("elsewhere@muc.other.test", Some("Elsewhere")),
        ],
    )]);
    driver.set_muc_rooms(&[]);

    let listing = browse_server(&driver, "remote.test").await.expect("browse");

    let rooms = listing.spaces[0].rooms.as_ref().expect("rooms read");
    assert_eq!(rooms[0].hosting, RoomHosting::Hosted);
    assert!(rooms[0].joinable());
    assert_eq!(rooms[1].hosting, RoomHosting::OtherServer);
    assert!(!rooms[1].joinable());
}

#[tokio::test]
async fn nodes_that_are_not_spaces_are_not_offered() {
    let driver = FakeDriver::remote(&[("general", "General", &[])]);
    driver.with(|server| {
        let listed = server
            .items
            .get_mut(&(SPACES.to_owned(), None))
            .expect("spaces listed");
        listed.push((SPACES.to_owned(), Some("feed".to_owned()), None));
    });
    driver.set_muc_rooms(&[]);

    let listing = browse_server(&driver, "remote.test").await.expect("browse");

    let nodes: Vec<_> = listing
        .spaces
        .iter()
        .map(|space| space.address.node.as_str())
        .collect();
    assert_eq!(nodes, ["general"]);
}

#[tokio::test]
async fn a_space_whose_rooms_cannot_be_read_is_listed_without_rooms() {
    let driver = FakeDriver::remote(&[("general", "General", &[("chat@muc.remote.test", None)])]);
    driver.set_muc_rooms(&[("chat@muc.remote.test", "Chat")]);
    driver.with(|server| {
        server
            .unreadable
            .insert((SPACES.to_owned(), "general".to_owned()));
    });

    let listing = browse_server(&driver, "remote.test").await.expect("browse");

    assert_eq!(listing.spaces.len(), 1);
    assert_eq!(listing.spaces[0].rooms, None);
    // The room is in no readable Space, so it is offered on its own.
    assert_eq!(listing.loose_rooms.len(), 1);
}

#[tokio::test]
async fn a_server_with_no_spaces_service_lists_only_its_rooms() {
    let driver = FakeDriver::remote(&[]);
    driver.with(|server| {
        server.items.insert(
            ("remote.test".to_owned(), None),
            vec![(MUC.to_owned(), None, None)],
        );
    });
    driver.set_muc_rooms(&[("lounge@muc.remote.test", "Lounge")]);

    let listing = browse_server(&driver, "remote.test").await.expect("browse");

    assert_eq!(listing.services.spaces, None);
    assert!(listing.spaces.is_empty());
    assert_eq!(listing.loose_rooms.len(), 1);
}

#[tokio::test]
async fn a_component_that_does_not_answer_is_skipped() {
    let driver = FakeDriver::remote(&[("general", "General", &[])]);
    driver.with(|server| {
        let listed = server
            .items
            .get_mut(&("remote.test".to_owned(), None))
            .expect("domain listed");
        listed.insert(0, ("gone.remote.test".to_owned(), None, None));
    });
    driver.set_muc_rooms(&[]);

    let listing = browse_server(&driver, "remote.test").await.expect("browse");

    assert_eq!(listing.services.spaces, Some(bare(SPACES)));
}

#[tokio::test]
async fn browsing_something_that_is_not_a_domain_is_refused_before_any_request() {
    let driver = FakeDriver::default();

    for input in [
        "",
        "  ",
        "alice@remote.test",
        "remote.test/room",
        "two words",
    ] {
        let error = browse_server(&driver, input).await.expect_err("refused");
        assert!(matches!(error, RemoteSpaceError::InvalidDomain { .. }));
    }
    assert_eq!(driver.iq_count(), 0);
}

#[tokio::test]
async fn a_server_that_refuses_its_own_listing_is_an_error() {
    let driver = FakeDriver::default();

    let error = browse_server(&driver, "remote.test")
        .await
        .expect_err("refused");

    assert!(matches!(error, RemoteSpaceError::Client(_)));
}

#[test]
fn the_spaces_service_is_the_one_that_lists_the_feature_then_the_one_named_spaces() {
    let domain = parse_server_domain("remote.test").expect("domain");
    let answers = vec![
        (
            bare("muc.remote.test"),
            info(("conference", "text"), &[MUC_NS]),
        ),
        (
            bare("pubsub.remote.test"),
            info(("pubsub", "service"), &[PUBSUB_NS]),
        ),
        (
            bare("spaces.remote.test"),
            info(("pubsub", "service"), &[PUBSUB_NS]),
        ),
    ];
    let chosen = choose_services(domain.clone(), &answers);
    assert_eq!(chosen.spaces, Some(bare("spaces.remote.test")));
    assert_eq!(chosen.muc, Some(bare("muc.remote.test")));

    let with_feature = vec![
        (
            bare("spaces.remote.test"),
            info(("pubsub", "service"), &[PUBSUB_NS]),
        ),
        (
            bare("community.remote.test"),
            info(("pubsub", "service"), &[PUBSUB_NS, SPACES_NS]),
        ),
    ];
    assert_eq!(
        choose_services(domain, &with_feature).spaces,
        Some(bare("community.remote.test"))
    );
}

#[test]
fn a_service_host_belongs_to_the_server_without_its_service_label() {
    let host = |value: &str| parse_server_domain(value).expect("domain");
    assert_eq!(
        server_domain(&host("muc.example.org")).as_str(),
        "example.org"
    );
    assert_eq!(
        server_domain(&host("spaces.example.org")).as_str(),
        "example.org"
    );
    assert_eq!(
        server_domain(&host("chat.example.org")).as_str(),
        "chat.example.org"
    );
    assert_eq!(server_domain(&host("muc.org")).as_str(), "muc.org");
    assert!(room_is_hosted_by(
        &bare("a@muc.example.org"),
        &host("example.org")
    ));
    assert!(!room_is_hosted_by(
        &bare("a@muc.other.org"),
        &host("example.org")
    ));
}
