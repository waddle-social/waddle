//! The rate limit on remote profile reads (ADR-0020 D7; RFC 6121 §8.5.2.1.3;
//! XEP-0054 §3.3): the inbound request policy chain the router consults
//! before it asks the account side for an answer, with the profile-read rate
//! limit as its first policy. A remote domain's reads of local accounts'
//! vCards are answered up to its burst and refused with `resource-constraint`
//! of type `wait` (RFC 6120 §8.3.3.18) beyond it, the bucket refills, the
//! refusal is the same for an account that exists and one that does not
//! because the limiter runs before any lookup, and the allowance is set per
//! served domain in the S2S configuration. Through the production `/ws`
//! router, the real S2S router and a loopback peer. The limiter's own
//! arithmetic (isolation of remote domains, the global bucket, the bound on
//! tracked domains) is unit-tested in `s2s/route/rate_limit.rs`.
#![cfg(feature = "test-support")]

// Each suite uses a different part of the shared fixture.
#[allow(dead_code, unused_imports)]
#[path = "s2s_account_support/mod.rs"]
mod support;

use std::time::Duration;

use minidom::Element;
use support::{
    error_condition, error_of, federated_with, store_vcard, vcard_get, Adjust, Federated, Pki,
    Spec, BOB_PHONE, LOCAL,
};
use waddle_server::s2s::config::ConfigError;
use waddle_xmpp::xep::xep0054::NS_VCARD;

const ALICE: &str = "alice@example.com";

fn card() -> Element {
    Element::builder("vCard", NS_VCARD)
        .append(
            Element::builder("FN", NS_VCARD)
                .append("Alice Liddell")
                .build(),
        )
        .build()
}

fn is_card(stanza: &Element) -> bool {
    stanza.attr("type") == Some("result") && stanza.get_child("vCard", NS_VCARD).is_some()
}

fn is_busy(stanza: &Element) -> bool {
    stanza.attr("type") == Some("error")
        && error_condition(stanza).as_deref() == Some("resource-constraint")
        && stanza
            .children()
            .find(|child| child.name() == "error")
            .and_then(|error| error.attr("type"))
            == Some("wait")
}

/// A deployment whose S2S configuration `local` adjusts, with Alice, whose
/// card is stored.
async fn deployment(pki: &Pki, local: fn(&mut Spec)) -> Federated {
    let federated = federated_with(
        pki,
        Adjust {
            local,
            ..Adjust::default()
        },
    )
    .await;
    federated.account("alice").await;
    store_vcard(&federated, ALICE, card()).await;
    federated
}

/// Ask for Alice's card under `id` and wait for the answer.
async fn ask(federated: &Federated, id: &str) -> Element {
    federated.peer_sends(vcard_get(BOB_PHONE, ALICE, id)).await;
    federated.peer_receives(id).await
}

#[tokio::test]
async fn reads_within_the_default_burst_are_answered() {
    let pki = Pki::new();
    let federated = deployment(&pki, |_| {}).await;

    for index in 0..5 {
        let answered = ask(&federated, &format!("card-{index}")).await;
        assert!(is_card(&answered), "{answered:?}");
    }
}

#[tokio::test]
async fn a_read_beyond_the_burst_is_refused_with_resource_constraint_of_type_wait() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 2".to_owned(),
        ]);
    })
    .await;

    assert!(is_card(&ask(&federated, "one").await));
    assert!(is_card(&ask(&federated, "two").await));
    let limited = ask(&federated, "three").await;
    assert!(is_busy(&limited), "{limited:?}");
    assert_eq!(limited.attr("from"), Some(ALICE));
    assert_eq!(limited.attr("to"), Some(BOB_PHONE));
}

#[tokio::test]
async fn the_bucket_refills_at_the_configured_rate() {
    let pki = Pki::new();
    // One token a second, held one at a time.
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 60".to_owned(),
            "per_domain_burst = 1".to_owned(),
        ]);
    })
    .await;

    assert!(is_card(&ask(&federated, "first").await));
    let limited = ask(&federated, "second").await;
    assert!(is_busy(&limited), "{limited:?}");
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let refilled = ask(&federated, "third").await;
    assert!(is_card(&refilled), "{refilled:?}");
}

#[tokio::test]
async fn the_limit_is_decided_before_the_account_is_looked_up() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 1".to_owned(),
        ]);
    })
    .await;
    federated.account("carol").await;

    // The one token goes to a read of a nonexistent account.
    federated
        .peer_sends(vcard_get(BOB_PHONE, "ghost@example.com", "spent"))
        .await;
    let spent = federated.peer_receives("spent").await;
    assert_eq!(
        error_condition(&spent).as_deref(),
        Some("service-unavailable")
    );

    // Beyond it the refusal is the same for an account with a card, an
    // account without one and an account that does not exist.
    let known = ask(&federated, "known").await;
    federated
        .peer_sends(vcard_get(BOB_PHONE, "carol@example.com", "no-card"))
        .await;
    federated
        .peer_sends(vcard_get(BOB_PHONE, "nobody@example.com", "unknown"))
        .await;
    let no_card = federated.peer_receives("no-card").await;
    let unknown = federated.peer_receives("unknown").await;
    for refusal in [&known, &no_card, &unknown] {
        assert!(is_busy(refusal), "{refusal:?}");
    }
    assert_eq!(error_of(&known), error_of(&no_card));
    assert_eq!(error_of(&known), error_of(&unknown));
}

