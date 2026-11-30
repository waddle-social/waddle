//! XEP-0172 (1.1) user nickname over PEP across S2S (XEP-0163 §4,
//! XEP-0060 §6.5; RFC 6121 §8.5.2.1.3; ADR-0020 D7; gate G18): a remote
//! user's retrieval of the items of a local account's
//! `http://jabber.org/protocol/nick` node, sent to the account's bare JID,
//! is answered by the server under the node's access model. The node has
//! the PEP default, `presence`: only an entity that holds a presence
//! subscription to the account (roster subscription `from` or `both`) reads
//! it, and any other is refused with `not-authorized` and
//! `presence-subscription-required`. An owner who opens the node opens it to
//! every admitted entity. A sender the account blocks is
//! `service-unavailable` whatever the model, and a domain the replica does
//! not admit is answered nothing. Through the production `/ws` router, the
//! real S2S router and a loopback peer.
#![cfg(feature = "test-support")]

// Each suite uses a different part of the shared fixture.
#[allow(dead_code, unused_imports)]
#[path = "s2s_account_support/mod.rs"]
mod support;

use minidom::Element;
use support::{
    block, contact, error_condition, federated, federated_with, items_get, publish_pep,
    pubsub_condition, set_access_model, Adjust, Pki, BOB, BOB_PHONE, MALLORY, PEER,
};
use waddle_xmpp::pubsub::{AccessModel, NS_PUBSUB};
use waddle_xmpp::xep::NS_NICK;

const ALICE: &str = "alice@example.com";

fn nick() -> Element {
    Element::builder("nick", NS_NICK).append("Ally").build()
}

fn nicks(result: &Element) -> Vec<String> {
    let Some(items) = result
        .get_child("pubsub", NS_PUBSUB)
        .and_then(|pubsub| pubsub.get_child("items", NS_PUBSUB))
    else {
        return Vec::new();
    };
    items
        .children()
        .filter_map(|item| item.get_child("nick", NS_NICK))
        .map(Element::text)
        .collect()
}

#[tokio::test]
async fn a_presence_subscriber_reads_the_nick_node_of_a_local_account() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, NS_NICK, "current", nick()).await;
    // `from`: Bob holds a presence subscription to Alice.
    contact(&federated, ALICE, BOB, "from").await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "nick-from", NS_NICK))
        .await;

    let answered = federated.peer_receives("nick-from").await;
    assert_eq!(answered.attr("type"), Some("result"));
    assert_eq!(answered.attr("from"), Some(ALICE));
    assert_eq!(nicks(&answered), vec!["Ally".to_owned()]);

    contact(&federated, ALICE, BOB, "both").await;
    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "nick-both", NS_NICK))
        .await;
    let answered = federated.peer_receives("nick-both").await;
    assert_eq!(nicks(&answered), vec!["Ally".to_owned()]);
}

#[tokio::test]
async fn an_entity_without_a_presence_subscription_is_refused() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, NS_NICK, "current", nick()).await;
    // `to` and `none` give Bob no subscription to Alice's presence.
    contact(&federated, ALICE, BOB, "to").await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "nick-to", NS_NICK))
        .await;
    federated
        .peer_sends(items_get(MALLORY, ALICE, "nick-stranger", NS_NICK))
        .await;

    for id in ["nick-to", "nick-stranger"] {
        let refusal = federated.peer_receives(id).await;
        assert_eq!(refusal.attr("type"), Some("error"), "{id}");
        assert_eq!(
            error_condition(&refusal).as_deref(),
            Some("not-authorized"),
            "{id}"
        );
        assert_eq!(
            pubsub_condition(&refusal).as_deref(),
            Some("presence-subscription-required"),
            "{id}"
        );
        assert!(nicks(&refusal).is_empty());
    }
}

#[tokio::test]
async fn an_open_nick_node_is_read_by_any_admitted_entity() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, NS_NICK, "current", nick()).await;
    set_access_model(&federated, ALICE, NS_NICK, AccessModel::Open).await;

    federated
        .peer_sends(items_get(MALLORY, ALICE, "nick-open", NS_NICK))
        .await;

    let answered = federated.peer_receives("nick-open").await;
    assert_eq!(answered.attr("type"), Some("result"));
    assert_eq!(nicks(&answered), vec!["Ally".to_owned()]);
}

#[tokio::test]
async fn a_blocked_contact_is_service_unavailable_and_a_missing_node_item_not_found() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    publish_pep(&federated, ALICE, NS_NICK, "current", nick()).await;
    set_access_model(&federated, ALICE, NS_NICK, AccessModel::Open).await;
    contact(&federated, ALICE, BOB, "both").await;
    block(&federated, ALICE, BOB).await;
    federated.account("carol").await;
    contact(&federated, "carol@example.com", BOB, "both").await;

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "nick-blocked", NS_NICK))
        .await;
    federated
        .peer_sends(items_get(
            BOB_PHONE,
            "carol@example.com",
            "nick-missing",
            NS_NICK,
        ))
        .await;

    let blocked = federated.peer_receives("nick-blocked").await;
    assert_eq!(
        error_condition(&blocked).as_deref(),
        Some("service-unavailable")
    );
    let missing = federated.peer_receives("nick-missing").await;
    assert_eq!(error_condition(&missing).as_deref(), Some("item-not-found"));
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
    publish_pep(&federated, ALICE, NS_NICK, "current", nick()).await;
    contact(&federated, ALICE, BOB, "both").await;
    let mark = federated.peer_mark();

    federated
        .peer_sends(items_get(BOB_PHONE, ALICE, "nick-late", NS_NICK))
        .await;

    tokio::time::sleep(support::QUIET).await;
    let barrier = federated.peer_ping_barrier(BOB_PHONE).await;
    let received = federated.peer_received_besides(mark, &[barrier]);
    assert!(received.is_empty(), "{received:?}");
}
