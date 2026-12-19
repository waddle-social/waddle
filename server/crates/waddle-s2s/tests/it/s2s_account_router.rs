//! The S2S router's half of account traffic (ADR-0020 D7; gate G18;
//! `server/docs/planning/s2s-account-traffic-2047.md`), with a recording
//! account side in place of the WebSocket one: what reaches the account
//! side and in which order, the answers the router sends back and their
//! bound, the deadline after which the router abandons the account side's
//! work, IQ requests to local resources and their correlation, the bound
//! on remote requests per domain, a domain the account side no longer
//! admits, and a local account's messages and presence for remote JIDs
//! once the account side is attached, beyond the account's share of each
//! pair's queue, and everything a retired account sends refused: account
//! traffic, IQ requests and responses, and room traffic.
//!
//! `home-a.test` runs the router; `home-b.test` sends through its own
//! connection manager and keeps what it receives. No PostgreSQL, SpiceDB or
//! second process is involved.

// Each suite uses a different part of the shared fixture.
use waddle_s2s::test_support::routing as support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jid::{FullJid, Jid};
use minidom::Element;
use support::{
    error_condition, jid, remote, routed_and_capturing, send, wait_for, Routed, ARRIVES, HOME_A,
    HOME_B, QUIET,
};
use waddle_s2s::destination::{
    offer_stanza, IqOffer, StanzaOffer, UnroutableReason, REMOTE_ROUTE_OFFER_TIMEOUT,
};
use waddle_s2s::s2s::route::{
    AccountWork, LocalAccounts, ProfileRequest, RemotePrincipal, RouterLimits, MAX_ACCOUNT_REPLIES,
};
use waddle_xmpp::muc::presence::NS_MUC_USER;
use waddle_xmpp::xep::xep0199::NS_PING;
use waddle_xmpp::Stanza;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Id, Lang, Message, MessageType};
use xmpp_parsers::presence::{Presence, Type as PresenceType};

const BOB: &str = "bob@home-b.test";
const BOB_PHONE: &str = "bob@home-b.test/phone";
const ALICE: &str = "alice@home-a.test";
const ALICE_PHONE: &str = "alice@home-a.test/phone";

/// An account side that records what reaches it, answers with what a case
/// gives it, admits IQ requests while told to, and takes as long as a case
/// tells it for a given stanza.
#[derive(Default)]
struct RecordingAccounts {
    received: Mutex<Vec<(Jid, Jid, Stanza)>>,
    answers: Mutex<HashMap<String, Vec<Stanza>>>,
    admit: AtomicBool,
    occupant_requests: Mutex<Vec<bool>>,
    delays: Mutex<HashMap<String, Duration>>,
    /// The stanzas whose work the router had abandoned when it ended.
    abandoned: Mutex<Vec<String>>,
    /// The sender's domain is no longer admitted.
    domain_refused: AtomicBool,
    /// The local account has been retired.
    retired: AtomicBool,
    /// The profile reads of bare JIDs that reached the account side, with
    /// who asked.
    profile_reads: Mutex<Vec<(Jid, jid::BareJid, ProfileRequest)>>,
    /// What the account side answers a profile read with; `None` is no
    /// answer to give.
    profile_answer: Mutex<Option<Iq>>,
}

