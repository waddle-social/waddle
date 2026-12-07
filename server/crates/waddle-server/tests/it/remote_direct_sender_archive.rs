//! The sender's half of a direct message to an account at another server
//! (ADR-0020 D7; XEP-0313, XEP-0359, XEP-0280).
//!
//! XEP-0313 views "'incoming' and 'outgoing' messages ... within the context
//! of the archived JID": a chat message `rawkode@rawkode.chat` sends to
//! `alice@example.com`, another tenant of the process reached as a remote
//! server is, is an outgoing message of rawkode's own archive, as one to an
//! account of its own server is. Its inbox lists the conversation without an
//! unread message, its other Carbons-enabled resource receives a `<sent/>`
//! carbon carrying the archive's `<stanza-id/>` (XEP-0313 §4.1.1), and the
//! message the recipient receives never carries that stamp.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::time::Duration;

use minidom::Element;

use crate::co_hosted_tenant_federation::{Client, Server, ARRIVES};

const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_INBOX: &str = "urn:xmpp:inbox:1";
const NS_DATA: &str = "jabber:x:data";
const NS_CARBONS: &str = "urn:xmpp:carbons:2";
const NS_SID: &str = "urn:xmpp:sid:0";

const SENDER: &str = "rawkode@rawkode.chat";
const RECIPIENT: &str = "alice@example.com";
const TEXT: &str = "hello from another server";
/// How many times a case reads again for a write that lands after delivery.
const ATTEMPTS: usize = 30;

async fn online(
    server: &Server,
    host: &str,
    domain: &str,
    localpart: &str,
    resource: &str,
) -> Client {
    let mut client = server.client(host, domain, localpart, resource).await;
    client
        .send(Element::builder("presence", "jabber:client").build())
        .await;
    client
}

async fn sender(server: &Server, resource: &str) -> Client {
    online(
        server,
        "waddle.rawkode.chat",
        "rawkode.chat",
        "rawkode",
        resource,
    )
    .await
}

fn body(message: &Element) -> Option<String> {
    message
        .get_child("body", "jabber:client")
        .map(Element::text)
}

/// The `by` of each `<stanza-id/>` `message` carries.
fn stamped_by(message: &Element) -> Vec<String> {
    message
        .children()
        .filter(|child| child.is("stanza-id", NS_SID))
        .filter_map(|child| child.attr("by").map(str::to_owned))
        .collect()
}

/// Send the message from the sender's `web` resource and wait until the
/// recipient has it; return what the recipient received.
async fn send_and_deliver(rawkode: &mut Client, alice: &mut Client) -> Element {
    rawkode
        .send(
            Element::builder("message", "jabber:client")
                .attr(attr!("to"), RECIPIENT)
                .attr(attr!("type"), "chat")
                .attr(attr!("id"), "remote-dm")
                .append(
                    Element::builder("body", "jabber:client")
                        .append(TEXT)
                        .build(),
                )
                .build(),
        )
        .await;
    alice
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some(TEXT)
        })
        .await
        .expect("the message reaches the other server's account")
}

/// The messages a XEP-0313 query of the account's own archive, filtered to
/// the conversation `with`, returns.
async fn archived_with(client: &mut Client, with: &str, id: &str) -> Vec<Element> {
    let form = Element::builder("x", NS_DATA)
        .attr(attr!("type"), "submit")
        .append(
            Element::builder("field", NS_DATA)
                .attr(attr!("var"), "FORM_TYPE")
                .attr(attr!("type"), "hidden")
                .append(Element::builder("value", NS_DATA).append(NS_MAM).build())
                .build(),
        )
        .append(
            Element::builder("field", NS_DATA)
                .attr(attr!("var"), "with")
                .append(Element::builder("value", NS_DATA).append(with).build())
                .build(),
        )
        .build();
    client
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "set")
                .attr(attr!("id"), id)
                .append(
                    Element::builder("query", NS_MAM)
                        .attr(attr!("queryid"), id)
                        .append(form)
                        .build(),
                )
                .build(),
        )
        .await;
    let mut results = Vec::new();
    loop {
        let stanza = client
            .receives(ARRIVES, |stanza| {
                (stanza.name() == "iq" && stanza.attr("id") == Some(id))
                    || (stanza.name() == "message"
                        && stanza
                            .children()
                            .any(|c| c.is("result", NS_MAM) && c.attr("queryid") == Some(id)))
            })
            .await
            .expect("the archive's answer");
        if stanza.name() == "iq" {
            assert_eq!(stanza.attr("type"), Some("result"), "{stanza:?}");
            return results;
        }
        results.extend(
            stanza
                .children()
                .filter(|c| c.is("result", NS_MAM))
                .cloned(),
        );
    }
}

/// The archived message a MAM `<result/>` forwards.
fn forwarded(result: &Element) -> Option<&Element> {
    result
        .get_child("forwarded", NS_FORWARD)?
        .children()
        .find(|child| child.name() == "message")
}

