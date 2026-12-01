use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use jid::BareJid;
use minidom::Element;

use super::{
    resolve_remote_name, Admission, LookupOutcome, LookupSubject, RemoteNamePolicy,
    RemoteNamePolicyConfig, SkipReason,
};
use crate::error::{ClientError, StanzaError, StanzaErrorType};

const VIEWER: &str = "alice.example";

fn jid(value: &str) -> BareJid {
    value.parse().expect("test JID")
}

fn subject(jid: &BareJid) -> LookupSubject<'_> {
    LookupSubject {
        jid,
        viewer_domain: VIEWER,
        name_known: false,
        is_room: false,
    }
}

fn config() -> RemoteNamePolicyConfig {
    RemoteNamePolicyConfig::default()
}

#[test]
fn a_remote_unnamed_account_is_looked_up_once() {
    let mut policy = RemoteNamePolicy::new(config());
    let rawkode = jid("rawkode@rawkode.chat");
    assert_eq!(policy.request(subject(&rawkode), 0), Admission::Start);
    assert_eq!(policy.request(subject(&rawkode), 1), Admission::InFlight);
    assert_eq!(policy.in_flight(), 1);
    policy.finish(&rawkode, LookupOutcome::Found, 2);
    assert_eq!(policy.in_flight(), 0);
}

#[test]
fn own_domain_rooms_services_and_named_accounts_are_never_fetched() {
    let mut policy = RemoteNamePolicy::new(config());
    let local = jid("bob@Alice.Example.");
    assert_eq!(
        policy.request(subject(&local), 0),
        Admission::Skip(SkipReason::OwnDomain)
    );
    let room = jid("lobby@muc.rawkode.chat");
    let mut as_room = subject(&room);
    as_room.is_room = true;
    assert_eq!(
        policy.request(as_room, 0),
        Admission::Skip(SkipReason::Room)
    );
    let service = jid("rawkode.chat");
    assert_eq!(
        policy.request(subject(&service), 0),
        Admission::Skip(SkipReason::NotAnAccount)
    );
    let remote = jid("rawkode@rawkode.chat");
    let mut known = subject(&remote);
    known.name_known = true;
    assert_eq!(
        policy.request(known, 0),
        Admission::Skip(SkipReason::NameKnown)
    );
    assert_eq!(policy.in_flight(), 0);
}

#[test]
fn failures_are_negative_cached_with_outcome_specific_ttls() {
    let cfg = config();
    let mut policy = RemoteNamePolicy::new(cfg.clone());
    let absent = jid("a@remote.test");
    let transient = jid("t@remote.test");
    let refused = jid("r@remote.test");
    for (target, outcome) in [
        (&absent, LookupOutcome::Absent),
        (&transient, LookupOutcome::Transient),
        (&refused, LookupOutcome::Refused),
    ] {
        assert_eq!(policy.request(subject(target), 1_000), Admission::Start);
        policy.finish(target, outcome, 1_000);
    }

    let just_before_absent = 1_000 + cfg.absent_ttl_ms - 1;
    assert!(matches!(
        policy.request(subject(&absent), just_before_absent),
        Admission::Skip(SkipReason::NegativeCached { .. })
    ));
    // Transient failures are retried sooner than absent names.
    assert_eq!(
        policy.request(subject(&transient), 1_000 + cfg.transient_ttl_ms),
        Admission::Start
    );
    assert_eq!(
        policy.request(subject(&absent), 1_000 + cfg.absent_ttl_ms),
        Admission::Start
    );
    // A refusal is remembered longer than an absent name.
    assert!(matches!(
        policy.request(subject(&refused), 1_000 + cfg.absent_ttl_ms),
        Admission::Skip(SkipReason::NegativeCached { .. })
    ));
}

#[test]
fn the_in_flight_cap_bounds_concurrency() {
    let mut policy = RemoteNamePolicy::new(config());
    let members: Vec<BareJid> = (0..6).map(|n| jid(&format!("u{n}@remote.test"))).collect();
    for member in &members[..4] {
        assert_eq!(policy.request(subject(member), 0), Admission::Start);
    }
    assert_eq!(
        policy.request(subject(&members[4]), 0),
        Admission::Throttled {
            retry_after_ms: 250
        }
    );
    policy.finish(&members[0], LookupOutcome::Found, 10);
    assert_eq!(policy.request(subject(&members[4]), 10), Admission::Start);
}

#[test]
fn lookups_per_minute_are_bounded_and_the_window_rolls() {
    let mut policy = RemoteNamePolicy::new(config());
    for n in 0..20 {
        let member = jid(&format!("u{n}@remote.test"));
        let at = n * 1_000;
        assert_eq!(policy.request(subject(&member), at), Admission::Start);
        policy.finish(&member, LookupOutcome::Found, at);
    }
    let extra = jid("extra@remote.test");
    // The first start was at 0, so the window frees at 60_000.
    assert_eq!(
        policy.request(subject(&extra), 30_000),
        Admission::Throttled {
            retry_after_ms: 30_000
        }
    );
    assert_eq!(policy.request(subject(&extra), 60_000), Admission::Start);
}

#[test]
fn tracked_jids_are_bounded() {
    let mut policy = RemoteNamePolicy::new(RemoteNamePolicyConfig {
        max_tracked: 2,
        ..config()
    });
    for (n, at) in [(0u64, 0u64), (1, 1), (2, 2)] {
        let member = jid(&format!("u{n}@remote.test"));
        assert_eq!(policy.request(subject(&member), at), Admission::Start);
        policy.finish(&member, LookupOutcome::Absent, at);
    }
    // The soonest-expiring entry (u0) was evicted to stay within the bound.
    assert_eq!(
        policy.request(subject(&jid("u0@remote.test")), 3),
        Admission::Start
    );
}

