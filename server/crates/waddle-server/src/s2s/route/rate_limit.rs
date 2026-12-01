//! The first inbound request policy: a token bucket per remote domain for
//! the profile reads of local accounts, with a global bucket over all
//! remote domains of a served domain (ADR-0020 D7).
//!
//! The core is pure: every decision takes the time as an argument. Each
//! (served domain, remote domain) pair has a bucket that refills at the
//! configured per-minute rate up to its burst, and each served domain has a
//! global bucket; a request is allowed only when both hold a token, and
//! then costs one from each, so a request the domain's own bucket refuses
//! never spends the others' global allowance. Memory is bounded: at most
//! `max_tracked_domains` pair buckets are kept, and making room for a new
//! pair first drops the buckets that are full again (forgetting them costs
//! nothing: a new bucket starts full), then the pair used longest ago, which
//! starts over with a full bucket when it asks again.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use waddle_xmpp::counter_add;
use waddle_xmpp::identity::CanonicalDomain;

use super::policy::{
    InboundContext, InboundRequestKind, InboundRequestPolicy, PolicyDecision, PolicyRefusal,
    RateScope,
};
use crate::s2s::config::{ProfileRequestLimits, RequestRate};

/// One token bucket. The rate and burst are the caller's, so a bucket is
/// two numbers.
#[derive(Debug, Clone, Copy)]
struct TokenBucket {
    tokens: f64,
    updated: Instant,
}

impl TokenBucket {
    fn full(rate: RequestRate, now: Instant) -> Self {
        Self {
            tokens: f64::from(rate.burst),
            updated: now,
        }
    }

    /// Add what `now` has accrued since the last refill, up to the burst.
    /// A `now` before the last refill adds nothing.
    fn refill(&mut self, rate: RequestRate, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens =
            (self.tokens + elapsed * f64::from(rate.per_minute) / 60.0).min(f64::from(rate.burst));
        if now > self.updated {
            self.updated = now;
        }
    }

    fn has_token(&self) -> bool {
        self.tokens >= 1.0
    }

    fn take(&mut self) {
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    fn is_full(&self, rate: RequestRate) -> bool {
        self.tokens >= f64::from(rate.burst)
    }
}

#[derive(Debug, Clone, Copy)]
struct Tracked {
    bucket: TokenBucket,
    last_used: Instant,
}

#[derive(Debug, Default)]
struct State {
    pairs: HashMap<(CanonicalDomain, CanonicalDomain), Tracked>,
    /// One per served domain, and a request only reaches a served domain.
    globals: HashMap<CanonicalDomain, TokenBucket>,
}

/// The profile-read rate limit: a [`InboundRequestPolicy`] over
/// [`ProfileRequestLimits`].
#[derive(Debug)]
pub struct ProfileRateLimit {
    limits: ProfileRequestLimits,
    state: Mutex<State>,
}

impl ProfileRateLimit {
    pub fn new(limits: ProfileRequestLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(State::default()),
        }
    }

    /// Spend one request of `peer`'s against `served`, or say which bucket
    /// is empty.
    pub fn take(
        &self,
        served: &CanonicalDomain,
        peer: &CanonicalDomain,
        now: Instant,
    ) -> Result<(), RateScope> {
        let rates = self.limits.for_server(served);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (served.clone(), peer.clone());
        if !state.pairs.contains_key(&key) {
            make_room(&mut state.pairs, &self.limits, now);
            state.pairs.insert(
                key.clone(),
                Tracked {
                    bucket: TokenBucket::full(rates.per_domain, now),
                    last_used: now,
                },
            );
        }
        let global = state
            .globals
            .entry(served.clone())
            .or_insert_with(|| TokenBucket::full(rates.global, now));
        global.refill(rates.global, now);
        let global_has_token = global.has_token();
        let Some(tracked) = state.pairs.get_mut(&key) else {
            return Err(RateScope::Domain);
        };
        tracked.bucket.refill(rates.per_domain, now);
        tracked.last_used = now;
        if !tracked.bucket.has_token() {
            return Err(RateScope::Domain);
        }
        if !global_has_token {
            return Err(RateScope::Global);
        }
        tracked.bucket.take();
        if let Some(global) = state.globals.get_mut(served) {
            global.take();
        }
        Ok(())
    }

    /// How many pair buckets are tracked now.
    pub fn tracked(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pairs
            .len()
    }
}