impl RecordingAccounts {
    fn received(&self) -> Vec<(Jid, Jid, Stanza)> {
        match self.received.lock() {
            Ok(received) => received.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn received_ids(&self) -> Vec<String> {
        self.received()
            .into_iter()
            .filter_map(|(_, _, stanza)| stanza_id(&stanza))
            .collect()
    }

    fn profile_reads(&self) -> Vec<(Jid, jid::BareJid, ProfileRequest)> {
        match self.profile_reads.lock() {
            Ok(reads) => reads.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn answer_profile_with(&self, answer: Option<Iq>) {
        match self.profile_answer.lock() {
            Ok(mut current) => *current = answer,
            Err(poisoned) => *poisoned.into_inner() = answer,
        }
    }

    fn answer(&self, id: &str, answers: Vec<Stanza>) {
        match self.answers.lock() {
            Ok(mut map) => map.insert(id.to_owned(), answers),
            Err(poisoned) => poisoned.into_inner().insert(id.to_owned(), answers),
        };
    }

    fn delay(&self, id: &str, delay: Duration) {
        match self.delays.lock() {
            Ok(mut delays) => delays.insert(id.to_owned(), delay),
            Err(poisoned) => poisoned.into_inner().insert(id.to_owned(), delay),
        };
    }

    fn abandoned(&self) -> Vec<String> {
        match self.abandoned.lock() {
            Ok(abandoned) => abandoned.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

fn stanza_id(stanza: &Stanza) -> Option<String> {
    match stanza {
        Stanza::Message(message) => message.id.as_ref().map(|id| id.0.clone()),
        Stanza::Presence(presence) => presence.id.clone(),
        Stanza::Iq(iq) => Some(iq.id().to_owned()),
    }
}

#[async_trait]
impl LocalAccounts for RecordingAccounts {
    fn admits(&self, _principal: &RemotePrincipal, _to: &jid::BareJid) -> bool {
        !self.domain_refused.load(Ordering::SeqCst)
    }

    async fn receive(
        &self,
        principal: &RemotePrincipal,
        to: &Jid,
        stanza: Stanza,
        work: &AccountWork,
    ) -> Vec<Stanza> {
        let id = stanza_id(&stanza).unwrap_or_default();
        let delay = match self.delays.lock() {
            Ok(delays) => delays.get(&id).copied(),
            Err(poisoned) => poisoned.into_inner().get(&id).copied(),
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if work.abandoned() {
            match self.abandoned.lock() {
                Ok(mut abandoned) => abandoned.push(id.clone()),
                Err(poisoned) => poisoned.into_inner().push(id.clone()),
            }
        }
        match self.received.lock() {
            Ok(mut received) => received.push((principal.address().clone(), to.clone(), stanza)),
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .push((principal.address().clone(), to.clone(), stanza))
            }
        }
        match self.answers.lock() {
            Ok(mut map) => map.remove(&id).unwrap_or_default(),
            Err(poisoned) => poisoned.into_inner().remove(&id).unwrap_or_default(),
        }
    }

    async fn admits_request(
        &self,
        _principal: &RemotePrincipal,
        _to: &FullJid,
        room_occupant: bool,
    ) -> bool {
        match self.occupant_requests.lock() {
            Ok(mut seen) => seen.push(room_occupant),
            Err(poisoned) => poisoned.into_inner().push(room_occupant),
        }
        self.admit.load(Ordering::SeqCst)
    }

    async fn answer_bare_request(
        &self,
        principal: &RemotePrincipal,
        to: &jid::BareJid,
        _iq: Iq,
        request: ProfileRequest,
    ) -> Option<Iq> {
        match self.profile_reads.lock() {
            Ok(mut reads) => reads.push((principal.address().clone(), to.clone(), request)),
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .push((principal.address().clone(), to.clone(), request))
            }
        }
        match self.profile_answer.lock() {
            Ok(answer) => answer.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    async fn may_send(&self, _account: &jid::BareJid) -> bool {
        !self.retired.load(Ordering::SeqCst)
    }
}

async fn with_accounts(
    limits: RouterLimits,
) -> (
    support::transport::Pki,
    Routed,
    support::Deployment,
    Arc<support::CapturingSink>,
    Arc<RecordingAccounts>,
) {
    let pki = support::Pki::new();
    let (a, b, captured) = routed_and_capturing(&pki, limits, |_| {}).await;
    let accounts = Arc::new(RecordingAccounts::default());
    assert!(a.router.attach_accounts(accounts.clone()));
    (pki, a, b, captured, accounts)
}

fn chat(from: &str, to: &str, id: &str) -> Message {
    let mut message = Message::new_with_type(MessageType::Chat, Some(jid(to)));
    message.from = Some(jid(from));
    message.id = Some(Id(id.to_owned()));
    message.bodies.insert(Lang::new(), "hi".to_owned());
    message
}

fn presence(from: &str, to: &str, type_: PresenceType, id: &str) -> Presence {
    let mut presence = Presence::new(type_);
    presence.from = Some(jid(from));
    presence.to = Some(jid(to));
    presence.id = Some(id.to_owned());
    presence
}

fn ping(from: &str, to: &str, id: &str) -> Iq {
    Iq::Get {
        from: Some(jid(from)),
        to: Some(jid(to)),
        id: id.to_owned(),
        payload: Element::builder("ping", NS_PING).build(),
    }
}

async fn offer(a: &Routed, stanza: Stanza) -> StanzaOffer {
    let to = match &stanza {
        Stanza::Message(message) => message.to.clone(),
        Stanza::Presence(presence) => presence.to.clone(),
        Stanza::Iq(iq) => iq.to().cloned(),
    }
    .expect("an addressed stanza");
    offer_stanza(
        &a.router,
        remote(&a.served, to.as_str()),
        stanza,
        a.served.local(),
        REMOTE_ROUTE_OFFER_TIMEOUT,
    )
    .await
}

#[tokio::test]
async fn account_traffic_reaches_the_account_side_with_its_principal_in_the_senders_order() {
    let (_pki, _a, b, _captured, accounts) = with_accounts(RouterLimits::default()).await;

    send(
        &b,
        HOME_B,
        HOME_A,
        presence(BOB, ALICE, PresenceType::Subscribe, "o1"),
    )
    .await;
    send(&b, HOME_B, HOME_A, chat(BOB_PHONE, ALICE, "o2")).await;
    send(&b, HOME_B, HOME_A, chat(BOB_PHONE, ALICE_PHONE, "o3")).await;
    send(
        &b,
        HOME_B,
        HOME_A,
        presence(BOB_PHONE, ALICE_PHONE, PresenceType::None, "o4"),
    )
    .await;

    let ids = wait_for(ARRIVES, || {
        let ids = accounts.received_ids();
        (ids.len() == 4).then_some(ids)
    })
    .await
    .expect("every stanza reaches the account side");
    assert_eq!(ids, vec!["o1", "o2", "o3", "o4"]);
    let received = accounts.received();
    assert_eq!(received[0].0, jid(BOB));
    assert_eq!(received[0].1, jid(ALICE));
    assert_eq!(received[2].0, jid(BOB_PHONE));
    assert_eq!(received[2].1, jid(ALICE_PHONE));
}

#[tokio::test]
async fn the_account_sides_answers_go_back_to_the_sender_within_the_bound() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    let answers: Vec<Stanza> = (0..MAX_ACCOUNT_REPLIES + 4)
        .map(|index| {
            let mut answer = Presence::new(PresenceType::None);
            answer.from = Some(jid(&["alice@home-a.test/r", &index.to_string()].concat()));
            answer.to = Some(jid(BOB));
            answer.id = Some("answer".to_owned());
            Stanza::Presence(answer)
        })
        .collect();
    accounts.answer("probe", answers);

    send(
        &b,
        HOME_B,
        HOME_A,
        presence(BOB, ALICE, PresenceType::Probe, "probe"),
    )
    .await;

    wait_for(ARRIVES, || {
        (captured.with_id("answer").len() == MAX_ACCOUNT_REPLIES).then_some(())
    })
    .await
    .expect("the answers within the bound arrive");
    tokio::time::sleep(QUIET).await;
    assert_eq!(captured.with_id("answer").len(), MAX_ACCOUNT_REPLIES);
}

#[tokio::test]
async fn an_iq_request_to_a_bare_jid_never_reaches_the_account_side() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.admit.store(true, Ordering::SeqCst);

    send(&b, HOME_B, HOME_A, ping(BOB_PHONE, ALICE, "bare")).await;

    let refusal = wait_for(ARRIVES, || captured.with_id("bare").into_iter().next())
        .await
        .expect("the request is answered");
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("service-unavailable")
    );
    assert!(accounts.received().is_empty());
    let seen = match accounts.occupant_requests.lock() {
        Ok(seen) => seen.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert!(seen.is_empty());
}

#[tokio::test]
async fn an_admitted_request_reaches_its_resource_and_only_that_resources_answer_leaves() {
    let (_pki, a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.admit.store(true, Ordering::SeqCst);

    send(&b, HOME_B, HOME_A, ping(BOB_PHONE, ALICE_PHONE, "full")).await;
    let delivered = wait_for(ARRIVES, || a.delivery.iqs("full").into_iter().next())
        .await
        .expect("the request reaches the resource");
    assert_eq!(delivered.0.as_str(), ALICE_PHONE);

    // Another resource's answer completes nothing.
    let other = a
        .offer_iq(
            BOB_PHONE,
            Iq::Result {
                from: Some(jid("alice@home-a.test/laptop")),
                to: Some(jid(BOB_PHONE)),
                id: "full".to_owned(),
                payload: None,
            },
        )
        .await;
    assert!(matches!(other, IqOffer::Accepted));
    tokio::time::sleep(QUIET).await;
    assert!(captured.with_id("full").is_empty());

    let answer = Iq::Result {
        from: Some(jid(ALICE_PHONE)),
        to: Some(jid(BOB_PHONE)),
        id: "full".to_owned(),
        payload: None,
    };
    assert!(matches!(
        a.offer_iq(BOB_PHONE, answer.clone()).await,
        IqOffer::Accepted
    ));
    let left = wait_for(ARRIVES, || captured.with_id("full").into_iter().next())
        .await
        .expect("the resource's answer leaves");
    assert_eq!(left.attr("type"), Some("result"));
    // A second answer completes nothing.
    assert!(matches!(
        a.offer_iq(BOB_PHONE, answer).await,
        IqOffer::Accepted
    ));
    tokio::time::sleep(QUIET).await;
    assert_eq!(captured.with_id("full").len(), 1);
}

#[tokio::test]
async fn a_request_the_account_side_does_not_admit_is_refused_and_not_delivered() {
    let (_pki, a, b, captured, _accounts) = with_accounts(RouterLimits::default()).await;

    send(&b, HOME_B, HOME_A, ping(BOB_PHONE, ALICE_PHONE, "refused")).await;

    let refusal = wait_for(ARRIVES, || captured.with_id("refused").into_iter().next())
        .await
        .expect("the request is answered");
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("service-unavailable")
    );
    assert!(a.delivery.iqs("refused").is_empty());
}

#[tokio::test]
async fn remote_requests_beyond_a_domains_share_are_refused_with_resource_constraint() {
    let limits = RouterLimits {
        account_requests_per_peer: 2,
        ..RouterLimits::default()
    };
    let (_pki, _a, b, captured, accounts) = with_accounts(limits).await;
    accounts.admit.store(true, Ordering::SeqCst);

    for id in ["r1", "r2", "r3"] {
        send(&b, HOME_B, HOME_A, ping(BOB_PHONE, ALICE_PHONE, id)).await;
    }

    let refusal = wait_for(ARRIVES, || captured.with_id("r3").into_iter().next())
        .await
        .expect("the third request is refused");
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("resource-constraint")
    );
    assert!(captured.with_id("r1").is_empty());
    assert!(captured.with_id("r2").is_empty());
}

#[tokio::test]
async fn a_slow_account_side_is_abandoned_at_its_deadline_and_the_sender_moves_on() {
    let limits = RouterLimits {
        account_timeout: Duration::from_millis(200),
        ..RouterLimits::default()
    };
    let (_pki, _a, b, captured, accounts) = with_accounts(limits).await;
    let slow = Duration::from_secs(3);
    accounts.delay("slow", slow);
    accounts.answer(
        "slow",
        vec![Stanza::Presence(presence(
            ALICE,
            BOB,
            PresenceType::Subscribed,
            "late",
        ))],
    );

    let started = tokio::time::Instant::now();
    send(
        &b,
        HOME_B,
        HOME_A,
        presence(BOB, ALICE, PresenceType::Subscribe, "slow"),
    )
    .await;
    // The same sender's next stanza is decided after the slow one's
    // deadline, long before its work ends.
    send(&b, HOME_B, HOME_A, chat(BOB_PHONE, ALICE, "next")).await;
    wait_for(ARRIVES, || {
        accounts
            .received_ids()
            .contains(&"next".to_owned())
            .then_some(())
    })
    .await
    .expect("the next stanza reaches the account side");
    assert!(
        started.elapsed() < slow,
        "the worker waited for the slow stanza: {:?}",
        started.elapsed()
    );
    assert!(!accounts.received_ids().contains(&"slow".to_owned()));

    // The slow work ends abandoned, after the next stanza, and its answer
    // never leaves.
    wait_for(ARRIVES, || {
        accounts
            .abandoned()
            .contains(&"slow".to_owned())
            .then_some(())
    })
    .await
    .expect("the slow work sees that it was abandoned");
    assert_eq!(accounts.received_ids(), vec!["next", "slow"]);
    let control = ping(BOB_PHONE, HOME_A, "after-slow");
    send(&b, HOME_B, HOME_A, control).await;
    wait_for(ARRIVES, || {
        captured.with_id("after-slow").into_iter().next()
    })
    .await
    .expect("the server answers a ping on the same pair after the slow work ended");
    assert!(captured.with_id("late").is_empty());
}

#[tokio::test]
async fn a_request_from_a_domain_the_account_side_no_longer_admits_is_not_answered() {
    let (_pki, a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.admit.store(true, Ordering::SeqCst);
    accounts.domain_refused.store(true, Ordering::SeqCst);

    // A barrier behind the request on both of its paths: a message from
    // the same sender, decided after the request on the sender's queue,
    // whose answer the recording side gives and the router writes on the
    // pair's reply queue after anything the request caused.
    let mut answer = Presence::new(PresenceType::Unavailable);
    answer.from = Some(jid(ALICE_PHONE));
    answer.to = Some(jid(BOB_PHONE));
    answer.id = Some("unadmitted-barrier-answer".to_owned());
    accounts.answer("unadmitted-barrier", vec![Stanza::Presence(answer)]);
    send(
        &b,
        HOME_B,
        HOME_A,
        ping(BOB_PHONE, ALICE_PHONE, "unadmitted"),
    )
    .await;
    send(
        &b,
        HOME_B,
        HOME_A,
        chat(BOB_PHONE, ALICE, "unadmitted-barrier"),
    )
    .await;
    wait_for(ARRIVES, || {
        captured
            .with_id("unadmitted-barrier-answer")
            .into_iter()
            .next()
    })
    .await
    .expect("the barrier's answer arrives");

    assert!(captured.with_id("unadmitted").is_empty());
    assert!(a.delivery.iqs("unadmitted").is_empty());
    let asked = match accounts.occupant_requests.lock() {
        Ok(seen) => seen.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert!(asked.is_empty(), "the request was decided: {asked:?}");
}

#[tokio::test]
async fn with_an_account_side_a_local_accounts_direct_message_and_subscription_leave() {
    let (_pki, a, _b, captured, _accounts) = with_accounts(RouterLimits::default()).await;

    let accepted = offer(&a, Stanza::Message(chat(ALICE_PHONE, BOB, "dm"))).await;
    assert!(matches!(accepted, StanzaOffer::Accepted), "{accepted:?}");
    let subscribe = offer(
        &a,
        Stanza::Presence(presence(ALICE, BOB, PresenceType::Subscribe, "sub")),
    )
    .await;
    assert!(matches!(subscribe, StanzaOffer::Accepted), "{subscribe:?}");
    let directed = offer(
        &a,
        Stanza::Presence(presence(
            ALICE_PHONE,
            BOB_PHONE,
            PresenceType::Unavailable,
            "gone",
        )),
    )
    .await;
    assert!(matches!(directed, StanzaOffer::Accepted), "{directed:?}");

    for id in ["dm", "sub", "gone"] {
        wait_for(ARRIVES, || captured.with_id(id).into_iter().next())
            .await
            .unwrap_or_else(|| panic!("`{id}` leaves"));
    }
}

#[tokio::test]
async fn a_retired_accounts_stanzas_never_leave() {
    let (_pki, a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.retired.store(true, Ordering::SeqCst);

    // Neither an IQ request nor a response.
    for iq in [
        ping(ALICE_PHONE, BOB_PHONE, "retired-ping"),
        Iq::Result {
            from: Some(jid(ALICE_PHONE)),
            to: Some(jid(BOB_PHONE)),
            id: "retired-result".to_owned(),
            payload: None,
        },
    ] {
        let to = iq.to().cloned().expect("an addressed IQ");
        let refused = a.offer_iq(to.as_str(), iq).await;
        assert!(
            matches!(
                refused,
                IqOffer::Refused {
                    reason: UnroutableReason::RefusedByPolicy,
                    ..
                }
            ),
            "{refused:?}"
        );
    }
    // Nor room traffic: a join of a remote room.
    let mut join = presence(
        ALICE_PHONE,
        "room@home-b.test/alice",
        PresenceType::None,
        "retired-join",
    );
    join.payloads
        .push(Element::builder("x", waddle_xmpp::muc::presence::NS_MUC).build());
    let refused = offer(&a, Stanza::Presence(join)).await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );

    for stanza in [
        Stanza::Message(chat(ALICE_PHONE, BOB, "retired-dm")),
        Stanza::Presence(presence(ALICE, BOB, PresenceType::Subscribe, "retired-sub")),
        Stanza::Presence(presence(ALICE, BOB, PresenceType::Probe, "retired-probe")),
        Stanza::Presence(presence(
            ALICE_PHONE,
            BOB,
            PresenceType::None,
            "retired-broadcast",
        )),
    ] {
        let refused = offer(&a, stanza).await;
        assert!(
            matches!(
                refused,
                StanzaOffer::Refused {
                    reason: UnroutableReason::RefusedByPolicy,
                    ..
                }
            ),
            "{refused:?}"
        );
    }
    send(
        &b,
        HOME_B,
        HOME_A,
        ping(BOB_PHONE, HOME_A, "retired-control"),
    )
    .await;
    wait_for(ARRIVES, || {
        captured.with_id("retired-control").into_iter().next()
    })
    .await
    .expect("the server answers a ping on the same pair");
    tokio::time::sleep(QUIET).await;
    assert!(captured
        .stanzas()
        .iter()
        .all(|stanza| stanza.attr("id") == Some("retired-control")));
}

#[tokio::test]
async fn an_account_beyond_its_share_of_the_pair_queues_is_refused_as_a_full_queue_refuses() {
    let limits = RouterLimits {
        account_queue_per_sender: 0,
        ..RouterLimits::default()
    };
    let (_pki, a, _b, _captured, _accounts) = with_accounts(limits).await;

    let refused = offer(&a, Stanza::Message(chat(ALICE_PHONE, BOB, "share"))).await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::EgressBusy,
                ..
            }
        ),
        "{refused:?}"
    );
    let refused = offer(
        &a,
        Stanza::Presence(presence(ALICE, BOB, PresenceType::Probe, "share-probe")),
    )
    .await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::EgressBusy,
                ..
            }
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn an_accounts_share_is_per_pair_so_a_silent_domain_holds_back_no_other() {
    const SILENT: &str = "silent.test";
    let limits = RouterLimits {
        account_queue_per_sender: 1,
        ..RouterLimits::default()
    };
    // A domain whose listener accepts connections and never speaks: a
    // stanza for it holds its place until the negotiation deadline.
    let (silent, silent_address) = support::listener().await;
    let pki = support::Pki::new();
    let (a, _b, captured) = routed_and_capturing(&pki, limits, move |spec| {
        spec.allow.push(SILENT);
        spec.private.push(SILENT);
        spec.endpoints.push((SILENT, silent_address));
    })
    .await;
    assert!(a
        .router
        .attach_accounts(Arc::new(RecordingAccounts::default())));

    let held = offer(
        &a,
        Stanza::Message(chat(ALICE_PHONE, "carol@silent.test", "held")),
    )
    .await;
    assert!(matches!(held, StanzaOffer::Accepted), "{held:?}");
    // The share for that pair is full,
    let beyond = offer(
        &a,
        Stanza::Message(chat(ALICE_PHONE, "carol@silent.test", "beyond")),
    )
    .await;
    assert!(
        matches!(
            beyond,
            StanzaOffer::Refused {
                reason: UnroutableReason::EgressBusy,
                ..
            }
        ),
        "{beyond:?}"
    );
    // but the account's traffic to another domain still leaves.
    let elsewhere = offer(&a, Stanza::Message(chat(ALICE_PHONE, BOB, "elsewhere"))).await;
    assert!(matches!(elsewhere, StanzaOffer::Accepted), "{elsewhere:?}");
    wait_for(ARRIVES, || captured.with_id("elsewhere").into_iter().next())
        .await
        .expect("the message to the other domain leaves");
    drop(silent);
}

/// A room invites accounts of the other tenants of its process, over the
/// in-process route, and nobody at another server.
#[tokio::test]
async fn a_rooms_invitation_never_leaves_for_another_server() {
    const MUC_A: &str = "muc.home-a.test";
    let pki = support::Pki::new();
    // The room's service has a stream of its own to the peer, as in a
    // deployment, so that the route alone can refuse the invitation.
    let (a, _b, captured) = routed_and_capturing(&pki, RouterLimits::default(), |spec| {
        spec.local.push(MUC_A);
    })
    .await;
    assert!(a
        .router
        .attach_accounts(Arc::new(RecordingAccounts::default())));
    let mut invitation = chat(&format!("event-1@{MUC_A}"), BOB, "invite");
    invitation.type_ = MessageType::Normal;
    invitation.bodies.clear();
    invitation.payloads.push(
        Element::builder("x", NS_MUC_USER)
            .append(Element::builder("invite", NS_MUC_USER).build())
            .build(),
    );
    let refused = offer_stanza(
        &a.router,
        remote(&a.served, BOB),
        Stanza::Message(invitation),
        jid(MUC_A).domain(),
        REMOTE_ROUTE_OFFER_TIMEOUT,
    )
    .await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );
    tokio::time::sleep(QUIET).await;
    assert!(captured.with_id("invite").is_empty());
}

#[tokio::test]
async fn groupchat_outside_a_joined_room_and_the_dm_pin_marker_never_leave() {
    let (_pki, a, _b, _captured, _accounts) = with_accounts(RouterLimits::default()).await;

    let mut groupchat = chat(ALICE_PHONE, "room@home-b.test", "gc");
    groupchat.type_ = MessageType::Groupchat;
    let refused = offer(&a, Stanza::Message(groupchat)).await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );

    let mut pin = chat(ALICE_PHONE, BOB, "pin");
    pin.payloads.push(
        Element::builder("pinned", waddle_xmpp::xep::xep_waddle_pin::NS_WADDLE_PIN_V0).build(),
    );
    let refused = offer(&a, Stanza::Message(pin)).await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );
}

#[tokio::test]
async fn without_an_account_side_account_traffic_stays_refused_in_both_directions() {
    let pki = support::Pki::new();
    let (a, b, captured) = routed_and_capturing(&pki, RouterLimits::default(), |_| {}).await;

    let refused = offer(&a, Stanza::Message(chat(ALICE_PHONE, BOB, "dm"))).await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );
    let refused = offer(
        &a,
        Stanza::Presence(presence(ALICE, BOB, PresenceType::Subscribe, "sub")),
    )
    .await;
    assert!(
        matches!(
            refused,
            StanzaOffer::Refused {
                reason: UnroutableReason::RefusedByPolicy,
                ..
            }
        ),
        "{refused:?}"
    );