#[test]
fn stanza_errors_classify_by_condition_and_type() {
    let error = |error_type, condition: &str| StanzaError {
        error_type,
        condition: condition.to_string(),
        text: None,
        application_condition: None,
    };
    assert_eq!(
        LookupOutcome::from_stanza_error(&error(StanzaErrorType::Cancel, "item-not-found")),
        LookupOutcome::Absent
    );
    assert_eq!(
        LookupOutcome::from_stanza_error(&error(StanzaErrorType::Cancel, "service-unavailable")),
        LookupOutcome::Refused
    );
    assert_eq!(
        LookupOutcome::from_stanza_error(&error(StanzaErrorType::Auth, "forbidden")),
        LookupOutcome::Refused
    );
    assert_eq!(
        LookupOutcome::from_stanza_error(&error(StanzaErrorType::Wait, "remote-server-timeout")),
        LookupOutcome::Transient
    );
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut context = Context::from_waker(Waker::noop());
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn element(xml: &str) -> Element {
    xml.parse().expect("valid xml")
}

fn stanza_error(error_type: StanzaErrorType, condition: &str) -> ClientError {
    ClientError::StanzaError(StanzaError {
        error_type,
        condition: condition.to_string(),
        text: None,
        application_condition: None,
    })
}

const EMPTY_RESULT: &str = "<iq xmlns='jabber:client' type='result'/>";

#[test]
fn the_chain_prefers_vcard4_and_stops_at_the_first_name() {
    let mut asked = Vec::new();
    let resolved = block_on(resolve_remote_name(&jid("rawkode@rawkode.chat"), |iq| {
        asked.push(iq.attr("to").map(str::to_string));
        async {
            Ok(element(
                "<iq xmlns='jabber:client' type='result'>\
                 <pubsub xmlns='http://jabber.org/protocol/pubsub'>\
                 <items node='urn:xmpp:vcard4'><item id='current'>\
                 <vcard xmlns='urn:ietf:params:xml:ns:vcard-4.0'>\
                 <fn><text>David Flanagan</text></fn></vcard></item></items></pubsub></iq>",
            ))
        }
    }));
    assert_eq!(resolved.name.as_deref(), Some("David Flanagan"));
    assert_eq!(resolved.outcome, LookupOutcome::Found);
    assert_eq!(asked, vec![Some("rawkode@rawkode.chat".to_string())]);
}

#[test]
fn the_chain_falls_back_to_vcard_temp_then_the_pep_nick() {
    let step = std::cell::Cell::new(0);
    let resolved = block_on(resolve_remote_name(&jid("rawkode@rawkode.chat"), |_| {
        let current = step.get();
        step.set(current + 1);
        async move {
            match current {
                0 => Err(stanza_error(StanzaErrorType::Cancel, "item-not-found")),
                1 => Ok(element(EMPTY_RESULT)),
                _ => Ok(element(
                    "<iq xmlns='jabber:client' type='result'>\
                     <pubsub xmlns='http://jabber.org/protocol/pubsub'>\
                     <items node='http://jabber.org/protocol/nick'><item id='x'>\
                     <nick xmlns='http://jabber.org/protocol/nick'>Dave</nick>\
                     </item></items></pubsub></iq>",
                )),
            }
        }
    }));
    assert_eq!(resolved.name.as_deref(), Some("Dave"));
    assert_eq!(step.get(), 3);

    let step = std::cell::Cell::new(0);
    let resolved = block_on(resolve_remote_name(&jid("rawkode@rawkode.chat"), |_| {
        let current = step.get();
        step.set(current + 1);
        async move {
            if current == 0 {
                Err(stanza_error(StanzaErrorType::Cancel, "item-not-found"))
            } else {
                Ok(element(
                    "<iq xmlns='jabber:client' type='result'>\
                     <vCard xmlns='vcard-temp'><FN>David Flanagan</FN></vCard></iq>",
                ))
            }
        }
    }));
    assert_eq!(resolved.name.as_deref(), Some("David Flanagan"));
    assert_eq!(step.get(), 2);
}

#[test]
fn the_chain_reports_the_most_severe_failure_and_stops_on_transport_errors() {
    let step = std::cell::Cell::new(0);
    let resolved = block_on(resolve_remote_name(&jid("rawkode@rawkode.chat"), |_| {
        let current = step.get();
        step.set(current + 1);
        async move {
            match current {
                0 => Err(stanza_error(StanzaErrorType::Cancel, "service-unavailable")),
                _ => Err(stanza_error(StanzaErrorType::Cancel, "item-not-found")),
            }
        }
    }));
    assert_eq!(resolved.name, None);
    assert_eq!(resolved.outcome, LookupOutcome::Refused);
    assert_eq!(step.get(), 3);

    let step = std::cell::Cell::new(0);
    let resolved = block_on(resolve_remote_name(&jid("rawkode@rawkode.chat"), |_| {
        step.set(step.get() + 1);
        async {
            Err(ClientError::IqTimeout {
                timeout: std::time::Duration::from_secs(1),
            })
        }
    }));
    assert_eq!(resolved.outcome, LookupOutcome::Transient);
    assert_eq!(step.get(), 1);

    let resolved = block_on(resolve_remote_name(
        &jid("rawkode@rawkode.chat"),
        |_| async { Ok(element(EMPTY_RESULT)) },
    ));
    assert_eq!(resolved.name, None);
    assert_eq!(resolved.outcome, LookupOutcome::Absent);
}
