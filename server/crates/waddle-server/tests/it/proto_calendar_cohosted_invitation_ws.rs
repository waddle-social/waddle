//! How an attendee at another tenant of the same server process learns of a
//! meeting room (#1571): the room sends it a mediated invitation (XEP-0045
//! §7.8.2) over the in-process route between tenants, because it can read
//! neither the calendar nor a bookmark of this tenant.
//!
//! The server runs the production S2S router, whose loopback carries the
//! invitation: `bob@localhost` organises, `gus@second.test` is invited.
#![cfg(feature = "test-support")]

use crate::co_hosted_tenant_federation::{tenant, Client, Server, ARRIVES};

use super::proto_calendar_authorship_ws::{attribute, event_id};
use super::proto_calendar_meeting_ws::{
    affiliation, enter, meeting_room, publish, refused, schedule, Draft,
};

use std::time::Duration;

use waddle_broker_core::identity::TenantId;
use waddle_ws_test_support::iq::{round_trip, send_stanza};
use waddle_ws_test_support::stanza::{is_result, own_set};
use waddle_xmpp::pubsub::NodeConfig;
use waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS;
use xmpp_parsers::minidom::Element;
use xmpp_parsers::ns;
use xmpp_parsers::presence::{Presence, Type as PresenceType};

const BOB: &str = "bob@localhost";
const GUS: &str = "gus@second.test";
/// How long a case waits before concluding that nothing arrives.
const QUIET: Duration = Duration::from_secs(2);

async fn hosting() -> Server {
    let server = Server::start(&[
        tenant("example.com", "example.com"),
        tenant("localhost", "localhost"),
        tenant("second.test", "second.test"),
    ])
    .await;
    // The calendar of `localhost`, as startup provisions it.
    let host = TenantId::parse("localhost").expect("tenant id");
    let runtime = server
        .state
        .deps
        .app_state
        .tenant_runtime(&host)
        .expect("the tenant's runtime");
    let community = "community.localhost".parse().expect("community service");
    let calendar = &runtime.pubsub_storage;
    calendar
        .get_or_create_node(&community, PUBSUB_NODE_EVENTS)
        .await
        .expect("calendar node");
    calendar
        .update_node_config(
            &community,
            PUBSUB_NODE_EVENTS,
            &NodeConfig::community_calendar(),
        )
        .await
        .expect("calendar configuration");
    server
}

async fn bob(server: &Server) -> Client {
    server.client("localhost", "localhost", "bob", "desk").await
}

/// Gus, signed in and available.
async fn gus(server: &Server) -> Client {
    let mut gus = server
        .client("second.test", "second.test", "gus", "phone")
        .await;
    send_stanza(&mut gus.0, Presence::new(PresenceType::None)).await;
    gus
}

/// The room's next invitation to `client` within `budget`: the room it is
/// from and the account it invites for.
async fn invitation(client: &mut Client, budget: Duration) -> Option<(String, String)> {
    let message = client
        .receives(budget, |stanza| {
            stanza.name() == "message"
                && stanza
                    .get_child("x", ns::MUC_USER)
                    .is_some_and(|x| x.has_child("invite", ns::MUC_USER))
        })
        .await?;
    let invite = message
        .get_child("x", ns::MUC_USER)?
        .get_child("invite", ns::MUC_USER)?;
    Some((
        message.attr("from")?.to_owned(),
        invite.attr("from")?.to_owned(),
    ))
}

#[tokio::test]
async fn a_co_hosted_attendee_is_invited_by_the_room_once() {
    let server = hosting().await;
    let mut bob = bob(&server).await;
    let mut gus = gus(&server).await;

    let id = event_id();
    let answer = schedule(&mut bob.0, &id, &[GUS]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob.0, &id).await;

    let invited = invitation(&mut gus, ARRIVES).await;
    assert_eq!(invited, Some((room.clone(), BOB.to_owned())));
    let entered = enter(&mut gus.0, &room, GUS).await;
    assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");

    let edit = Draft {
        summary: "Moved",
        attendees: &[GUS],
        dedicated: true,
        room: None,
    };
    let answer = publish(&mut bob.0, &id, &edit).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(invitation(&mut gus, QUIET).await, None);
}

#[tokio::test]
async fn the_invitation_waits_for_an_attendee_who_is_offline() {
    let server = hosting().await;
    let mut bob = bob(&server).await;
    // The account exists once it has signed in.
    drop(gus(&server).await);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let id = event_id();
    let answer = schedule(&mut bob.0, &id, &[GUS]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob.0, &id).await;

    let mut gus = gus(&server).await;
    let invited = invitation(&mut gus, ARRIVES).await;
    assert_eq!(invited, Some((room, BOB.to_owned())));
}

/// Blocking the organiser (XEP-0191) keeps their invitations away, as it
/// does between accounts of one tenant.
#[tokio::test]
async fn an_attendee_who_blocks_the_organiser_gets_no_invitation() {
    let server = hosting().await;
    let mut bob = bob(&server).await;
    let mut gus = gus(&server).await;
    let blocked = Element::builder("block", ns::BLOCKING)
        .append(
            Element::builder("item", ns::BLOCKING)
                .attr(attribute("jid"), BOB)
                .build(),
        )
        .build();
    let answer = round_trip(&mut gus.0, own_set("block-bob", blocked)).await;
    assert!(is_result(&answer), "{answer:?}");

    let id = event_id();
    let answer = schedule(&mut bob.0, &id, &[GUS]).await;
    assert!(is_result(&answer), "{answer:?}");
    assert_eq!(invitation(&mut gus, QUIET).await, None);
}

/// Nobody is told whether the account of an invited address exists.
#[tokio::test]
async fn inviting_an_address_without_an_account_looks_the_same() {
    let server = hosting().await;
    let mut bob = bob(&server).await;

    let id = event_id();
    let answer = schedule(&mut bob.0, &id, &["nobody@second.test"]).await;
    assert!(is_result(&answer), "{answer:?}");
    let room = meeting_room(&mut bob.0, &id).await;
    let entered = enter(&mut bob.0, &room, "bob").await;
    assert_eq!(affiliation(&entered), Some("owner"));
    let heard = bob
        .receives(QUIET, |stanza| stanza.name() == "message")
        .await
        .filter(refused);
    assert_eq!(heard, None);
}