    send(&b, HOME_B, HOME_A, chat(BOB_PHONE, ALICE, "in")).await;
    let refusal = wait_for(ARRIVES, || captured.with_id("in").into_iter().next())
        .await
        .expect("the message is refused");
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("service-unavailable")
    );
}

const NS_VCARD: &str = "vcard-temp";
const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_PUBSUB_OWNER: &str = "http://jabber.org/protocol/pubsub#owner";
const NS_NICK_NODE: &str = "http://jabber.org/protocol/nick";

fn vcard_get(from: &str, to: &str, id: &str) -> Iq {
    Iq::Get {
        from: Some(jid(from)),
        to: Some(jid(to)),
        id: id.to_owned(),
        payload: Element::builder("vCard", NS_VCARD).build(),
    }
}

fn items_payload(namespace: &str, node: &str) -> Element {
    Element::builder("pubsub", namespace)
        .append(
            Element::builder("items", namespace)
                .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
                .build(),
        )
        .build()
}

fn items_get(from: &str, to: &str, id: &str, node: &str) -> Iq {
    Iq::Get {
        from: Some(jid(from)),
        to: Some(jid(to)),
        id: id.to_owned(),
        payload: items_payload(NS_PUBSUB, node),
    }
}

/// A result from the account to Bob's resource, carrying a vCard whose `FN`
/// is `name` and whose `PHOTO` binary value is `photo_bytes` characters.
fn vcard_result(id: &str, name: &str, photo_bytes: usize) -> Iq {
    let photo = Element::builder("PHOTO", NS_VCARD)
        .append(Element::builder("TYPE", NS_VCARD).append("image/png"))
        .append(Element::builder("BINVAL", NS_VCARD).append("A".repeat(photo_bytes)))
        .build();
    Iq::Result {
        from: Some(jid(ALICE)),
        to: Some(jid(BOB_PHONE)),
        id: id.to_owned(),
        payload: Some(
            Element::builder("vCard", NS_VCARD)
                .append(Element::builder("FN", NS_VCARD).append(name))
                .append(photo)
                .build(),
        ),
    }
}

