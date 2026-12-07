//! An account of an identity-only tenant (`rooms: []`) with its own database
//! keeps its direct messages and its PEP data like any other account: a chat
//! message it receives from an account of its own tenant or of another
//! tenant of the process, and one it sends to its own tenant, is listed in
//! its XEP-0430 inbox and returned by a XEP-0313 query of its own archive;
//! a XEP-0402 bookmark and a XEP-0490 displayed marker it publishes read
//! back after it reconnects.
//!
//! The ingress authority writes every archive row and inbox projection on
//! the deployment's database, so a tenant with its own database reads them
//! there too.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::time::Duration;

use minidom::Element;
use waddle_broker_core::identity::TenantId;
use waddle_server::auth::{NativeUserStore, RegisterRequest};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_services::TenantServicesFactory;

use crate::co_hosted_tenant_federation::{Client, Server, ARRIVES};

const NS_MAM: &str = "urn:xmpp:mam:2";
const NS_FORWARD: &str = "urn:xmpp:forward:0";
const NS_INBOX: &str = "urn:xmpp:inbox:1";
const NS_DATA: &str = "jabber:x:data";
const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_BOOKMARKS2: &str = "urn:xmpp:bookmarks:1";
const NS_MDS: &str = "urn:xmpp:mds:displayed:0";
const NS_SID: &str = "urn:xmpp:sid:0";
const MDS_STANZA_ID: &str = "mds-last-read";

const IDENTITY: &str = "rawkode.academy";
const OTHER: &str = "waddle.social";
const ALICE: &str = "alice@rawkode.academy";
const CAROL: &str = "carol@rawkode.academy";
const BOB: &str = "bob@waddle.social";
const BOOKMARKED_ROOM: &str = "lounge@muc.waddle.social";

fn tenant(tenant_id: &str, identity_only: bool) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        admins: vec![format!("admin@{tenant_id}")],
        hostnames: vec![tenant_id.to_owned()],
        rooms: identity_only.then(Vec::new),
        ..Default::default()
    }
}

/// `example.com` (the default tenant), the identity-only `rawkode.academy`
/// and `waddle.social` with the built-in rooms. As in production
/// (`server::tenant_storage`, ADR-0022), every tenant but the default one has
/// its own database and services.
async fn hosting() -> (Server, tempfile::TempDir) {
    // The server's warnings, for a failing case to show what it refused.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_test_writer()
        .try_init();
    let server = Server::start(&[
        tenant("example.com", false),
        tenant(IDENTITY, true),
        tenant(OTHER, false),
    ])
    .await;
    let dir = tempfile::tempdir().expect("tenant data directory");
    let factory = TenantServicesFactory::new(dir.path());
    for tenant_id in [IDENTITY, OTHER] {
        let tenant_id = TenantId::parse(tenant_id).expect("tenant id");
        server
            .state
            .deps
            .app_state
            .open_tenant_services(&factory, &tenant_id)
            .await
            .expect("the tenant's own services");
        let runtime = server
            .state
            .deps
            .app_state
            .tenant_runtime(&tenant_id)
            .expect("the tenant's runtime");
        assert!(
            runtime.has_own_services(),
            "{tenant_id} has its own services"
        );
    }
    (server, dir)
}

async fn online(server: &Server, domain: &str, localpart: &str, resource: &str) -> Client {
    // An account of a tenant with its own database is registered there, as
    // signing up at that tenant does; the shared fixture registers it on the
    // deployment's database, which signs it in.
    if let Some(runtime) = server
        .state
        .deps
        .app_state
        .tenant_runtime(&TenantId::parse(domain).expect("tenant id"))
        .filter(|runtime| runtime.has_own_services())
    {
        let _ = NativeUserStore::new(runtime.db.global_actor().clone())
            .register(RegisterRequest {
                username: localpart.to_owned(),
                domain: domain.to_owned(),
                password: "unused: the deployment's row signs in".to_owned(),
                email: None,
            })
            .await;
    }
    let mut client = server.client(domain, domain, localpart, resource).await;
    client
        .send(Element::builder("presence", "jabber:client").build())
        .await;
    client
}

fn body(message: &Element) -> Option<String> {
    message
        .get_child("body", "jabber:client")
        .map(Element::text)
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

/// Send `text` from `from` to `to` and wait until `recipient` has it.
async fn exchange(from: &mut Client, recipient: &mut Client, to: &str, id: &str, text: &str) {
    from.send(chat(to, id, text)).await;
    let delivered = recipient
        .receives(ARRIVES, |stanza| {
            stanza.name() == "message" && body(stanza).as_deref() == Some(text)
        })
        .await;
    assert!(delivered.is_some(), "{text:?} is delivered to {to}");
}

/// The bodies of the messages a XEP-0313 query of the account's own archive
/// returns, filtered to the conversation `with`.
async fn archived_with(client: &mut Client, with: &str, id: &str) -> Vec<String> {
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
    let mut bodies = Vec::new();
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
            return bodies;
        }
        bodies.extend(
            stanza
                .children()
                .filter(|c| c.is("result", NS_MAM))
                .flat_map(|r| r.children().filter(|c| c.is("forwarded", NS_FORWARD)))
                .flat_map(|f| f.children().filter(|c| c.name() == "message"))
                .filter_map(body),
        );
    }
}

