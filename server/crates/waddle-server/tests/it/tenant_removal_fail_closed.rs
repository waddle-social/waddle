//! A tenant a routing-table reload removes is no longer served: its
//! connections are closed before anything more of theirs is handled
//! (ADR-0021 tenant isolation, ADR-0022; RFC 6120 §4.9.3.6).
//!
//! The server hosts `example.com` (the default tenant, on the deployment
//! database), `rawkode.chat` (on a database of its own) and
//! `stranger.test`. A reload drops `rawkode.chat` while one of its accounts
//! is connected. The connection is told `<host-gone/>` (its stream's domain
//! "is no longer serviced") and closed without answering what it sent after
//! the reload (a vCard, a roster item, a message), so none of it reaches
//! the default tenant's database. Connections of tenants still served, the
//! default tenant's among them, stay open and keep working.
//!
//! That a storage accessor refuses an address of no served tenant, rather
//! than falling back to the default tenant's database, is covered by the
//! unit tests of `routes::websocket::tenancy`.
#![cfg(feature = "test-support")]

use std::time::Duration;

use minidom::Element;

use crate::co_hosted_tenant_federation::{tenant, Server, ARRIVES};
use crate::tenant_owned_support::{rows, TenantOwned};

const REMOVED: &str = "rawkode.chat";
const ACCOUNT: &str = "rawkode@rawkode.chat";

/// The account's rows on the deployment database, by table: its vCard,
/// roster, archive, inbox and sign-in sessions.
async fn deployment_rows(owned: &TenantOwned) -> Vec<(&'static str, i64)> {
    let db = owned.deployment_db();
    let mut found = Vec::new();
    for (table, column) in [
        ("vcard_storage", "jid"),
        ("roster_items", "user_jid"),
        ("mam_messages", "room_jid"),
        ("inbox_entries", "user_jid"),
        ("sessions", "user_jid"),
    ] {
        found.push((table, rows(db.global_actor(), table, column, ACCOUNT).await));
    }
    found
}

fn none_of(rows: &[(&str, i64)]) -> bool {
    rows.iter().all(|(_, count)| *count == 0)
}

macro_rules! attr {
    ($name:literal) => {
        minidom::rxml::xml_ncname!($name).to_owned()
    };
}

fn iq_set(id: &str, payload: Element) -> String {
    String::from(
        &Element::builder("iq", "jabber:client")
            .attr(attr!("type"), "set")
            .attr(attr!("id"), id)
            .append(payload)
            .build(),
    )
}

#[tokio::test]
async fn removing_a_tenant_closes_its_connections_with_host_gone_and_writes_nothing_elsewhere() {
    let owned = TenantOwned::open(Server::hosting().await, &[REMOVED]).await;
    let server = &owned.server;
    let mut removed = server
        .client("waddle.rawkode.chat", REMOVED, "rawkode", "web")
        .await;
    let mut kept = server
        .client("stranger.test", "stranger.test", "visitor", "web")
        .await;
    let mut default = server
        .client("example.com", "example.com", "keeper", "web")
        .await;
    assert!(
        none_of(&deployment_rows(&owned).await),
        "the account starts with no row on the deployment database"
    );

    let resolver = &server.state.deps.app_state.tenant_resolver;
    resolver.replace_table(
        resolver
            .build_table(&[
                tenant("example.com", "example.com"),
                tenant("stranger.test", "stranger.test"),
            ])
            .expect("a usable table"),
    );

    // Writes the removed tenant's connection issues once the reload has
    // happened, each of which reaches the account's database.
    let vcard = Element::builder("vCard", "vcard-temp")
        .append(
            Element::builder("FN", "vcard-temp")
                .append("Removed")
                .build(),
        )
        .build();
    let roster = Element::builder("query", "jabber:iq:roster")
        .append(
            Element::builder("item", "jabber:iq:roster")
                .attr(attr!("jid"), "friend@example.com")
                .build(),
        )
        .build();
    let message = Element::builder("message", "jabber:client")
        .attr(attr!("type"), "chat")
        .attr(attr!("id"), "dm")
        .attr(attr!("to"), "friend@rawkode.chat")
        .append(
            Element::builder("body", "jabber:client")
                .append("after the reload")
                .build(),
        )
        .build();
    for frame in [
        iq_set("vcard", vcard),
        iq_set("roster", roster),
        String::from(&message),
    ] {
        // A write the server already refused by closing is not an error.
        let _ = removed.0.send(&frame).await;
    }

    // The connection follows the table change before it handles another
    // frame: nothing it sent after the reload is answered.
    let mut answered = Vec::new();
    let error = loop {
        let frame = removed
            .0
            .recv_timeout(ARRIVES)
            .await
            .expect("the removed tenant's stream is ended with a stream error");
        let Ok(element) = frame.parse::<Element>() else {
            continue;
        };
        if element.is("error", "http://etherx.jabber.org/streams") {
            break element;
        }
        if element.name() == "iq" {
            answered.push(element);
        }
    };
    assert!(
        answered.is_empty(),
        "nothing the removed tenant's connection sent after the reload is handled: {answered:?}"
    );
    assert!(
        error.has_child("host-gone", "urn:ietf:params:xml:ns:xmpp-streams"),
        "RFC 6120 §4.9.3.6 host-gone: {error:?}"
    );
    // The close follows: the stream ends.
    let mut ended = false;
    let deadline = tokio::time::Instant::now() + ARRIVES;
    while tokio::time::Instant::now() < deadline {
        match removed.0.recv_raw_timeout(ARRIVES).await {
            Ok(Some(waddle_ws_test_support::raw_ws::Message::Close(_))) | Ok(None) | Err(_) => {
                ended = true;
                break;
            }
            Ok(Some(_)) => {}
        }
    }
    assert!(ended, "the removed tenant's connection is closed");

    // Give anything still in flight the time to land before looking.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let rows = deployment_rows(&owned).await;
    assert!(
        none_of(&rows),
        "the closed connection left no row of its account on the deployment database \
         (vcard, roster, archive, inbox, sessions): {rows:?}"
    );

    // The connections of tenants still served, the default tenant's among
    // them, stayed open across the reload and keep working.
    for (client, domain) in [(&mut kept, "stranger.test"), (&mut default, "example.com")] {
        let ping = Element::builder("ping", "urn:xmpp:ping").build();
        let answer = client.iq("get", domain, "still-here", ping).await;
        assert_eq!(answer.attr("type"), Some("result"), "{domain}: {answer:?}");
    }
}