#[tokio::test]
async fn a_profile_read_of_a_bare_jid_reaches_the_account_side_and_its_answer_leaves() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.answer_profile_with(Some(vcard_result("card", "Alice", 0)));

    send(&b, HOME_B, HOME_A, vcard_get(BOB_PHONE, ALICE, "card")).await;
    send(
        &b,
        HOME_B,
        HOME_A,
        items_get(BOB_PHONE, ALICE, "nick", NS_NICK_NODE),
    )
    .await;
    send(
        &b,
        HOME_B,
        HOME_A,
        items_get(BOB_PHONE, ALICE, "v4", "urn:xmpp:vcard4"),
    )
    .await;

    let answered = wait_for(ARRIVES, || captured.with_id("card").into_iter().next())
        .await
        .expect("the vCard is answered");
    assert_eq!(answered.attr("type"), Some("result"));
    assert_eq!(answered.attr("from"), Some(ALICE));
    wait_for(ARRIVES, || {
        (accounts.profile_reads().len() == 3).then_some(())
    })
    .await
    .expect("every read reaches the account side");
    let reads = accounts.profile_reads();
    assert_eq!(
        reads.iter().map(|read| read.2).collect::<Vec<_>>(),
        vec![
            ProfileRequest::VCardTemp,
            ProfileRequest::NickItems,
            ProfileRequest::VCard4Items
        ]
    );
    for (asker, account, _) in reads {
        assert_eq!(asker, jid(BOB_PHONE));
        assert_eq!(account.as_str(), ALICE);
    }
    // Nothing is delivered through the stanza path of the account side.
    assert!(accounts.received().is_empty());
}