/// Leave room for one more pair: drop the buckets that are full again, and
/// when none is, the one used longest ago.
fn make_room(
    pairs: &mut HashMap<(CanonicalDomain, CanonicalDomain), Tracked>,
    limits: &ProfileRequestLimits,
    now: Instant,
) {
    let max = limits.max_tracked_domains();
    if pairs.len() < max {
        return;
    }
    pairs.retain(|(served, _), tracked| {
        let rate = limits.for_server(served).per_domain;
        let mut bucket = tracked.bucket;
        bucket.refill(rate, now);
        !bucket.is_full(rate)
    });
    if pairs.len() < max {
        return;
    }
    let oldest = pairs
        .iter()
        .min_by_key(|(_, tracked)| tracked.last_used)
        .map(|(key, _)| key.clone());
    if let Some(oldest) = oldest {
        pairs.remove(&oldest);
    }
}

impl InboundRequestPolicy for ProfileRateLimit {
    fn check(&self, context: &InboundContext<'_>, now: Instant) -> PolicyDecision {
        let InboundRequestKind::ProfileRead(_) = context.request;
        match self.take(context.served, context.peer, now) {
            Ok(()) => {
                counter_add!(
                    "waddle.s2s.route.profile_requests.allowed",
                    "{stanza}",
                    "Profile reads of local accounts by remote servers that the rate limit allowed.",
                    1,
                );
                PolicyDecision::Allow
            }
            Err(scope) => {
                counter_add!(
                    "waddle.s2s.route.profile_requests.limited",
                    "{stanza}",
                    "Profile reads of local accounts by remote servers refused with resource-constraint because the asking domain, or all remote domains together, had spent their allowance.",
                    1,
                );
                PolicyDecision::Refuse(PolicyRefusal::RateLimited(scope))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::s2s::config::ProfileRequestRates;
    use crate::s2s::route::reach::ProfileRequest;

    fn domain(name: &str) -> CanonicalDomain {
        CanonicalDomain::parse_canonical(name).expect("a domain")
    }

    fn rates(
        per_minute: u32,
        burst: u32,
        global_per_minute: u32,
        global_burst: u32,
    ) -> ProfileRequestRates {
        ProfileRequestRates {
            per_domain: RequestRate { per_minute, burst },
            global: RequestRate {
                per_minute: global_per_minute,
                burst: global_burst,
            },
        }
    }

    fn limiter(rates: ProfileRequestRates, tracked: usize) -> ProfileRateLimit {
        ProfileRateLimit::new(ProfileRequestLimits::uniform(rates, tracked))
    }

    #[test]
    fn requests_within_the_burst_are_allowed_and_the_next_is_limited() {
        let now = Instant::now();
        let limit = limiter(rates(20, 3, 100, 100), 8);
        let (served, peer) = (domain("example.com"), domain("b.test"));
        for _ in 0..3 {
            assert_eq!(limit.take(&served, &peer, now), Ok(()));
        }
        assert_eq!(limit.take(&served, &peer, now), Err(RateScope::Domain));
    }

    #[test]
    fn the_bucket_refills_at_the_per_minute_rate_up_to_the_burst() {
        let now = Instant::now();
        // One token every three seconds.
        let limit = limiter(rates(20, 2, 100, 100), 8);
        let (served, peer) = (domain("example.com"), domain("b.test"));
        assert_eq!(limit.take(&served, &peer, now), Ok(()));
        assert_eq!(limit.take(&served, &peer, now), Ok(()));
        assert!(limit.take(&served, &peer, now).is_err());
        let later = now + Duration::from_secs(2);
        assert!(limit.take(&served, &peer, later).is_err());
        let later = now + Duration::from_secs(3);
        assert_eq!(limit.take(&served, &peer, later), Ok(()));
        assert!(limit.take(&served, &peer, later).is_err());
        // A long idle never banks more than the burst.
        let much_later = now + Duration::from_secs(3600);
        assert_eq!(limit.take(&served, &peer, much_later), Ok(()));
        assert_eq!(limit.take(&served, &peer, much_later), Ok(()));
        assert!(limit.take(&served, &peer, much_later).is_err());
    }

    #[test]
    fn a_clock_that_runs_backwards_adds_nothing() {
        let now = Instant::now();
        let limit = limiter(rates(60, 1, 100, 100), 8);
        let (served, peer) = (domain("example.com"), domain("b.test"));
        let later = now + Duration::from_secs(10);
        assert_eq!(limit.take(&served, &peer, later), Ok(()));
        assert!(limit.take(&served, &peer, now).is_err());
    }

    #[test]
    fn each_remote_domain_has_its_own_bucket() {
        let now = Instant::now();
        let limit = limiter(rates(20, 1, 100, 100), 8);
        let served = domain("example.com");
        let (b, c) = (domain("b.test"), domain("c.test"));
        assert_eq!(limit.take(&served, &b, now), Ok(()));
        assert!(limit.take(&served, &b, now).is_err());
        assert_eq!(limit.take(&served, &c, now), Ok(()));
    }

    #[test]
    fn the_global_bucket_bounds_all_remote_domains_together() {
        let now = Instant::now();
        let limit = limiter(rates(20, 5, 20, 2), 8);
        let served = domain("example.com");
        assert_eq!(limit.take(&served, &domain("b.test"), now), Ok(()));
        assert_eq!(limit.take(&served, &domain("c.test"), now), Ok(()));
        assert_eq!(
            limit.take(&served, &domain("d.test"), now),
            Err(RateScope::Global)
        );
        // A request the global bucket refuses costs the domain nothing: d
        // may spend its whole burst once the global bucket refills.
        let later = now + Duration::from_secs(60);
        assert_eq!(limit.take(&served, &domain("d.test"), later), Ok(()));
    }

    #[test]
    fn a_request_the_domain_bucket_refuses_spends_no_global_token() {
        let now = Instant::now();
        let limit = limiter(rates(20, 1, 20, 2), 8);
        let served = domain("example.com");
        let b = domain("b.test");
        assert_eq!(limit.take(&served, &b, now), Ok(()));
        for _ in 0..10 {
            assert_eq!(limit.take(&served, &b, now), Err(RateScope::Domain));
        }
        // One global token is left for another domain.
        assert_eq!(limit.take(&served, &domain("c.test"), now), Ok(()));
    }

    #[test]
    fn each_served_domain_follows_its_own_rates() {
        let now = Instant::now();
        let strict = domain("strict.example");
        let loose = domain("loose.example");
        let limits = ProfileRequestLimits::uniform(rates(20, 1, 100, 100), 8)
            .with_server(loose.clone(), rates(20, 4, 100, 100));
        let limit = ProfileRateLimit::new(limits);
        let peer = domain("b.test");
        assert_eq!(limit.take(&strict, &peer, now), Ok(()));
        assert!(limit.take(&strict, &peer, now).is_err());
        for _ in 0..4 {
            assert_eq!(limit.take(&loose, &peer, now), Ok(()));
        }
        assert!(limit.take(&loose, &peer, now).is_err());
    }

    #[test]
    fn tracked_domains_are_bounded_and_idle_ones_go_first() {
        let now = Instant::now();
        let limit = limiter(rates(60, 2, 1000, 1000), 3);
        let served = domain("example.com");
        let (a, b, c, d) = (
            domain("a.test"),
            domain("b.test"),
            domain("c.test"),
            domain("d.test"),
        );
        // a spends its burst and stays in debt; b and c spend one token.
        assert_eq!(limit.take(&served, &a, now), Ok(()));
        assert_eq!(limit.take(&served, &a, now), Ok(()));
        assert_eq!(limit.take(&served, &b, now), Ok(()));
        assert_eq!(limit.take(&served, &c, now), Ok(()));
        assert_eq!(limit.tracked(), 3);
        // Two seconds on, b and c are full again and a is half way. A new
        // domain drops the full ones, and a's debt is kept.
        let later = now + Duration::from_secs(1);
        assert_eq!(limit.take(&served, &d, later), Ok(()));
        assert!(limit.tracked() <= 3);
        assert_eq!(limit.take(&served, &a, later), Ok(()));
        assert!(limit.take(&served, &a, later).is_err());
    }

    #[test]
    fn when_every_bucket_is_in_debt_the_least_recently_used_is_dropped() {
        let now = Instant::now();
        let limit = limiter(rates(1, 1, 1000, 1000), 2);
        let served = domain("example.com");
        let (a, b, c) = (domain("a.test"), domain("b.test"), domain("c.test"));
        assert_eq!(limit.take(&served, &a, now), Ok(()));
        let t1 = now + Duration::from_millis(1);
        assert_eq!(limit.take(&served, &b, t1), Ok(()));
        let t2 = now + Duration::from_millis(2);
        assert_eq!(limit.take(&served, &c, t2), Ok(()));
        assert_eq!(limit.tracked(), 2);
        // b and c are tracked and in debt; a, the oldest, was dropped and
        // starts over.
        assert!(limit.take(&served, &b, t2).is_err());
        assert!(limit.take(&served, &c, t2).is_err());
    }

    #[test]
    fn the_policy_applies_to_profile_reads() {
        let now = Instant::now();
        let limit = limiter(rates(20, 1, 100, 100), 8);
        let (served, peer) = (domain("example.com"), domain("b.test"));
        let context = InboundContext {
            served: &served,
            peer: &peer,
            request: InboundRequestKind::ProfileRead(ProfileRequest::NickItems),
        };
        assert_eq!(limit.check(&context, now), PolicyDecision::Allow);
        assert_eq!(
            limit.check(&context, now),
            PolicyDecision::Refuse(PolicyRefusal::RateLimited(RateScope::Domain))
        );
    }
}
