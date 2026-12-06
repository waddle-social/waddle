//! Accounts of two tenants of one process reach each other as accounts of
//! two servers do (RFC 6121, ADR-0021): the S2S router carries their
//! stanzas over its in-process loopback, so the same account side decides
//! them as it decides a remote server's. Messages, presence subscriptions
//! and their presence, IQ requests to a full JID and XEP-0191 blocks all
//! behave across tenants as they do across servers.
#![cfg(feature = "test-support")]

use std::time::Duration;

use minidom::Element;

use crate::co_hosted_tenant_federation::{Client, Server};

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

const ARRIVES: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_secs(1);
const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@rawkode.chat";
const NS_BLOCKING: &str = "urn:xmpp:blocking";
const NS_PING: &str = "urn:xmpp:ping";

async fn alice(server: &Server) -> Client {
    server
        .client("example.com", "example.com", "alice", "desk")
        .await
}

async fn bob(server: &Server) -> Client {
    server
        .client("waddle.rawkode.chat", "rawkode.chat", "bob", "desk")
        .await
}

fn chat(to: &str, id: &str, text: &str) -> Element {
    Element::builder("message", "jabber:client")
        .attr(attr!("to"), to)
        .attr(attr!("type"), "chat")
        .attr(attr!("id"), id)
        .append(
            Element::builder("body", "jabber:client")
                .append(text)
                .build(),
        )
        .build()
}

fn presence(to: Option<&str>, kind: Option<&str>, id: &str) -> Element {
    let mut builder = Element::builder("presence", "jabber:client").attr(attr!("id"), id);
    if let Some(to) = to {
        builder = builder.attr(attr!("to"), to);
    }
    if let Some(kind) = kind {
        builder = builder.attr(attr!("type"), kind);
    }
    builder.build()
}

fn ping(to: &str, id: &str) -> Element {
    Element::builder("iq", "jabber:client")
        .attr(attr!("type"), "get")
        .attr(attr!("id"), id)
        .attr(attr!("to"), to)
        .append(Element::builder("ping", NS_PING).build())
        .build()
}

/// An IQ to the client's own account, which carries no `to`.
async fn to_server(client: &mut Client, kind: &str, id: &str, payload: Element) -> Element {
    client
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), kind)
                .attr(attr!("id"), id)
                .append(payload)
                .build(),
        )
        .await;
    client
        .receives(ARRIVES, |stanza| {
            stanza.name() == "iq" && stanza.attr("id") == Some(id)
        })
        .await
        .expect("the answer to the request")
}

fn error_condition(stanza: &Element) -> Option<String> {
    stanza
        .get_child("error", "jabber:client")?
        .children()
        .find(|child| child.ns() == "urn:ietf:params:xml:ns:xmpp-stanzas" && child.name() != "text")
        .map(|child| child.name().to_owned())
}

/// Alice and Bob subscribe to each other, each approving the other.
async fn befriend(alice: &mut Client, bob: &mut Client) {
    // A resource that asked for the roster is told of its changes.
    for client in [&mut *alice, &mut *bob] {
        let roster = to_server(
            client,
            "get",
            "roster",
            Element::builder("query", "jabber:iq:roster").build(),
        )
        .await;
        assert_eq!(roster.attr("type"), Some("result"), "{roster:?}");
    }
    alice.send(presence(None, None, "a-up")).await;
    bob.send(presence(None, None, "b-up")).await;
    for (from, to, to_jid, from_jid) in [(0, 1, BOB, ALICE), (1, 0, ALICE, BOB)] {
        let (asker, approver) = if from == 0 {
            (&mut *alice, &mut *bob)
        } else {
            (&mut *bob, &mut *alice)
        };
        let _ = to;
        asker
            .send(presence(Some(to_jid), Some("subscribe"), "ask"))
            .await;
        let asked = approver
            .receives(ARRIVES, |stanza| {
                stanza.name() == "presence" && stanza.attr("type") == Some("subscribe")
            })
            .await
            .expect("the subscription request arrives");
        assert_eq!(asked.attr("from"), Some(from_jid));
        approver
            .send(presence(Some(from_jid), Some("subscribed"), "ok"))
            .await;
        let approved = asker
            .receives(ARRIVES, |stanza| {
                stanza.name() == "presence" && stanza.attr("type") == Some("subscribed")
            })
            .await
            .expect("the approval arrives");
        assert_eq!(approved.attr("from"), Some(to_jid));
    }
}