/// The JIDs of the conversations the account's XEP-0430 inbox lists.
async fn inbox(client: &mut Client, id: &str) -> Vec<String> {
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
    let mut jids = Vec::new();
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
            assert_eq!(stanza.attr("type"), Some("result"), "{stanza:?}");
            return jids;
        }
        jids.extend(
            stanza
                .children()
                .filter(|c| c.is("entry", NS_INBOX))
                .filter_map(|entry| entry.attr("jid").map(str::to_owned)),
        );
    }
}

/// How many times a case reads again for a write that lands after delivery.
const ATTEMPTS: usize = 30;

async fn pause() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// The messages of `with` that `client`'s own archive returns, once it has
/// all of `expected` or after [`ATTEMPTS`] reads.
async fn archive_holds(client: &mut Client, with: &str, expected: &[&str]) -> Vec<String> {
    let mut last = Vec::new();
    for attempt in 0..ATTEMPTS {
        last = archived_with(client, with, &format!("mam-{with}-{attempt}")).await;
        if expected
            .iter()
            .all(|text| last.iter().any(|got| got == text))
        {
            break;
        }
        pause().await;
    }
    last
}

/// A chat message an account of another tenant sends the identity-only
/// tenant's account is in the recipient's archive and inbox, and the message
/// the identity-only account sends is in the other tenant's recipient's
/// archive.
#[tokio::test]
async fn a_cross_tenant_conversation_is_kept_by_each_recipient() {
    let (server, _dir) = hosting().await;
    let mut alice = online(&server, IDENTITY, "alice", "web").await;
    let mut bob = online(&server, OTHER, "bob", "web").await;

    exchange(&mut alice, &mut bob, BOB, "a2b", "hello from academy").await;
    exchange(&mut bob, &mut alice, ALICE, "b2a", "hello from waddle").await;

    let alices = archive_holds(&mut alice, BOB, &["hello from waddle"]).await;
    assert!(
        alices.contains(&"hello from waddle".to_owned()),
        "alice's archive with bob holds bob's message: {alices:?}"
    );
    let mut listed = Vec::new();
    for attempt in 0..ATTEMPTS {
        listed = inbox(&mut alice, &format!("inbox-bob-{attempt}")).await;
        if listed.iter().any(|jid| jid == BOB) {
            break;
        }
        pause().await;
    }
    assert!(
        listed.iter().any(|jid| jid == BOB),
        "alice's inbox lists bob: {listed:?}"
    );

    let bobs = archive_holds(&mut bob, ALICE, &["hello from academy"]).await;
    assert!(
        bobs.contains(&"hello from academy".to_owned()),
        "bob's archive with alice holds alice's message: {bobs:?}"
    );
}

/// XEP-0313 archives a conversation from the archived JID's side: the
/// message an account sends to an account of another server is an outgoing
/// message of its own archive (§ "Archives"), as one to an account of its
/// own server is.
#[tokio::test]
#[ignore = "a message routed to another server is not archived for its sender yet"]
async fn a_message_sent_to_another_tenant_is_in_the_senders_archive() {
    let (server, _dir) = hosting().await;
    let mut alice = online(&server, IDENTITY, "alice", "web").await;
    let mut bob = online(&server, OTHER, "bob", "web").await;

    exchange(&mut alice, &mut bob, BOB, "a2b", "hello from academy").await;

    let alices = archive_holds(&mut alice, BOB, &["hello from academy"]).await;
    assert!(
        alices.contains(&"hello from academy".to_owned()),
        "alice's archive with bob holds her own message: {alices:?}"
    );
}

