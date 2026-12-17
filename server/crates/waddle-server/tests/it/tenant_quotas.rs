//! Per-tenant quotas of the tenant manifest's `quotas` block: a tenant at a
//! limit is refused with the error its protocol defines, and a tenant at
//! its limit does not affect the tenant beside it.
//!
//! The server hosts two tenants: `example.com` (the default tenant, MUC
//! service `muc.example.com`) and `rawkode.chat` (served at
//! `waddle.rawkode.chat`). Every client connects to the one WebSocket
//! endpoint and is routed to its tenant by the HTTP `Host` of its upgrade.
//! `example.com` is the tenant whose manifest sets a limit; `rawkode.chat`
//! sets none, and is driven past the limit first so that its usage would
//! show if it were counted for `example.com`.
//!
//! - `maxConcurrentConnections`: a session bound over the limit is refused
//!   with the RFC 6120 §4.9.3.17 stream error `<resource-constraint/>`, and
//!   a slot frees when a session ends.
//! - `maxRooms`: a MUC join that would create a room over the limit is
//!   answered with a `wait` `<resource-constraint/>` presence error
//!   (XEP-0045 leaves room limits to the service), a join of an existing
//!   room is not a creation, and so is not refused.
//! - `maxStorageBytes`: an upload slot request that would take the tenant's
//!   uploads past the limit is answered with the XEP-0363 §4 quota error,
//!   `wait` `<resource-constraint/>`, counting the slots already granted.
#![cfg(feature = "test-support")]

/// An attribute name for an element builder.
macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

use std::time::Duration;

use minidom::Element;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::make_server_owner;

use super::co_hosted_tenant_federation::{Client, Server};

const LIMITED_DOMAIN: &str = "example.com";
const LIMITED_HOST: &str = "example.com";
const OPEN_DOMAIN: &str = "rawkode.chat";
const OPEN_HOST: &str = "waddle.rawkode.chat";
const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
const NS_STREAMS: &str = "urn:ietf:params:xml:ns:xmpp-streams";
const NS_UPLOAD: &str = "urn:xmpp:http:upload:0";

/// Manifests as the operator writes them: the limited tenant's `quotas`
/// block is JSON, exactly as a `WaddleTenant` projects it.
fn manifests(quotas: &str) -> Vec<TenantManifestSpec> {
    let limited = format!(
        r#"{{"tenantId":"{LIMITED_DOMAIN}","hostnames":["{LIMITED_HOST}"],"admins":["alice@{LIMITED_DOMAIN}"],"quotas":{quotas}}}"#
    );
    let open = format!(
        r#"{{"tenantId":"{OPEN_DOMAIN}","hostnames":["{OPEN_HOST}"],"admins":["bob@{OPEN_DOMAIN}"]}}"#
    );
    [limited, open]
        .iter()
        .map(|manifest| serde_json::from_str(manifest).expect("tenant manifest"))
        .collect()
}

/// The two-tenant server, its owners made owners of the deployment.
async fn start(quotas: &str) -> Server {
    let server = Server::start(&manifests(quotas)).await;
    for account in [
        format!("alice@{LIMITED_DOMAIN}"),
        format!("bob@{OPEN_DOMAIN}"),
    ] {
        make_server_owner(&server.state, &account).await;
    }
    server
}

async fn limited(server: &Server, localpart: &str, resource: &str) -> Client {
    server
        .client(LIMITED_HOST, LIMITED_DOMAIN, localpart, resource)
        .await
}

async fn open(server: &Server, localpart: &str, resource: &str) -> Client {
    server
        .client(OPEN_HOST, OPEN_DOMAIN, localpart, resource)
        .await
}

/// An XEP-0363 slot request for `size` bytes, to the upload service of
/// `domain`.
async fn slot(client: &mut Client, domain: &str, id: &str, size: u64) -> Element {
    let request = Element::builder("request", NS_UPLOAD)
        .attr(attr!("filename"), "note.bin")
        .attr(attr!("size"), size.to_string())
        .attr(attr!("content-type"), "application/octet-stream")
        .build();
    client
        .iq("get", &["upload.", domain].concat(), id, request)
        .await
}

/// The stanza error of `stanza`: its type and its defined condition.
fn stanza_error(stanza: &Element) -> Option<(String, String)> {
    let error = stanza.children().find(|child| child.name() == "error")?;
    let condition = error
        .children()
        .find(|child| child.ns() == NS_STANZAS && child.name() != "text")?;
    Some((error.attr("type")?.to_owned(), condition.name().to_owned()))
}

fn is_result(iq: &Element) -> bool {
    iq.attr("type") == Some("result")
}

/// A refused bind is answered by a stream error, not a bound JID.
fn assert_resource_constraint_stream_error(refusal: &str) {
    let error: Element = refusal.parse().expect("the stream error frame");
    assert_eq!(error.name(), "error", "{refusal}");
    assert!(
        error
            .children()
            .any(|child| child.is("resource-constraint", NS_STREAMS)),
        "expected <resource-constraint/>: {refusal}"
    );
}

