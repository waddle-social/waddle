//! How an attendee at another tenant of the same server process learns of a
//! meeting room (#1571): the room sends it a mediated invitation (XEP-0045
//! §7.8.2) over the in-process route between tenants, because it can read
//! neither the calendar nor a bookmark of this tenant.
//!
//! The server runs the production S2S router, whose loopback carries the
//! invitation: `bob@localhost` organises, `gus@second.test` is invited.
#![cfg(feature = "test-support")]

use crate::co_hosted_tenant_federation::{tenant, Client, Server, ARRIVES};

use super::proto_calendar_authorship_ws::{attribute, event_id, retract};
use super::proto_calendar_meeting_ws::{
    affiliation, enter, meeting_room, publish, publish_request, refused, schedule, Draft,
};

use std::time::Duration;

use jid::{BareJid, FullJid, Jid};
use waddle_broker_core::identity::TenantId;
use waddle_s2s::destination::{
    offer_stanza, RemoteDestination, StanzaOffer, UnroutableReason, REMOTE_ROUTE_OFFER_TIMEOUT,
};
use waddle_s2s::s2s::route::{
    AccountWork, CarriedPrincipal, LocalAccounts, ProfileRequest, RemotePrincipal, StreamEvidence,
};
use waddle_server::test_support::WebSocketLocalAccounts;
use waddle_ws_test_support::iq::{round_trip, send_iq, send_stanza};
use waddle_ws_test_support::stanza::{get, is_result, own_set, pubsub_items, result_payload};
use waddle_xmpp::pubsub::NodeConfig;
use waddle_xmpp::Stanza;
use waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::minidom::Element;
use xmpp_parsers::ns;
use xmpp_parsers::presence::{Presence, Type as PresenceType};

const BOB: &str = "bob@localhost";
const GUS: &str = "gus@second.test";
/// A room of `localhost`, and an occupant of it.
const ROOM: &str = "event-1@muc.localhost";
const OCCUPANT: &str = "event-1@muc.localhost/bob";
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
    let draft = Draft {
        summary: "Planning",
        attendees: &["nobody@second.test"],
        dedicated: true,
        room: None,
    };
    // Read from the publish on: a refusal can arrive before its answer.
    send_iq(&mut bob.0, publish_request(&id, &draft)).await;
    assert_eq!(bob.receives(QUIET, refused_message).await, None);
    let room = meeting_room(&mut bob.0, &id).await;
    let entered = enter(&mut bob.0, &room, "bob").await;
    assert_eq!(affiliation(&entered), Some("owner"));
    assert_eq!(bob.receives(QUIET, refused_message).await, None);
}

fn refused_message(stanza: &Element) -> bool {
    stanza.name() == "message" && refused(stanza)
}

/// An organiser who cancels and schedules again gets a new room each time,
/// but not a new supply of invitations: they are counted for the organiser,
/// 64 in a day.
#[tokio::test]
async fn cancelling_and_scheduling_again_sends_no_endless_invitations() {
    let server = hosting().await;
    let mut bob = bob(&server).await;
    let mut gus = gus(&server).await;
    let others: Vec<String> = (0..31).map(|n| format!("zoe-{n}@second.test")).collect();
    let mut listed = vec![GUS];
    listed.extend(others.iter().map(String::as_str));

    for round in 1..=3 {
        let id = event_id();
        let answer = schedule(&mut bob.0, &id, &listed).await;
        assert!(is_result(&answer), "{answer:?}");
        let room = meeting_room(&mut bob.0, &id).await;
        let expected = (round <= 2).then(|| (room.clone(), BOB.to_owned()));
        let budget = if round <= 2 { ARRIVES } else { QUIET };
        assert_eq!(invitation(&mut gus, budget).await, expected, "{round}");
        // The membership does not depend on the invitation.
        let entered = enter(&mut gus.0, &room, GUS).await;
        assert_eq!(affiliation(&entered), Some("member"), "{entered:?}");
        let answer = retract(&mut bob.0, &id).await;
        assert!(is_result(&answer), "{answer:?}");
    }
}

/// `<message/>` from `from` to Gus with a mediated invitation that says it
/// is for `inviter`.
fn invite_from(from: &str, inviter: &str) -> Message {
    let mut message = Message::new(Some(GUS.parse().expect("address")));
    message.from = Some(from.parse().expect("address"));
    message.type_ = MessageType::Normal;
    message.payloads.push(
        Element::builder("x", ns::MUC_USER)
            .append(
                Element::builder("invite", ns::MUC_USER)
                    .attr(attribute("from"), inviter)
                    .build(),
            )
            .build(),
    );
    message
}

/// Only a room invites: an account that writes the invitation itself, in
/// anybody's name, reaches nobody.
#[tokio::test]
async fn an_account_cannot_send_a_room_s_invitation() {
    let server = hosting().await;
    let mut bob = bob(&server).await;
    let mut gus = gus(&server).await;
    send_stanza(
        &mut bob.0,
        invite_from("bob@localhost/desk", "carol@localhost"),
    )
    .await;
    assert!(bob.receives(ARRIVES, refused_message).await.is_some());
    assert_eq!(invitation(&mut gus, QUIET).await, None);
}

