//! XEP-0292 (1.0.1) vCard4 over XMPP across S2S (XEP-0060 §6.5, XEP-0163;
//! RFC 6121 §8.5.2.1.3; ADR-0020 D7; gate G18): a remote user's retrieval
//! of the items of a local account's `urn:xmpp:vcard4` PEP node, sent to the
//! account's bare JID, is answered by the server on the account's behalf
//! under the node's access model. The node is `open` by default, so any
//! admitted remote entity reads the card; a node that does not exist is
//! `item-not-found`; a nonexistent account and a sender the account blocks
//! are `service-unavailable`. A request for any other node, and a publish,
//! stays refused, and a domain the replica does not admit is answered
//! nothing. Through the production `/ws` router, the real S2S router and a
//! loopback peer.
#![cfg(feature = "test-support")]

// Each suite uses a different part of the shared fixture.
#[allow(dead_code, unused_imports)]
#[path = "s2s_account_support/mod.rs"]
mod support;

use minidom::Element;
use support::{
    block, contact, error_condition, error_of, federated, federated_with, items_get, publish_pep,
    Adjust, Pki, BOB, BOB_PHONE, MALLORY, PEER,
};
use waddle_xmpp::pubsub::NS_PUBSUB;
use waddle_xmpp::xep::xep0292::{build_vcard4_element, VCard4, NS_VCARD4, PEP_NODE_VCARD4};

const ALICE: &str = "alice@example.com";

fn card() -> Element {
    build_vcard4_element(&VCard4 {
        full_name: Some("Alice Liddell".to_owned()),
        ..VCard4::default()
    })
}

/// The full names in the items of a retrieval result.
fn full_names(result: &Element) -> Vec<String> {
    let Some(items) = result
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
    else {
        return Vec::new();
    };
    items
        .children()
        .filter_map(|item| item.get_child("vcard", NS_VCARD4))
        .filter_map(|vcard| vcard.get_child("fn", NS_VCARD4))
        .filter_map(|name| name.get_child("text", NS_VCARD4))
        .map(Element::text)
        .collect()
}

#[tokio::test]
async fn any_admitted_remote_user_reads_the_vcard4_node_of_a_local_account() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, PEP_NODE_VCARD4, "current", card()).await;
    contact(&federated, ALICE, BOB, "both").await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "v4-contact", PEP_NODE_VCARD4))
        .await;
    // A stranger holds no presence subscription; the node is open.
    federated
        .peer_sends(items_get(MALLORY, ALICE, "v4-stranger", PEP_NODE_VCARD4))
        .await;

    for id in ["v4-contact", "v4-stranger"] {
        let answered = federated.peer_receives(id).await;
        assert_eq!(answered.attr("type"), Some("result"), "{id}");
        assert_eq!(answered.attr("from"), Some(ALICE), "{id}");
        assert_eq!(
            full_names(&answered),
            vec!["Alice Liddell".to_owned()],
            "{id}"
        );
        let items = answered
            .get_child("pubsub", NS_PUBSUB)
            .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
            .expect("the items");
        assert_eq!(items.attr("node"), Some(PEP_NODE_VCARD4));
    }
}

#[tokio::test]
async fn a_node_the_account_has_not_published_is_item_not_found() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "v4-none", PEP_NODE_VCARD4))
        .await;

    let refusal = federated.peer_receives("v4-none").await;
    assert_eq!(refusal.attr("type"), Some("error"));
    assert_eq!(error_condition(&refusal).as_deref(), Some("item-not-found"));
}

#[tokio::test]
async fn a_nonexistent_account_and_a_blocked_sender_are_service_unavailable() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, PEP_NODE_VCARD4, "current", card()).await;
    block(&federated, ALICE, BOB).await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "v4-blocked", PEP_NODE_VCARD4))
        .await;
    federated
        .peer_sends(items_get(
            BOB_PHONE,
            "nobody@example.com",
            "v4-nobody",
            PEP_NODE_VCARD4,
        ))
        .await;

    let blocked = federated.peer_receives("v4-blocked").await;
    let nobody = federated.peer_receives("v4-nobody").await;
    assert_eq!(
        error_condition(&blocked).as_deref(),
        Some("service-unavailable")
    );
    assert_eq!(error_of(&blocked), error_of(&nobody));
}

#[tokio::test]
async fn a_domain_the_replica_does_not_admit_is_answered_nothing() {
    let pki = Pki::new();
    let federated = federated_with(
        &pki,
        Adjust {
            effect_snapshot: Some(|spec| {
                spec.allow = Vec::new();
                spec.private = Vec::new();
                spec.deny = vec![PEER];
            }),
            ..Adjust::default()
        },
    )
    .await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, PEP_NODE_VCARD4, "current", card()).await;
    let mark = federated.peer_mark();

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "v4-late", PEP_NODE_VCARD4))
        .await;

    tokio::time::sleep(support::QUIET).await;
    let barrier = federated.peer_ping_barrier(BOB_PHONE).await;
    let received = federated.peer_received_besides(mark, &[barrier]);
    assert!(received.is_empty(), "{received:?}");
}

#[tokio::test]
async fn other_nodes_and_publishes_to_the_bare_jid_are_still_refused() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, PEP_NODE_VCARD4, "current", card()).await;
    publish_pep(
        &federated,
        ALICE,
        "urn:xmpp:bookmarks:1",
        "room",
        Element::builder("conference", "urn:xmpp:bookmarks:1").build(),
    )
    .await;
    contact(&federated, ALICE, BOB, "both").await;

    federated
        .peer_sends(items_get(
            BOB_PHONE,
            ALICE,
            "bookmarks",
            "urn:xmpp:bookmarks:1",
        ))
        .await;
    let publish = support::get(
        BOB_PHONE,
        ALICE,
        "publish",
        Element::builder("pubsub", NS_PUBSUB)
            .append(
                Element::builder("publish", NS_PUBSUB)
                    .attr(
                        minidom::rxml::xml_ncname!("node").to_owned(),
                        PEP_NODE_VCARD4,
                    )
                    .append(Element::builder("item", NS_PUBSUB).append(card()).build())
                    .build(),
            )
            .build(),
    );
    federated.peer_sends(publish).await;

    for id in ["bookmarks", "publish"] {
        let refusal = federated.peer_receives(id).await;
        assert_eq!(
            error_condition(&refusal).as_deref(),
            Some("service-unavailable"),
            "{id}"
        );
    }
}
