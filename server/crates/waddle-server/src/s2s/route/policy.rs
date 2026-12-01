//! Policies the router consults before it answers a request from a remote
//! server (ADR-0020 D7).
//!
//! A policy is a decision made from who asks and what kind of request it
//! is, never from what the request would find: the router asks the chain
//! before it reads anything for the answer, so a refusal says nothing about
//! the account asked about. The chain is built once from the S2S
//! configuration ([`InboundPolicies::from_config`]); a request is answered
//! only when every policy allows it, and the first refusal is the one sent.
//! A policy that spends a budget when it allows (a rate limiter) belongs
//! after the policies that only refuse, so that a request another policy
//! refuses is not charged.
//!
//! The first kind of request that passes through the chain is the profile
//! read of a local account's bare JID ([`ProfileRequest`]), and the first
//! policy is [`ProfileRateLimit`]. Further requests and policies are added
//! here, not in the handlers that answer them.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::Instant;

use waddle_xmpp::identity::CanonicalDomain;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

use super::rate_limit::ProfileRateLimit;
use super::reach::ProfileRequest;
use crate::s2s::config::S2sConfig;

/// What a remote server asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundRequestKind {
    /// A read of a local account's profile from its bare JID.
    ProfileRead(ProfileRequest),
}

/// One request, as a policy sees it.
#[derive(Debug, Clone, Copy)]
pub struct InboundContext<'a> {
    /// The served domain (virtual host) the request is addressed to.
    pub served: &'a CanonicalDomain,
    /// The remote domain that asks, as its stream's evidence proves it.
    pub peer: &'a CanonicalDomain,
    pub request: InboundRequestKind,
}

/// Which bucket a rate limit found empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateScope {
    /// The asking domain's own bucket.
    Domain,
    /// The bucket shared by every remote domain of the served domain.
    Global,
}

/// Why a policy refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyRefusal {
    /// The asker spent its allowance of requests.
    RateLimited(RateScope),
}

impl PolicyRefusal {
    /// The stanza error the asker receives: `resource-constraint` with type
    /// `wait` (RFC 6120 §8.3.3.18: the server is busy, and the requester
    /// may try again later), and text that names no account.
    pub fn stanza_error(&self) -> (ErrorType, DefinedCondition, &'static str) {
        match self {
            Self::RateLimited(_) => (
                ErrorType::Wait,
                DefinedCondition::ResourceConstraint,
                "Too many requests from this server; try again later.",
            ),
        }
    }
}

/// A policy's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Refuse(PolicyRefusal),
}

/// A policy on requests from remote servers. `now` is the time of the
/// decision, supplied by the caller so that a policy keeps no clock.
pub trait InboundRequestPolicy: Send + Sync + Debug {
    fn check(&self, context: &InboundContext<'_>, now: Instant) -> PolicyDecision;
}

/// The policies a router consults, in order.
#[derive(Debug, Clone, Default)]
pub struct InboundPolicies {
    chain: Vec<Arc<dyn InboundRequestPolicy>>,
}

impl InboundPolicies {
    /// No policy: every request is allowed.
    pub fn none() -> Self {
        Self::default()
    }

    /// The chain a deployment runs under `config`: the profile-read rate
    /// limit.
    pub fn from_config(config: &S2sConfig) -> Self {
        Self::none().with(Arc::new(ProfileRateLimit::new(
            config.profile_requests().clone(),
        )))
    }

    /// The chain with `policy` added last.
    #[must_use]
    pub fn with(mut self, policy: Arc<dyn InboundRequestPolicy>) -> Self {
        self.chain.push(policy);
        self
    }

    /// Ask each policy in turn; the first refusal ends the walk.
    pub fn check(&self, context: &InboundContext<'_>, now: Instant) -> PolicyDecision {
        for policy in &self.chain {
            if let PolicyDecision::Refuse(refusal) = policy.check(context, now) {
                return PolicyDecision::Refuse(refusal);
            }
        }
        PolicyDecision::Allow
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug)]
    struct Counting {
        calls: Arc<AtomicUsize>,
        decision: PolicyDecision,
    }

    impl InboundRequestPolicy for Counting {
        fn check(&self, _: &InboundContext<'_>, _: Instant) -> PolicyDecision {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.decision
        }
    }

    fn domain(name: &str) -> CanonicalDomain {
        CanonicalDomain::parse_canonical(name).expect("a domain")
    }

    #[test]
    fn an_empty_chain_allows_and_the_first_refusal_stops_the_walk() {
        let served = domain("example.com");
        let peer = domain("home-b.test");
        let context = InboundContext {
            served: &served,
            peer: &peer,
            request: InboundRequestKind::ProfileRead(ProfileRequest::VCardTemp),
        };
        let now = Instant::now();
        assert_eq!(
            InboundPolicies::none().check(&context, now),
            PolicyDecision::Allow
        );

        let refusal = PolicyDecision::Refuse(PolicyRefusal::RateLimited(RateScope::Domain));
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let chain = InboundPolicies::none()
            .with(Arc::new(Counting {
                calls: Arc::clone(&first),
                decision: refusal,
            }))
            .with(Arc::new(Counting {
                calls: Arc::clone(&second),
                decision: PolicyDecision::Allow,
            }));
        assert_eq!(chain.check(&context, now), refusal);
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_rate_refusal_is_resource_constraint_of_type_wait() {
        let (kind, condition, _) = PolicyRefusal::RateLimited(RateScope::Global).stanza_error();
        assert_eq!(kind, ErrorType::Wait);
        assert_eq!(condition, DefinedCondition::ResourceConstraint);
    }
}