/// The entry the account's XEP-0430 inbox has for `jid`.
async fn inbox_entry(client: &mut Client, jid: &str, id: &str) -> Option<Element> {
    client
        .send(
            Element::builder("iq", "jabber:client")
                .attr(attr!("type"), "get")
                .attr(attr!("id"), id)
                .append(
                    Element::builder("inbox", NS_INBOX)
                        .attr(attr!("messages"), "false")
                        .build(),
                )
                .build(),
        )
        .await;
    let mut found = None;
    loop {
        let stanza = client
            .receives(ARRIVES, |stanza| {
                (stanza.name() == "iq" && stanza.attr("id") == Some(id))
                    || (stanza.name() == "message"
                        && stanza.children().any(|child| child.is("entry", NS_INBOX)))
            })
            .await
            .expect("the inbox answer");
        if stanza.name() == "iq" {
            return found;
        }
        if let Some(entry) = stanza
            .children()
            .find(|child| child.is("entry", NS_INBOX) && child.attr("jid") == Some(jid))
        {
            found = Some(entry.clone());
        }
    }
}

#[tokio::test]
async fn a_message_to_another_server_is_an_outgoing_message_of_the_senders_archive() {
    let server = Server::hosting().await;
    let mut alice = online(&server, "example.com", "example.com", "alice", "desk").await;
    let mut rawkode = sender(&server, "web").await;

    let delivered = send_and_deliver(&mut rawkode, &mut alice).await;
    assert!(
        !stamped_by(&delivered).contains(&SENDER.to_owned()),
        "the recipient never receives the sender archive's stamp: {delivered:?}"
    );

    let mut archived = None;
    for attempt in 0..ATTEMPTS {
        let results = archived_with(&mut rawkode, RECIPIENT, &format!("mam-{attempt}")).await;
        archived = results
            .into_iter()
            .find(|result| forwarded(result).and_then(body).as_deref() == Some(TEXT));
        if archived.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let archived = archived.expect("the sender's archive holds its own message");
    let message = forwarded(&archived).expect("the archived message");
    assert_eq!(
        message
            .attr("from")
            .map(|from| from.split('/').next().unwrap_or(from)),
        Some(SENDER),
        "an outgoing message: {archived:?}"
    );
    assert_eq!(message.attr("to"), Some(RECIPIENT), "{archived:?}");
    assert!(archived.attr("id").is_some(), "{archived:?}");
}

#[tokio::test]
async fn a_message_to_another_server_lists_the_conversation_without_an_unread_message() {
    let server = Server::hosting().await;
    let mut alice = online(&server, "example.com", "example.com", "alice", "desk").await;
    let mut rawkode = sender(&server, "web").await;

    send_and_deliver(&mut rawkode, &mut alice).await;

    let mut entry = None;
    for attempt in 0..ATTEMPTS {
        entry = inbox_entry(&mut rawkode, RECIPIENT, &format!("inbox-{attempt}")).await;
        if entry.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entry = entry.expect("the sender's inbox lists the conversation");
    assert_eq!(entry.attr("unread"), Some("0"), "{entry:?}");
}

#[tokio::test]
async fn the_sent_carbon_carries_the_senders_archive_stamp() {
    let server = Server::hosting().await;
    let mut alice = online(&server, "example.com", "example.com", "alice", "desk").await;
    let mut phone = sender(&server, "phone").await;
    let enabled = phone
        .iq(
            "set",
            SENDER,
            "carbons",
            Element::builder("enable", NS_CARBONS).build(),
        )
        .await;
    assert_eq!(enabled.attr("type"), Some("result"), "{enabled:?}");
    let mut rawkode = sender(&server, "web").await;

    send_and_deliver(&mut rawkode, &mut alice).await;

    let carbon = phone
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && stanza.get_child("sent", NS_CARBONS).is_some()
        })
        .await
        .expect("the sender's other resource receives a sent carbon");
    let copy = carbon
        .get_child("sent", NS_CARBONS)
        .and_then(|sent| sent.get_child("forwarded", NS_FORWARD))
        .and_then(|forwarded| forwarded.children().find(|child| child.name() == "message"))
        .expect("the carbon's forwarded message");
    assert_eq!(body(copy).as_deref(), Some(TEXT), "{carbon:?}");
    assert_eq!(
        stamped_by(copy),
        vec![SENDER.to_owned()],
        "the carbon carries the sender archive's stamp: {carbon:?}"
    );

    // The stamp names the archived row.
    let id = copy
        .children()
        .find(|child| child.is("stanza-id", NS_SID))
        .and_then(|stamp| stamp.attr("id"))
        .expect("a stanza-id")
        .to_owned();
    let mut found = false;
    for attempt in 0..ATTEMPTS {
        let results = archived_with(&mut rawkode, RECIPIENT, &format!("mam-id-{attempt}")).await;
        if results
            .iter()
            .any(|result| result.attr("id") == Some(id.as_str()))
        {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "the archive holds the row the carbon names");
}
