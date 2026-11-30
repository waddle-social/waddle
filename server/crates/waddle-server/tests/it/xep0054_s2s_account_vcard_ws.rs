//! XEP-0054 (1.3.0) vcard-temp across S2S (§3.3; RFC 6121 §8.5.2.1.3;
//! ADR-0020 D7; gate G18): a remote user's `get` of a local account's vCard,
//! sent to its bare JID, is answered by the server on the account's behalf
//! from the stored card and never reaches the account's resources. The
//! card is readable by any admitted remote entity (§3.3 sets no access
//! rule beyond the server's own). No vCard and no account are the same
//! `service-unavailable`, as §3.3 requires, and so is the answer to a
//! sender the account blocks (XEP-0191 §3.3). Another entity's `set`, and
//! every other request to the bare JID, stays refused, and a domain the
//! replica does not admit is answered nothing. Through the production `/ws`
//! router, the real S2S router and a loopback peer.
#![cfg(feature = "test-support")]

// Each suite uses a different part of the shared fixture.
#[allow(dead_code, unused_imports)]
#[path = "s2s_account_support/mod.rs"]
mod support;

use minidom::Element;
use support::{
    block, contact, error_condition, error_of, federated, federated_with, get, holds, jid, ping,
    store_vcard, vcard_get, Adjust, Pki, BOB, BOB_PHONE, PEER,
};
use waddle_xmpp::xep::xep0054::NS_VCARD;
use xmpp_parsers::iq::Iq;

const ALICE: &str = "alice@example.com";

fn text_property(name: &str, value: &str) -> Element {
    Element::builder(name, NS_VCARD).append(value).build()
}

/// A card with a name, a nickname and an inline photo (§2: `PHOTO` with
/// `TYPE` and `BINVAL`).
fn card() -> Element {
    Element::builder("vCard", NS_VCARD)
        .attr(minidom::rxml::xml_ncname!("version").to_owned(), "2.0")
        .append(text_property("FN", "Alice Liddell"))
        .append(text_property("NICKNAME", "Ally"))
        .append(
            Element::builder("PHOTO", NS_VCARD)
                .append(text_property("TYPE", "image/png"))
                .append(text_property("BINVAL", "iVBORw0KGgo="))
                .build(),
        )
        .build()
}

fn is_card(stanza: &Element) -> bool {
    stanza.attr("type") == Some("result")
        && stanza.get_child("vCard", NS_VCARD).is_some_and(|vcard| {
            vcard
                .get_child("FN", NS_VCARD)
                .map(Element::text)
                .as_deref()
                == Some("Alice Liddell")
        })
}

#[tokio::test]
async fn a_remote_user_reads_the_vcard_of_a_local_account_from_its_bare_jid() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    let mut phone = federated.online("alice", "phone", 5).await;
    store_vcard(&federated, ALICE, card()).await;

    // No presence subscription is needed: §3.3 puts no condition on it.
    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "card-1"))
        .await;

    let answered = federated.peer_receives("card-1").await;
    assert!(is_card(&answered), "{answered:?}");
    assert_eq!(answered.attr("from"), Some(ALICE));
    assert_eq!(answered.attr("to"), Some(BOB_PHONE));
    let vcard = answered
        .get_child("vCard", NS_VCARD)
        .expect("the vCard payload");
    assert_eq!(
        vcard.get_child("NICKNAME", NS_VCARD).map(Element::text),
        Some("Ally".to_owned())
    );
    let photo = vcard.get_child("PHOTO", NS_VCARD).expect("the photo");
    assert_eq!(
        photo.get_child("BINVAL", NS_VCARD).map(Element::text),
        Some("iVBORw0KGgo=".to_owned())
    );
    // The server answers for the account; the request goes to no resource.
    federated.peer_barrier(BOB_PHONE, ALICE).await;
    assert!(!holds(
        &federated.client_settle(&mut phone).await,
        "iq",
        "card-1"
    ));
}