/// The route between tenants takes an invitation from the bare address of a
/// room at a served MUC service, and from nothing else.
#[tokio::test]
async fn the_route_takes_an_invitation_from_a_room_alone() {
    let server = hosting().await;
    let mut gus = gus(&server).await;
    let home: BareJid = "localhost".parse().expect("address");
    let cases = [
        ("planning@community.localhost", false),
        ("bob@localhost", false),
        ("muc.localhost", false),
        ("event-1@muc.localhost/bob", false),
        ("event-1@muc.localhost", true),
    ];
    for (from, taken) in cases {
        let outcome = offer_stanza(
            server.state.deps.remote_route.as_ref(),
            RemoteDestination::unclassified(GUS.parse().expect("address")),
            Stanza::Message(invite_from(from, BOB)),
            home.domain(),
            REMOTE_ROUTE_OFFER_TIMEOUT,
        )
        .await;
        match outcome {
            StanzaOffer::Accepted => assert!(taken, "{from}"),
            StanzaOffer::Refused { reason, .. } => {
                assert!(!taken, "{from}");
                assert_eq!(reason, UnroutableReason::RefusedByPolicy, "{from}");
            }
            other => panic!("{from}: {other:?}"),
        }
    }
    let arrived = invitation(&mut gus, ARRIVES).await;
    assert_eq!(
        arrived,
        Some(("event-1@muc.localhost".to_owned(), BOB.to_owned()))
    );
    assert_eq!(invitation(&mut gus, QUIET).await, None);
}

/// What a room of `localhost` sends, as the route between the tenants hands
/// it to Gus's side.
fn room_principal(from: &str) -> RemotePrincipal {
    let own = StreamEvidence::co_hosted();
    let principal = RemotePrincipal::carried(CarriedPrincipal {
        address: from.parse().expect("address"),
        strength: own.strength(),
        trust_profile: own.trust_profile(),
        generation: uuid::Uuid::nil(),
    });
    principal.expect("a canonical address")
}

/// The receiving side does not rely on the sending one: of all that could
/// come from a co-hosted room's address, it takes the bare room's invitation.
#[tokio::test]
async fn the_invitee_s_side_takes_no_other_stanza_from_a_co_hosted_room() {
    let server = hosting().await;
    let mut gus_client = gus(&server).await;
    let accounts = WebSocketLocalAccounts::new(&server.state);
    let gus: Jid = GUS.parse().expect("address");

    let message = |from: &str, type_: MessageType, text: &str| {
        let mut message = Message::new(Some(gus.clone()));
        message.from = Some(from.parse().expect("address"));
        message.type_ = type_;
        message.bodies.insert(Lang::new(), text.to_owned());
        Stanza::Message(message)
    };
    let mut subscribe = Presence::new(PresenceType::Subscribe);
    subscribe.from = Some(ROOM.parse().expect("address"));
    subscribe.to = Some(gus.clone());
    let refused = [
        (ROOM, message(ROOM, MessageType::Chat, "chat")),
        (ROOM, message(ROOM, MessageType::Normal, "normal")),
        (ROOM, message(ROOM, MessageType::Headline, "headline")),
        (OCCUPANT, message(OCCUPANT, MessageType::Chat, "private")),
        (OCCUPANT, Stanza::Message(invite_from(OCCUPANT, BOB))),
        (ROOM, Stanza::Presence(subscribe)),
    ];
    let mut taken = Vec::new();
    for (from, stanza) in refused {
        let principal = room_principal(from);
        let case = format!("{stanza:?}");
        let answers = accounts
            .receive(&principal, &gus, stanza, &AccountWork::new())
            .await;
        let arrived = gus_client
            .receives(Duration::from_millis(500), |stanza| {
                stanza
                    .attr("from")
                    .is_some_and(|from| from.starts_with(ROOM))
            })
            .await;
        if arrived.is_some() || !answers.is_empty() {
            taken.push(case);
        }
    }
    assert!(taken.is_empty(), "{taken:#?}");

    let invite = Stanza::Message(invite_from(ROOM, BOB));
    accounts
        .receive(&room_principal(ROOM), &gus, invite, &AccountWork::new())
        .await;
    let arrived = invitation(&mut gus_client, ARRIVES).await;
    assert_eq!(arrived, Some((ROOM.to_owned(), BOB.to_owned())));
}

/// A room asks an account of another tenant nothing: neither a resource,
/// whatever room it is in, nor the account's profile.
#[tokio::test]
async fn the_invitee_s_side_answers_no_request_of_a_co_hosted_room() {
    let server = hosting().await;
    let _gus = gus(&server).await;
    let accounts = WebSocketLocalAccounts::new(&server.state);
    let phone: FullJid = "gus@second.test/phone".parse().expect("address");
    let gus = phone.to_bare();

    let mut taken = Vec::new();
    for from in [ROOM, OCCUPANT] {
        let principal = room_principal(from);
        if accounts.admits(&principal, &gus) {
            taken.push(format!("{from} is admitted"));
        }
        for occupies in [true, false] {
            if accounts.admits_request(&principal, &phone, occupies).await {
                taken.push(format!("{from} asks a resource ({occupies})"));
            }
        }
        let mut read = get("nick", GUS, pubsub_items(ns::NICK));
        if let Iq::Get { from: sender, .. } = &mut read {
            *sender = Some(from.parse().expect("address"));
        }
        let answer = accounts
            .answer_bare_request(&principal, &gus, read, ProfileRequest::NickItems)
            .await;
        if let Some(answer) = answer {
            taken.push(format!("{from} reads a profile: {answer:?}"));
        }
    }
    assert!(taken.is_empty(), "{taken:#?}");
}

/// A server with one tenant has no visitors to invite, and does not say it
/// has.
#[tokio::test]
async fn a_server_with_one_tenant_offers_no_visitors() {
    let server = Server::start(&[]).await;
    let mut solo = server
        .client("example.com", "example.com", "solo", "desk")
        .await;
    let query = Element::builder("query", ns::DISCO_INFO).build();
    let info = round_trip(&mut solo.0, get("home", "example.com", query)).await;
    assert!(is_result(&info), "{info:?}");
    let features = result_payload(&info).expect("the disco#info payload");
    assert!(!features
        .children()
        .any(|child| child.attr("var") == Some("urn:waddle:meeting:0#visitors")));
}