#[tokio::test]
async fn a_profile_read_the_account_side_has_no_answer_for_is_service_unavailable() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.answer_profile_with(None);

    send(&b, HOME_B, HOME_A, vcard_get(BOB_PHONE, ALICE, "none")).await;

    let refusal = wait_for(ARRIVES, || captured.with_id("none").into_iter().next())
        .await
        .expect("the read is answered");
    assert_eq!(refusal.attr("type"), Some("error"));
    assert_eq!(refusal.attr("from"), Some(ALICE));
    assert_eq!(
        error_condition(&refusal).as_deref(),
        Some("service-unavailable")
    );
}

#[tokio::test]
async fn a_profile_read_from_a_domain_that_is_no_longer_admitted_gets_nothing() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.answer_profile_with(Some(vcard_result("late", "Alice", 0)));
    accounts.domain_refused.store(true, Ordering::SeqCst);

    send(&b, HOME_B, HOME_A, vcard_get(BOB_PHONE, ALICE, "late")).await;

    tokio::time::sleep(QUIET).await;
    assert!(captured.with_id("late").is_empty());
    assert!(accounts.profile_reads().is_empty());
}

#[tokio::test]
async fn an_answer_too_large_for_the_stream_is_replaced_by_resource_constraint() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    // Larger than the 512 KiB a stream's stanzas may be.
    accounts.answer_profile_with(Some(vcard_result("big", "Alice", 600 * 1024)));

    send(&b, HOME_B, HOME_A, vcard_get(BOB_PHONE, ALICE, "big")).await;

    let answered = wait_for(ARRIVES, || captured.with_id("big").into_iter().next())
        .await
        .expect("the read is answered");
    assert_eq!(answered.attr("type"), Some("error"));
    assert_eq!(
        error_condition(&answered).as_deref(),
        Some("resource-constraint")
    );
}