#[tokio::test]
async fn a_served_domains_entry_overrides_the_tables_values() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 1".to_owned(),
            "[[profile_requests.servers]]".to_owned(),
            format!("domain = {LOCAL:?}"),
            "per_domain_burst = 4".to_owned(),
        ]);
    })
    .await;

    for index in 0..4 {
        let answered = ask(&federated, &format!("card-{index}")).await;
        assert!(is_card(&answered), "{answered:?}");
    }
    let limited = ask(&federated, "over").await;
    assert!(is_busy(&limited), "{limited:?}");
}

#[tokio::test]
async fn an_entry_can_also_be_stricter_than_the_table() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_burst = 60".to_owned(),
            "[[profile_requests.servers]]".to_owned(),
            format!("domain = {LOCAL:?}"),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 1".to_owned(),
        ]);
    })
    .await;

    assert!(is_card(&ask(&federated, "one").await));
    let limited = ask(&federated, "two").await;
    assert!(is_busy(&limited), "{limited:?}");
}

#[tokio::test]
async fn the_global_bucket_bounds_a_served_domain() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 5".to_owned(),
            "global_per_minute = 1".to_owned(),
            "global_burst = 5".to_owned(),
            "[[profile_requests.servers]]".to_owned(),
            format!("domain = {LOCAL:?}"),
            "per_domain_burst = 2".to_owned(),
            "global_burst = 2".to_owned(),
        ]);
    })
    .await;

    assert!(is_card(&ask(&federated, "one").await));
    assert!(is_card(&ask(&federated, "two").await));
    assert!(is_busy(&ask(&federated, "three").await));
}

#[tokio::test]
async fn requests_that_are_not_profile_reads_do_not_spend_the_allowance() {
    let pki = Pki::new();
    let federated = deployment(&pki, |spec| {
        spec.tables.extend([
            "[profile_requests]".to_owned(),
            "per_domain_per_minute = 1".to_owned(),
            "per_domain_burst = 1".to_owned(),
        ]);
    })
    .await;

    for index in 0..3 {
        let id = format!("ping-{index}");
        federated
            .peer_sends(support::get(BOB_PHONE, ALICE, &id, support::ping()))
            .await;
        let refused = federated.peer_receives(&id).await;
        assert_eq!(
            error_condition(&refused).as_deref(),
            Some("service-unavailable")
        );
    }
    assert!(is_card(&ask(&federated, "card").await));
}

async fn load(pki: &Pki, lines: &[&str]) -> Result<(), ConfigError> {
    let mut spec = Spec::new(LOCAL, support::PEER);
    spec.top.push("peer_scope = \"public\"".to_owned());
    spec.tables
        .extend(lines.iter().map(|line| (*line).to_owned()));
    spec.load(pki).await.map(|_| ())
}

#[tokio::test]
async fn the_configuration_refuses_values_that_cannot_work() {
    let pki = Pki::new();
    let server = format!("domain = {LOCAL:?}");
    let other = "domain = \"elsewhere.test\"";
    assert!(
        load(&pki, &["[profile_requests]", "per_domain_per_minute = 20"])
            .await
            .is_ok()
    );
    assert!(matches!(
        load(&pki, &["[profile_requests]", "per_domain_burst = 0"]).await,
        Err(ConfigError::ProfileRequestOutOfRange("per_domain_burst"))
    ));
    assert!(matches!(
        load(&pki, &["[profile_requests]", "max_tracked_domains = 0"]).await,
        Err(ConfigError::ProfileRequestOutOfRange("max_tracked_domains"))
    ));
    assert!(matches!(
        load(&pki, &["[profile_requests]", "global_per_minute = 5"]).await,
        Err(ConfigError::InconsistentProfileRequests(_))
    ));
    assert!(matches!(
        load(&pki, &["[[profile_requests.servers]]", other]).await,
        Err(ConfigError::UnservedProfileRequests { index: 0 })
    ));
    assert!(matches!(
        load(
            &pki,
            &[
                "[[profile_requests.servers]]",
                server.as_str(),
                "[[profile_requests.servers]]",
                server.as_str(),
            ],
        )
        .await,
        Err(ConfigError::Duplicate { index: 1, .. })
    ));
    assert!(matches!(
        load(&pki, &["[profile_requests]", "per_domain_per_hour = 20"]).await,
        Err(ConfigError::Syntax(_))
    ));
}
