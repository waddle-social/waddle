//! The remote-space FFI surface: conversions, the platform store and the
//! verbs' behaviour with no session.

use std::sync::{Arc, Mutex};

use jid::BareJid;
use waddle_xmpp_client::discovery::SpaceNode;
use waddle_xmpp_client::remote_spaces::{
    FollowedRoom, FollowedSpace, RemoteRoom, RemoteSpace, RemoteSpaceEvent, RoomHosting,
    ServerListing, ServerServices, SpaceAddress,
};

use crate::remote_spaces_types::{
    WaddleFollowedRoom, WaddleFollowedSpace, WaddleFollowedSpaceStore, WaddleRemoteSpaceEvent,
    WaddleSpaceAddress,
};
use crate::test_support::offline_client;
use crate::WaddleError;

fn bare(jid: &str) -> BareJid {
    jid.parse().expect("test JID parses")
}

fn address(node: &str) -> WaddleSpaceAddress {
    WaddleSpaceAddress {
        service: bare("spaces.remote.test"),
        node: node.to_owned(),
    }
}

#[derive(Default, Clone)]
struct PlatformStore {
    saved: Arc<Mutex<Vec<WaddleFollowedSpace>>>,
}

impl WaddleFollowedSpaceStore for PlatformStore {
    fn load(&self, _account: BareJid) -> Vec<WaddleFollowedSpace> {
        self.saved.lock().expect("lock").clone()
    }

    fn save(&self, _account: BareJid, spaces: Vec<WaddleFollowedSpace>) {
        *self.saved.lock().expect("lock") = spaces;
    }
}

#[test]
fn a_blank_space_node_is_refused_before_anything_is_sent() {
    assert_eq!(
        address("  ").to_core().expect_err("refused"),
        WaddleError::InvalidArgument
    );
    let core = address("general").to_core().expect("core address");
    assert_eq!(core.node.as_str(), "general");
    assert_eq!(WaddleSpaceAddress::from(core), address("general"));
}

#[test]
fn a_listing_converts_with_the_joinable_flag_and_services() {
    let service = bare("spaces.remote.test");
    let listing = ServerListing {
        services: ServerServices {
            domain: jid::DomainPart::new("remote.test").expect("domain").into(),
            muc: Some(bare("muc.remote.test")),
            spaces: Some(service.clone()),
        },
        spaces: vec![RemoteSpace {
            address: SpaceAddress {
                service,
                node: SpaceNode::try_new("general").expect("node"),
            },
            title: Some("General".to_owned()),
            description: None,
            rooms: Some(vec![
                RemoteRoom {
                    jid: bare("chat@muc.remote.test"),
                    name: Some("Chat".to_owned()),
                    hosting: RoomHosting::Hosted,
                },
                RemoteRoom {
                    jid: bare("far@muc.other.test"),
                    name: None,
                    hosting: RoomHosting::OtherServer,
                },
            ]),
        }],
        loose_rooms: Vec::new(),
    };

    let ffi = crate::WaddleServerListing::from(listing);

    assert_eq!(ffi.domain, "remote.test");
    assert_eq!(ffi.muc_service, Some(bare("muc.remote.test")));
    let rooms = ffi.spaces[0].rooms.as_ref().expect("rooms");
    assert!(rooms[0].joinable);
    assert!(!rooms[1].joinable);
    assert_eq!(ffi.spaces[0].address, address("general"));
}

#[test]
fn room_events_convert_one_to_one() {
    let space = SpaceAddress {
        service: bare("spaces.remote.test"),
        node: SpaceNode::try_new("general").expect("node"),
    };
    let added = WaddleRemoteSpaceEvent::from(RemoteSpaceEvent::RoomAdded {
        space: space.clone(),
        room: bare("a@muc.remote.test"),
        name: Some("A".to_owned()),
        joined: true,
    });
    assert_eq!(
        added,
        WaddleRemoteSpaceEvent::RoomAdded {
            space: address("general"),
            room: bare("a@muc.remote.test"),
            name: Some("A".to_owned()),
            joined: true,
        }
    );
    assert_eq!(
        WaddleRemoteSpaceEvent::from(RemoteSpaceEvent::RoomRemoved {
            space: space.clone(),
            room: bare("a@muc.remote.test"),
        }),
        WaddleRemoteSpaceEvent::RoomRemoved {
            space: address("general"),
            room: bare("a@muc.remote.test"),
        }
    );
    assert_eq!(
        WaddleRemoteSpaceEvent::from(RemoteSpaceEvent::RoomRenamed {
            space,
            room: bare("a@muc.remote.test"),
            name: None,
        }),
        WaddleRemoteSpaceEvent::RoomRenamed {
            space: address("general"),
            room: bare("a@muc.remote.test"),
            name: None,
        }
    );
}

#[test]
fn a_followed_space_round_trips_and_a_blank_stored_node_is_dropped() {
    let followed = FollowedSpace {
        address: SpaceAddress {
            service: bare("spaces.remote.test"),
            node: SpaceNode::try_new("general").expect("node"),
        },
        name: Some("General".to_owned()),
        subscription_id: Some("sub-1".to_owned()),
        rooms: vec![FollowedRoom {
            jid: bare("chat@muc.remote.test"),
            name: None,
        }],
        join_new: true,
    };

    let ffi = WaddleFollowedSpace::from(followed.clone());

    assert_eq!(
        ffi.rooms,
        [WaddleFollowedRoom {
            jid: bare("chat@muc.remote.test"),
            name: None
        }]
    );
    assert_eq!(ffi.clone().into_core(), Some(followed));
    let blank = WaddleFollowedSpace {
        address: address(""),
        ..ffi
    };
    assert_eq!(blank.into_core(), None);
}

#[tokio::test]
async fn the_platform_store_supplies_the_followed_spaces() {
    let store = PlatformStore::default();
    store.saved.lock().expect("lock").push(WaddleFollowedSpace {
        address: address("general"),
        name: Some("General".to_owned()),
        subscription_id: None,
        rooms: Vec::new(),
        join_new: false,
    });
    let client = offline_client();

    assert!(client.followed_spaces().await.expect("followed").is_empty());
    client
        .set_followed_space_store(Box::new(store.clone()))
        .await;

    let followed = client.followed_spaces().await.expect("followed");
    assert_eq!(followed.len(), 1);
    assert_eq!(followed[0].address, address("general"));
}

#[tokio::test]
async fn the_verbs_need_a_session_and_a_valid_argument() {
    let client = offline_client();

    assert_eq!(
        client
            .browse_server("remote.test".to_owned())
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .add_everything("remote.test".to_owned())
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .remove_server("remote.test".to_owned())
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .add_space(address("general"), None)
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .unfollow_space(address("general"))
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .add_channel("chat@muc.remote.test".to_owned(), None)
            .await
            .expect_err("offline"),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .add_channel("not a jid".to_owned(), None)
            .await
            .expect_err("bad jid"),
        WaddleError::InvalidJid
    );
    assert_eq!(
        client
            .follow_space(address(""), None, true)
            .await
            .expect_err("blank node"),
        WaddleError::InvalidArgument
    );
}