#[tokio::test]
async fn only_the_reviewed_profile_reads_of_a_bare_jid_reach_the_account_side() {
    let (_pki, _a, b, captured, accounts) = with_accounts(RouterLimits::default()).await;
    accounts.answer_profile_with(Some(vcard_result("never", "Alice", 0)));

    let vcard_set = Iq::Set {
        from: Some(jid(BOB_PHONE)),
        to: Some(jid(ALICE)),
        id: "set".to_owned(),
        payload: Element::builder("vCard", NS_VCARD).build(),
    };
    let other_node = items_get(BOB_PHONE, ALICE, "other", "http://jabber.org/protocol/tune");
    let mut extra_payload = items_payload(NS_PUBSUB, NS_NICK_NODE);
    extra_payload.append_child(Element::builder("subscriptions", NS_PUBSUB).build());
    let extra_child = Iq::Get {
        from: Some(jid(BOB_PHONE)),
        to: Some(jid(ALICE)),
        id: "extra".to_owned(),
        payload: extra_payload,
    };
    let items_set = Iq::Set {
        from: Some(jid(BOB_PHONE)),
        to: Some(jid(ALICE)),
        id: "items-set".to_owned(),
        payload: items_payload(NS_PUBSUB, NS_NICK_NODE),
    };
    let owner_namespace = Iq::Get {
        from: Some(jid(BOB_PHONE)),
        to: Some(jid(ALICE)),
        id: "owner".to_owned(),
        payload: items_payload(NS_PUBSUB_OWNER, NS_NICK_NODE),
    };
    for iq in [
        vcard_set,
        other_node,
        extra_child,
        items_set,
        owner_namespace,
        ping(BOB_PHONE, ALICE, "ping"),
    ] {
        let id = iq.id().to_owned();
        send(&b, HOME_B, HOME_A, iq).await;
        let refusal = wait_for(ARRIVES, || captured.with_id(&id).into_iter().next())
            .await
            .expect("the request is answered");
        assert_eq!(
            error_condition(&refusal).as_deref(),
            Some("service-unavailable"),
            "{id}"
        );
    }
    assert!(accounts.profile_reads().is_empty());
    assert!(accounts.received().is_empty());
}