#[tokio::test]
async fn connection_quota_refuses_the_session_over_the_limit() {
    let server = start(r#"{"maxConcurrentConnections":2}"#).await;

    // The tenant beside it is far past the limit, and counts for nothing.
    let mut open_clients = Vec::new();
    for resource in ["a", "b", "c", "d"] {
        open_clients.push(open(&server, "bob", resource).await);
    }

    let first = limited(&server, "alice", "one").await;
    let _second = limited(&server, "alice", "two").await;
    let refusal = server
        .connect(LIMITED_HOST, LIMITED_DOMAIN, "alice", "three")
        .await
        .err()
        .expect("a third session of the tenant is refused");
    let frame = refusal
        .split_once("No JID in bind response: ")
        .map(|(_, frame)| frame)
        .unwrap_or_else(|| panic!("the bind was answered with a JID: {refusal}"));
    assert_resource_constraint_stream_error(frame);

    // The tenant at its limit does not affect the other tenant.
    let _fifth = open(&server, "bob", "e").await;

    // A session that ends frees its slot.
    drop(first);
    let mut admitted = None;
    for _ in 0..50 {
        match server
            .connect(LIMITED_HOST, LIMITED_DOMAIN, "alice", "again")
            .await
        {
            Ok(client) => {
                admitted = Some(client);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(
        admitted.is_some(),
        "the freed slot was never admitted again"
    );
    drop(open_clients);
}

#[tokio::test]
async fn connection_quota_counts_each_tenant_on_its_own() {
    let server = start(r#"{"maxConcurrentConnections":1}"#).await;

    // The tenant's one session is admitted although the other tenant holds
    // more sessions than the limit allows.
    let mut open_clients = Vec::new();
    for resource in ["a", "b", "c"] {
        open_clients.push(open(&server, "bob", resource).await);
    }
    let _limited = limited(&server, "alice", "one").await;
    assert!(server
        .connect(LIMITED_HOST, LIMITED_DOMAIN, "alice", "two")
        .await
        .is_err());
}

#[tokio::test]
async fn room_quota_refuses_the_room_created_over_the_limit() {
    let server = start(r#"{"maxRooms":2}"#).await;

    // The tenant beside it holds more rooms than the limit allows.
    let mut bob = open(&server, "bob", "web").await;
    for room in ["one", "two", "three"] {
        let own = bob.join(&format!("{room}@muc.{OPEN_DOMAIN}"), "bob").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
    }

    let mut alice = limited(&server, "alice", "desk").await;
    for room in ["one", "two"] {
        let own = alice
            .join(&format!("{room}@muc.{LIMITED_DOMAIN}"), "alice")
            .await;
        assert_eq!(own.attr("type"), None, "{own:?}");
    }

    // A third room of the tenant is refused.
    let refused = alice
        .join(&format!("three@muc.{LIMITED_DOMAIN}"), "alice")
        .await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );

    // Joining a room that exists creates nothing, whatever the count.
    let mut carol = limited(&server, "carol", "phone").await;
    let own = carol
        .join(&format!("one@muc.{LIMITED_DOMAIN}"), "carol")
        .await;
    assert_eq!(own.attr("type"), None, "{own:?}");

    // The other tenant still creates rooms.
    let own = bob.join(&format!("four@muc.{OPEN_DOMAIN}"), "bob").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
}

/// Publishes a calendar event that asks for a room of its own
/// (`urn:waddle:meeting:0`) and returns the room the server gave it.
async fn schedule_meeting(client: &mut Client, domain: &str, event: &str) -> String {
    const NS_XCAL: &str = "urn:ietf:params:xml:ns:xcal";
    const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
    const NODE: &str = "urn:xmpp:calendar:0";
    let community = ["community.", domain].concat();
    let text = |name: &str, value: &str| Element::builder(name, NS_XCAL).append(value).build();
    let vevent = Element::builder("vevent", NS_XCAL)
        .append(text("uid", event))
        .append(text("dtstamp", "2030-06-01T12:00:00Z"))
        .append(
            Element::builder("dtstart", NS_XCAL)
                .append(text("date-time", "2030-06-05T19:00:00Z"))
                .build(),
        )
        .append(text("summary", "Planning"))
        .append(Element::builder("dedicated-room", "urn:waddle:meeting:0").build())
        .build();
    let calendar = Element::builder("vcalendar", NS_XCAL)
        .append(text("version", "2.0"))
        .append(vevent)
        .build();
    let item = |payload: Option<Element>| {
        Element::builder("item", NS_PUBSUB)
            .attr(attr!("id"), event)
            .append_all(payload)
            .build()
    };
    let publish = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("publish", NS_PUBSUB)
                .attr(attr!("node"), NODE)
                .append(item(Some(calendar)))
                .build(),
        )
        .build();
    let published = client
        .iq("set", &community, &["pub-", event].concat(), publish)
        .await;
    assert!(is_result(&published), "{published:?}");
    let read = Element::builder("pubsub", NS_PUBSUB)
        .append(
            Element::builder("items", NS_PUBSUB)
                .attr(attr!("node"), NODE)
                .append(item(None))
                .build(),
        )
        .build();
    let stored = client
        .iq("get", &community, &["get-", event].concat(), read)
        .await;
    stored
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
        .and_then(|items| items.get_child("item", NS_PUBSUB))
        .and_then(|item| item.get_child("vcalendar", NS_XCAL))
        .and_then(|calendar| calendar.get_child("vevent", NS_XCAL))
        .and_then(|vevent| vevent.get_child("workspace", "urn:waddle:event-planning:0"))
        .and_then(|workspace| workspace.attr("room"))
        .unwrap_or_else(|| panic!("the stored event names its room: {stored:?}"))
        .to_owned()
}

/// An event's dedicated room (#1571) is not one of the tenant's rooms for
/// `maxRooms`: neither its channel nor the open room counts.
#[tokio::test]
async fn room_quota_does_not_count_the_dedicated_rooms_of_events() {
    let server = start(r#"{"maxRooms":1}"#).await;
    // The tenant's calendar, as the topology seeds it at startup.
    let app = &server.state.deps.app_state;
    let tenant = app
        .tenant_resolver
        .tenant_for_account_domain(LIMITED_DOMAIN)
        .expect("the limited tenant");
    let calendar = app
        .tenant_runtime(&tenant.tenant_id)
        .expect("its runtime")
        .pubsub_storage
        .clone();
    let community: jid::BareJid = ["community.", LIMITED_DOMAIN]
        .concat()
        .parse()
        .expect("community service");
    calendar
        .get_or_create_node(&community, "urn:xmpp:calendar:0")
        .await
        .expect("calendar node");
    calendar
        .update_node_config(
            &community,
            "urn:xmpp:calendar:0",
            &waddle_xmpp::pubsub::NodeConfig::community_calendar(),
        )
        .await
        .expect("calendar node configuration");
    let mut alice = limited(&server, "alice", "desk").await;

    for event in ["evt-one", "evt-two"] {
        let room = schedule_meeting(&mut alice, LIMITED_DOMAIN, event).await;
        let own = alice.join(&room, "alice").await;
        assert_eq!(own.attr("type"), None, "{own:?}");
    }

    // The one room the limit allows is still to be had, and no more.
    let own = alice
        .join(&format!("one@muc.{LIMITED_DOMAIN}"), "alice")
        .await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    let refused = alice
        .join(&format!("two@muc.{LIMITED_DOMAIN}"), "alice")
        .await;
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );
    // A meeting is still scheduled, and its room opened, at the limit.
    let room = schedule_meeting(&mut alice, LIMITED_DOMAIN, "evt-three").await;
    let own = alice.join(&room, "alice").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
}

#[tokio::test]
async fn storage_quota_refuses_the_upload_slot_over_the_limit() {
    let server = start(r#"{"maxStorageBytes":100}"#).await;

    // The tenant beside it holds more upload storage than the limit allows.
    let mut bob = open(&server, "bob", "web").await;
    for id in ["b1", "b2", "b3"] {
        let answer = slot(&mut bob, OPEN_DOMAIN, id, 60).await;
        assert!(is_result(&answer), "{answer:?}");
    }

    let mut alice = limited(&server, "alice", "desk").await;
    let answer = slot(&mut alice, LIMITED_DOMAIN, "a1", 60).await;
    assert!(is_result(&answer), "{answer:?}");

    // Slots count when granted: 60 and 60 overshoot 100.
    let refused = slot(&mut alice, LIMITED_DOMAIN, "a2", 60).await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );
    // The error carries no <retry/>: nothing says when the quota frees.
    let error = refused
        .children()
        .find(|child| child.name() == "error")
        .expect("the error");
    assert!(
        !error.children().any(|child| child.is("retry", NS_UPLOAD)),
        "{refused:?}"
    );

    // Exactly at the limit is admitted, one byte more is not.
    let answer = slot(&mut alice, LIMITED_DOMAIN, "a3", 40).await;
    assert!(is_result(&answer), "{answer:?}");
    let refused = slot(&mut alice, LIMITED_DOMAIN, "a4", 1).await;
    assert_eq!(
        stanza_error(&refused),
        Some(("wait".to_owned(), "resource-constraint".to_owned())),
        "{refused:?}"
    );

    // The other tenant is not at its (absent) limit.
    let answer = slot(&mut bob, OPEN_DOMAIN, "b4", 60).await;
    assert!(is_result(&answer), "{answer:?}");
}

#[tokio::test]
async fn tenants_without_quotas_are_not_limited() {
    let server = start("{}").await;
    let mut alice = limited(&server, "alice", "desk").await;
    for (index, room) in ["one", "two", "three"].iter().enumerate() {
        let own = alice
            .join(&format!("{room}@muc.{LIMITED_DOMAIN}"), "alice")
            .await;
        assert_eq!(own.attr("type"), None, "{own:?}");
        let answer = slot(
            &mut alice,
            LIMITED_DOMAIN,
            &format!("slot-{index}"),
            1_000_000,
        )
        .await;
        assert!(is_result(&answer), "{answer:?}");
    }
    let _second = limited(&server, "alice", "two").await;
    let _third = limited(&server, "alice", "three").await;
}