#[tokio::test]
async fn chat_messages_flow_both_ways_between_accounts_of_two_tenants() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;

    alice.send(chat(BOB, "m1", "hello bob")).await;
    let received = bob
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("m1"))
        .await
        .expect("bob receives alice's message");
    assert_eq!(received.attr("from"), Some("alice@example.com/desk"));

    bob.send(chat("alice@example.com/desk", "m2", "hello alice"))
        .await;
    let reply = alice
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("m2"))
        .await
        .expect("alice receives bob's reply");
    assert_eq!(reply.attr("from"), Some("bob@rawkode.chat/desk"));
}

#[tokio::test]
async fn a_subscription_across_tenants_shares_presence() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;
    befriend(&mut alice, &mut bob).await;

    alice.send(presence(None, None, "a-again")).await;
    let seen = bob
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some("alice@example.com/desk")
                && stanza.attr("type").is_none()
        })
        .await;
    assert!(seen.is_some(), "bob sees alice's presence");
    bob.send(presence(None, None, "b-again")).await;
    let seen = alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "presence"
                && stanza.attr("from") == Some("bob@rawkode.chat/desk")
                && stanza.attr("type").is_none()
        })
        .await;
    assert!(seen.is_some(), "alice sees bob's presence");
}

#[tokio::test]
async fn an_iq_to_a_full_jid_of_another_tenant_needs_a_subscription() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;

    let refused = alice
        .iq(
            "get",
            "bob@rawkode.chat/desk",
            "p1",
            Element::builder("ping", NS_PING).build(),
        )
        .await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        error_condition(&refused).as_deref(),
        Some("service-unavailable")
    );

    befriend(&mut alice, &mut bob).await;
    alice.send(ping("bob@rawkode.chat/desk", "p2")).await;
    // Bob's resource receives the request as Alice's and answers it.
    let request = bob
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("p2"))
        .await
        .expect("bob's resource receives the ping");
    assert_eq!(request.attr("from"), Some("alice@example.com/desk"));
    bob.send(
        Element::builder("iq", "jabber:client")
            .attr(attr!("type"), "result")
            .attr(attr!("id"), "p2")
            .attr(attr!("to"), "alice@example.com/desk")
            .build(),
    )
    .await;
    let answered = alice
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("p2"))
        .await
        .expect("the ping is answered");
    assert_eq!(answered.attr("type"), Some("result"), "{answered:?}");
}

#[tokio::test]
async fn an_account_that_blocks_one_of_another_tenant_hears_nothing_from_it() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;

    let blocked = to_server(
        &mut alice,
        "set",
        "block",
        Element::builder("block", NS_BLOCKING)
            .append(
                Element::builder("item", NS_BLOCKING)
                    .attr(attr!("jid"), BOB)
                    .build(),
            )
            .build(),
    )
    .await;
    assert_eq!(blocked.attr("type"), Some("result"), "{blocked:?}");

    bob.send(chat("alice@example.com/desk", "m-blocked", "psst"))
        .await;
    let leaked = alice
        .receives(QUIET, |stanza| stanza.attr("id") == Some("m-blocked"))
        .await;
    assert!(
        leaked.is_none(),
        "a blocked sender reaches nobody: {leaked:?}"
    );
}

fn jmi(to: &str, id: &str, child: Element) -> Element {
    Element::builder("message", "jabber:client")
        .attr(attr!("to"), to)
        .attr(attr!("type"), "chat")
        .attr(attr!("id"), id)
        .append(child)
        .build()
}