/// A chat message between two accounts of the identity-only tenant is in the
/// inbox and the archive of each.
#[tokio::test]
async fn a_same_tenant_conversation_is_kept_by_the_identity_only_accounts() {
    let (server, _dir) = hosting().await;
    let mut alice = online(&server, IDENTITY, "alice", "web").await;
    let mut carol = online(&server, IDENTITY, "carol", "web").await;

    exchange(&mut alice, &mut carol, CAROL, "a2c", "hi carol").await;
    exchange(&mut carol, &mut alice, ALICE, "c2a", "hi alice").await;

    let mut last = Vec::new();
    let mut archived = false;
    for attempt in 0..ATTEMPTS {
        last = archived_with(&mut alice, CAROL, &format!("mam-carol-{attempt}")).await;
        if last.contains(&"hi carol".to_owned()) && last.contains(&"hi alice".to_owned()) {
            archived = true;
            break;
        }
        pause().await;
    }
    assert!(
        archived,
        "alice's archive with carol holds both messages: {last:?}"
    );

    let mut listed = Vec::new();
    let mut in_inbox = false;
    for attempt in 0..ATTEMPTS {
        listed = inbox(&mut alice, &format!("inbox-carol-{attempt}")).await;
        if listed.iter().any(|jid| jid == CAROL) {
            in_inbox = true;
            break;
        }
        pause().await;
    }
    assert!(in_inbox, "alice's inbox lists carol: {listed:?}");
}

fn field(var: &str, value: &str) -> Element {
    Element::builder("field", NS_DATA)
        .attr(attr!("var"), var)
        .append(Element::builder("value", NS_DATA).append(value).build())
        .build()
}

/// The publish-options XEP-0223 private PEP storage asks for, as XEP-0402
/// and XEP-0490 clients send them.
fn private_storage_options() -> Element {
    let form_type = Element::builder("field", NS_DATA)
        .attr(attr!("var"), "FORM_TYPE")
        .attr(attr!("type"), "hidden")
        .append(
            Element::builder("value", NS_DATA)
                .append("http://jabber.org/protocol/pubsub#publish-options")
                .build(),
        )
        .build();
    Element::builder("publish-options", NS_PUBSUB)
        .append(
            Element::builder("x", NS_DATA)
                .attr(attr!("type"), "submit")
                .append(form_type)
                .append(field("pubsub#persist_items", "true"))
                .append(field("pubsub#max_items", "max"))
                .append(field("pubsub#send_last_published_item", "never"))
                .append(field("pubsub#access_model", "whitelist"))
                .build(),
        )
        .build()
}

/// Publish `payload` as item `item_id` of `node` on the identity-only
/// account's PEP service, reconnect, and return the node's items as read
/// from a new session.
async fn published_then_read_after_reconnect(
    server: &Server,
    node: &str,
    item_id: &str,
    payload: Element,
) -> Element {
    let mut alice = online(server, IDENTITY, "alice", "web").await;
    let publish = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("publish", NS_PUBSUB)
                .attr(attr!("node"), node)
                .append(
                    Element::builder("item", NS_PUBSUB)
                        .attr(attr!("id"), item_id)
                        .append(payload)
                        .build(),
                )
                .build(),
        )
        .append(private_storage_options())
        .build();
    let answer = alice.iq("set", ALICE, "publish", publish).await;
    assert_eq!(answer.attr("type"), Some("result"), "{node}: {answer:?}");
    drop(alice);

    let mut alice = online(server, IDENTITY, "alice", "phone").await;
    let items = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("items", NS_PUBSUB)
                .attr(attr!("node"), node)
                .build(),
        )
        .build();
    let read = alice.iq("get", ALICE, "read", items).await;
    assert_eq!(read.attr("type"), Some("result"), "{node}: {read:?}");
    read
}

/// A XEP-0402 bookmark the identity-only account publishes to its PEP
/// service reads back after it reconnects.
#[tokio::test]
async fn a_bookmark_of_the_identity_only_account_survives_a_reconnect() {
    let (server, _dir) = hosting().await;
    let conference = Element::builder("conference", NS_BOOKMARKS2)
        .attr(attr!("name"), "Lounge")
        .attr(attr!("autojoin"), "true")
        .build();
    let read =
        published_then_read_after_reconnect(&server, NS_BOOKMARKS2, BOOKMARKED_ROOM, conference)
            .await;
    assert!(
        String::from(&read).contains(BOOKMARKED_ROOM),
        "the bookmark reads back after a reconnect: {read:?}"
    );
}

/// A XEP-0490 displayed marker the identity-only account publishes for a
/// room of another tenant reads back after it reconnects.
#[tokio::test]
async fn a_displayed_marker_of_the_identity_only_account_survives_a_reconnect() {
    let (server, _dir) = hosting().await;
    let displayed = Element::builder("displayed", NS_MDS)
        .append(
            Element::builder("stanza-id", NS_SID)
                .attr(attr!("id"), MDS_STANZA_ID)
                .attr(attr!("by"), BOOKMARKED_ROOM)
                .build(),
        )
        .build();
    let read =
        published_then_read_after_reconnect(&server, NS_MDS, BOOKMARKED_ROOM, displayed).await;
    let text = String::from(&read);
    assert!(
        text.contains(BOOKMARKED_ROOM) && text.contains(MDS_STANZA_ID),
        "the displayed marker reads back after a reconnect: {read:?}"
    );
}