#[tokio::test]
async fn a_contact_and_a_stranger_read_the_same_card() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    store_vcard(&federated, ALICE, card()).await;
    contact(&federated, ALICE, BOB, "both").await;

    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "card-contact"))
        .await;
    federated
        .peer_sends(vcard_get(support::MALLORY, ALICE, "card-stranger"))
        .await;

    let contact_view = federated.peer_receives("card-contact").await;
    let stranger_view = federated.peer_receives("card-stranger").await;
    assert!(is_card(&contact_view), "{contact_view:?}");
    assert!(is_card(&stranger_view), "{stranger_view:?}");
    assert_eq!(
        String::from(contact_view.get_child("vCard", NS_VCARD).expect("a card")),
        String::from(stranger_view.get_child("vCard", NS_VCARD).expect("a card")),
    );
}

#[tokio::test]
async fn an_account_without_a_vcard_and_a_nonexistent_account_give_the_same_error() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    federated.account("carol").await;
    store_vcard(&federated, "carol@example.com", card()).await;

    // Alice has no card; nobody@example.com has no account.
    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "no-card"))
        .await;
    federated
        .peer_sends(vcard_get(BOB_PHONE, "nobody@example.com", "no-account"))
        .await;

    let no_card = federated.peer_receives("no-card").await;
    let no_account = federated.peer_receives("no-account").await;
    for refusal in [&no_card, &no_account] {
        assert_eq!(refusal.attr("type"), Some("error"));
        assert_eq!(
            error_condition(refusal).as_deref(),
            Some("service-unavailable")
        );
    }
    // §3.3: the same error condition, so that a card's absence does not
    // tell a nonexistent account from an existing one.
    assert_eq!(error_of(&no_card), error_of(&no_account));
}

#[tokio::test]
async fn a_blocked_sender_is_refused_as_if_the_account_did_not_exist() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    store_vcard(&federated, ALICE, card()).await;
    block(&federated, ALICE, BOB).await;
    contact(&federated, ALICE, BOB, "both").await;

    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "blocked"))
        .await;
    federated
        .peer_sends(vcard_get(BOB_PHONE, "nobody@example.com", "nobody"))
        .await;

    let blocked = federated.peer_receives("blocked").await;
    let nobody = federated.peer_receives("nobody").await;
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
    store_vcard(&federated, ALICE, card()).await;
    let mark = federated.peer_mark();

    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "unadmitted"))
        .await;

    // A ping on the same pair is the barrier: nothing besides it arrives.
    tokio::time::sleep(support::QUIET).await;
    let barrier = federated.peer_ping_barrier(BOB_PHONE).await;
    let received = federated.peer_received_besides(mark, &[barrier]);
    assert!(received.is_empty(), "{received:?}");
}

#[tokio::test]
async fn a_set_of_a_local_accounts_vcard_by_a_remote_user_is_refused_and_changes_nothing() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    store_vcard(&federated, ALICE, card()).await;
    contact(&federated, ALICE, BOB, "both").await;

    let forged = Element::builder("vCard", NS_VCARD)
        .append(text_property("FN", "Mallory"))
        .build();
    federated
        .peer_sends(Iq::Set {
            from: Some(jid(BOB_PHONE)),
            to: Some(jid(ALICE)),
            id: "forge".to_owned(),
            payload: forged,
        })
        .await;
    federated
        .peer_sends(vcard_get(BOB_PHONE, ALICE, "after"))
        .await;

    let refusal = federated.peer_receives("forge").await;
    assert_eq!(refusal.attr("type"), Some("error"));
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("service-unavailable")
    );
    let after = federated.peer_receives("after").await;
    assert!(is_card(&after), "{after:?}");
}

#[tokio::test]
async fn other_requests_to_the_bare_jid_are_still_refused() {
    let pki = Pki::new();
    let federated = federated(&pki).await;
    federated.account("alice").await;
    store_vcard(&federated, ALICE, card()).await;
    contact(&federated, ALICE, BOB, "both").await;

    federated
        .peer_sends(get(BOB_PHONE, ALICE, "ping", ping()))
        .await;
    // A `query` element in the vcard-temp namespace is not a vCard.
    federated
        .peer_sends(get(
            BOB_PHONE,
            ALICE,
            "query",
            Element::builder("query", NS_VCARD).build(),
        ))
        .await;
    for id in ["ping", "query"] {
        let refusal = federated.peer_receives(id).await;
        assert_eq!(
            error_condition(&refusal).as_deref(),
            Some("service-unavailable"),
            "{id}"
        );
    }
}