/// XEP-0353: a call offered by an account of one tenant, and its `finish`
/// from the callee at another, are both delivered: a call message from
/// another tenant is decided for the recipient alone, as one from another
/// server is.
#[tokio::test]
async fn a_call_offer_and_its_finish_cross_tenants() {
    const NS_JMI: &str = "urn:xmpp:jingle-message:0";
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;

    let propose = Element::builder("propose", NS_JMI)
        .attr(attr!("id"), "call-1")
        .append(
            Element::builder("description", "urn:xmpp:jingle:apps:rtp:1")
                .attr(attr!("media"), "audio")
                .build(),
        )
        .build();
    alice.send(jmi(BOB, "jmi-propose", propose)).await;
    let offered = bob
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("jmi-propose"))
        .await;
    assert!(offered.is_some(), "bob receives the call offer");

    let finish = Element::builder("finish", NS_JMI)
        .attr(attr!("id"), "call-1")
        .build();
    bob.send(jmi(ALICE, "jmi-finish", finish)).await;
    let finished = alice
        .receives(ARRIVES, |stanza| stanza.attr("id") == Some("jmi-finish"))
        .await;
    assert!(finished.is_some(), "alice receives the finish");
}

#[tokio::test]
async fn a_pep_notification_reaches_a_subscribed_contact_of_another_tenant() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;
    befriend(&mut alice, &mut bob).await;

    // XEP-0163 §4.3: the publisher's service notifies the contact's bare
    // JID, as it would a contact at another server.
    let nick = Element::builder("pubsub", "http://jabber.org/protocol/pubsub")
        .append(
            Element::builder("publish", "http://jabber.org/protocol/pubsub")
                .attr(attr!("node"), "http://jabber.org/protocol/nick")
                .append(
                    Element::builder("item", "http://jabber.org/protocol/pubsub")
                        .attr(attr!("id"), "current")
                        .append(
                            Element::builder("nick", "http://jabber.org/protocol/nick")
                                .append("Alice")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let published = to_server(&mut alice, "set", "pub", nick).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    let event = bob
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message"
                && stanza.attr("from") == Some(ALICE)
                && stanza.children().any(|child| {
                    child.name() == "event"
                        && child.ns() == "http://jabber.org/protocol/pubsub#event"
                })
        })
        .await;
    assert!(event.is_some(), "bob is notified of alice's nick");
}

#[tokio::test]
async fn a_blocked_contact_of_another_tenant_gets_no_pep_notification() {
    let server = Server::hosting().await;
    let mut alice = alice(&server).await;
    let mut bob = bob(&server).await;
    befriend(&mut alice, &mut bob).await;
    // Bob blocks Alice: his side drops what she sends, notifications too.
    let blocked = to_server(
        &mut bob,
        "set",
        "block",
        Element::builder("block", NS_BLOCKING)
            .append(
                Element::builder("item", NS_BLOCKING)
                    .attr(attr!("jid"), ALICE)
                    .build(),
            )
            .build(),
    )
    .await;
    assert_eq!(blocked.attr("type"), Some("result"), "{blocked:?}");
    let nick = Element::builder("pubsub", "http://jabber.org/protocol/pubsub")
        .append(
            Element::builder("publish", "http://jabber.org/protocol/pubsub")
                .attr(attr!("node"), "http://jabber.org/protocol/nick")
                .append(
                    Element::builder("item", "http://jabber.org/protocol/pubsub")
                        .attr(attr!("id"), "current")
                        .append(
                            Element::builder("nick", "http://jabber.org/protocol/nick")
                                .append("Alice B")
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .build();
    let published = to_server(&mut alice, "set", "pub2", nick).await;
    assert_eq!(published.attr("type"), Some("result"), "{published:?}");
    let leaked = bob
        .receives(QUIET, |stanza| {
            stanza.name() == "message" && stanza.attr("from") == Some(ALICE)
        })
        .await;
    assert!(
        leaked.is_none(),
        "a blocked publisher reaches nobody: {leaked:?}"
    );
}
