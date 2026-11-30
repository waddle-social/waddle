//! Names for people on other servers, without widgets.
//!
//! A federated author ("ann@remote.example" in a room this account's
//! server hosts) shows as a bare address until a name is known. This
//! module decides who is remote, when a profile lookup is allowed, and
//! what the remote marker says. Policy, mirrored from the shared core's
//! resolver: a lookup only for a bare person address on another domain
//! that has no name yet, de-duplicated while in flight, remembered
//! when it finds nothing (longer after a refusal), at most
//! [`MAX_IN_FLIGHT`] at once and [`MAX_PER_WINDOW`] per minute.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// Lookups running at once.
pub const MAX_IN_FLIGHT: usize = 4;
/// Lookups started in any [`WINDOW`].
pub const MAX_PER_WINDOW: usize = 30;
/// The span the lookup budget is counted over.
pub const WINDOW: Duration = Duration::from_secs(60);
/// How long a lookup that found no name, or failed to ask, is not repeated.
pub const NEGATIVE_TTL: Duration = Duration::from_secs(10 * 60);
/// How long after the server answered with a stanza error.
pub const REFUSED_TTL: Duration = Duration::from_secs(60 * 60);

/// A source of time, so the policy can be tested without waiting.
pub trait Clock {
    fn now(&self) -> Instant;
}

/// The wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// The lowercase domain of a bare person address `local@domain`.
/// None for a domain alone, an occupant address (`room@muc/nick`), a full
/// address with a resource, or anything malformed.
pub fn person_domain(jid: &str) -> Option<String> {
    let jid = jid.trim();
    if jid.contains('/') {
        return None;
    }
    let (local, domain) = jid.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    Some(domain.to_lowercase())
}

/// The domain of the account's own address, whether bare or full.
pub fn account_domain(jid: &str) -> Option<String> {
    let bare = jid.split('/').next().unwrap_or(jid);
    person_domain(bare)
}

/// What the remote marker says about a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLabel {
    /// The full bare address.
    pub jid: String,
    /// The person's home server.
    pub domain: String,
}

impl RemoteLabel {
    /// The accessible name of the marker.
    pub const ACCESSIBLE_LABEL: &'static str = "Remote user";

    /// The text revealed by hover, focus or activation.
    pub fn detail(&self) -> String {
        format!("{}\nHome server: {}", self.jid, self.domain)
    }
}

/// The marker for `jid` as seen from an account on `account_domain`, or
/// none for a local person, an anonymous occupant (no real address), a
/// room or occupant address, or a malformed one.
pub fn remote_label(account_domain: &str, jid: Option<&str>) -> Option<RemoteLabel> {
    let jid = jid?.trim();
    let domain = person_domain(jid)?;
    if domain == account_domain.trim().to_lowercase() {
        return None;
    }
    Some(RemoteLabel {
        jid: jid.to_string(),
        domain,
    })
}

/// Whether what is shown for `jid` is still only its address: empty, the
/// whole address, or its local part.
pub fn lacks_name(shown: &str, jid: &str) -> bool {
    let shown = shown.trim();
    if shown.is_empty() {
        return true;
    }
    let jid = jid.trim();
    let local = jid.split('@').next().unwrap_or(jid);
    shown.eq_ignore_ascii_case(jid) || shown.eq_ignore_ascii_case(local)
}

/// How a lookup ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The profile has a name (full name, else nickname).
    Found(String),
    /// A profile with no name, or none published.
    Missing,
    /// The request could not be made or timed out.
    Failed,
    /// The server answered with a stanza error.
    Refused,
}

/// Why a lookup is not made now.
#[allow(dead_code)] // the reason is read by tests and when debugging
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// Not a remote person.
    NotRemote,
    /// A name is known already.
    Known,
    /// Asked already and still running.
    InFlight,
    /// Asked lately without a name; waiting out the negative cache.
    Cooling,
    /// Too many lookups are running.
    Busy,
    /// The lookup budget for this minute is spent.
    OverBudget,
}

/// The decision for one address.
#[allow(dead_code)] // the reason is read by tests and when debugging
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Look the profile up now; the caller reports back with
    /// [`ResolverPolicy::finish`].
    Lookup,
    Skip(Skip),
}

/// Who may be looked up, and when.
#[derive(Debug)]
pub struct ResolverPolicy<C: Clock> {
    clock: C,
    domain: String,
    in_flight: HashSet<String>,
    retry_at: HashMap<String, Instant>,
    resolved: HashSet<String>,
    started: VecDeque<Instant>,
}

impl<C: Clock> ResolverPolicy<C> {
    /// A policy for the account at `account_jid`.
    pub fn new(clock: C, account_jid: &str) -> Self {
        Self {
            clock,
            domain: account_domain(account_jid).unwrap_or_default(),
            in_flight: HashSet::new(),
            retry_at: HashMap::new(),
            resolved: HashSet::new(),
            started: VecDeque::new(),
        }
    }

    /// May `jid`'s profile be looked up now? A `Lookup` is counted as
    /// started and as in flight.
    pub fn request(&mut self, jid: &str) -> Decision {
        if self.domain.is_empty() || remote_label(&self.domain, Some(jid)).is_none() {
            return Decision::Skip(Skip::NotRemote);
        }
        let key = jid.trim().to_lowercase();
        if self.resolved.contains(&key) {
            return Decision::Skip(Skip::Known);
        }
        if self.in_flight.contains(&key) {
            return Decision::Skip(Skip::InFlight);
        }
        let now = self.clock.now();
        if let Some(until) = self.retry_at.get(&key) {
            if now < *until {
                return Decision::Skip(Skip::Cooling);
            }
        }
        if self.in_flight.len() >= MAX_IN_FLIGHT {
            return Decision::Skip(Skip::Busy);
        }
        while self
            .started
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            self.started.pop_front();
        }
        if self.started.len() >= MAX_PER_WINDOW {
            return Decision::Skip(Skip::OverBudget);
        }
        self.started.push_back(now);
        self.in_flight.insert(key);
        Decision::Lookup
    }

    /// Record how the lookup for `jid` ended.
    pub fn finish(&mut self, jid: &str, outcome: &Outcome) {
        let key = jid.trim().to_lowercase();
        self.in_flight.remove(&key);
        let wait = match outcome {
            Outcome::Found(_) => {
                self.retry_at.remove(&key);
                self.resolved.insert(key);
                return;
            }
            Outcome::Missing | Outcome::Failed => NEGATIVE_TTL,
            Outcome::Refused => REFUSED_TTL,
        };
        self.retry_at.insert(key, self.clock.now() + wait);
    }
}

/// Names found for remote people, by lowercase bare address, with the
/// policy that decides when to look for more.
#[derive(Debug)]
pub struct RemoteNames<C: Clock> {
    policy: ResolverPolicy<C>,
    names: HashMap<String, String>,
}

impl RemoteNames<SystemClock> {
    pub fn for_account(account_jid: &str) -> Self {
        Self::new(SystemClock, account_jid)
    }
}

impl<C: Clock> RemoteNames<C> {
    pub fn new(clock: C, account_jid: &str) -> Self {
        Self {
            policy: ResolverPolicy::new(clock, account_jid),
            names: HashMap::new(),
        }
    }

    /// The name found for `jid`.
    pub fn name(&self, jid: &str) -> Option<&str> {
        self.names
            .get(&jid.trim().to_lowercase())
            .map(String::as_str)
    }

    /// Every name found, by lowercase bare address.
    pub fn all(&self) -> &HashMap<String, String> {
        &self.names
    }

    /// Whether a lookup for `jid` should start now.
    pub fn wants_lookup(&mut self, jid: &str) -> bool {
        self.policy.request(jid) == Decision::Lookup
    }

    /// Record a finished lookup; true when it gave a new name, so labels
    /// should be redrawn.
    pub fn finish(&mut self, jid: &str, outcome: Outcome) -> bool {
        self.policy.finish(jid, &outcome);
        match outcome {
            Outcome::Found(name) => {
                let name = name.trim();
                if name.is_empty() {
                    return false;
                }
                self.names
                    .insert(jid.trim().to_lowercase(), name.to_string())
                    .as_deref()
                    != Some(name)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct Manual {
        base: Instant,
        elapsed: Rc<Cell<Duration>>,
    }

    impl Manual {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed: Rc::new(Cell::new(Duration::ZERO)),
            }
        }
        fn advance(&self, by: Duration) {
            self.elapsed.set(self.elapsed.get() + by);
        }
    }

    impl Clock for Manual {
        fn now(&self) -> Instant {
            self.base + self.elapsed.get()
        }
    }

    fn policy() -> (ResolverPolicy<Manual>, Manual) {
        let clock = Manual::new();
        (
            ResolverPolicy::new(clock.clone(), "me@waddle.test/laptop"),
            clock,
        )
    }

    #[test]
    fn only_a_bare_person_on_another_domain_is_remote() {
        let remote = remote_label("waddle.test", Some("Ann@Remote.Example"));
        assert_eq!(
            remote,
            Some(RemoteLabel {
                jid: "Ann@Remote.Example".into(),
                domain: "remote.example".into()
            })
        );
        assert_eq!(remote_label("waddle.test", Some("bob@WADDLE.test")), None);
        assert_eq!(remote_label("waddle.test", None), None);
        assert_eq!(remote_label("waddle.test", Some("remote.example")), None);
        assert_eq!(
            remote_label("waddle.test", Some("room@muc.remote.example/ann")),
            None
        );
        assert_eq!(remote_label("waddle.test", Some("@remote.example")), None);
    }

    #[test]
    fn the_marker_reveals_the_address_and_home_server() {
        let label = remote_label("waddle.test", Some("ann@remote.example")).unwrap();
        assert_eq!(
            label.detail(),
            "ann@remote.example\nHome server: remote.example"
        );
        assert_eq!(RemoteLabel::ACCESSIBLE_LABEL, "Remote user");
    }

    #[test]
    fn a_name_is_lacking_when_only_the_address_shows() {
        assert!(lacks_name("", "ann@remote.example"));
        assert!(lacks_name("Ann@Remote.example", "ann@remote.example"));
        assert!(lacks_name("ann", "ann@remote.example"));
        assert!(!lacks_name("Ann Lee", "ann@remote.example"));
    }

    #[test]
    fn local_and_non_person_addresses_are_never_looked_up() {
        let (mut policy, _) = policy();
        for jid in [
            "bob@waddle.test",
            "room@muc.remote.example/ann",
            "remote.example",
        ] {
            assert_eq!(
                policy.request(jid),
                Decision::Skip(Skip::NotRemote),
                "{jid}"
            );
        }
    }

    #[test]
    fn a_lookup_in_flight_is_not_repeated() {
        let (mut policy, _) = policy();
        assert_eq!(policy.request("ann@remote.example"), Decision::Lookup);
        assert_eq!(
            policy.request("ANN@remote.example"),
            Decision::Skip(Skip::InFlight)
        );
    }

    #[test]
    fn a_found_name_is_never_looked_up_again() {
        let (mut policy, clock) = policy();
        policy.request("ann@remote.example");
        policy.finish("ann@remote.example", &Outcome::Found("Ann".into()));
        clock.advance(Duration::from_secs(24 * 3600));
        assert_eq!(
            policy.request("ann@remote.example"),
            Decision::Skip(Skip::Known)
        );
    }

    #[test]
    fn a_missing_profile_is_asked_again_after_ten_minutes() {
        let (mut policy, clock) = policy();
        policy.request("ann@remote.example");
        policy.finish("ann@remote.example", &Outcome::Missing);
        clock.advance(NEGATIVE_TTL - Duration::from_secs(1));
        assert_eq!(
            policy.request("ann@remote.example"),
            Decision::Skip(Skip::Cooling)
        );
        clock.advance(Duration::from_secs(1));
        assert_eq!(policy.request("ann@remote.example"), Decision::Lookup);
    }

    #[test]
    fn a_stanza_error_waits_longer() {
        let (mut policy, clock) = policy();
        policy.request("ann@remote.example");
        policy.finish("ann@remote.example", &Outcome::Refused);
        clock.advance(NEGATIVE_TTL);
        assert_eq!(
            policy.request("ann@remote.example"),
            Decision::Skip(Skip::Cooling)
        );
        clock.advance(REFUSED_TTL - NEGATIVE_TTL);
        assert_eq!(policy.request("ann@remote.example"), Decision::Lookup);
    }

    #[test]
    fn at_most_four_lookups_run_at_once() {
        let (mut policy, _) = policy();
        for n in 0..MAX_IN_FLIGHT {
            assert_eq!(
                policy.request(&format!("u{n}@remote.example")),
                Decision::Lookup
            );
        }
        assert_eq!(
            policy.request("late@remote.example"),
            Decision::Skip(Skip::Busy)
        );
        policy.finish("u0@remote.example", &Outcome::Missing);
        assert_eq!(policy.request("late@remote.example"), Decision::Lookup);
    }

    #[test]
    fn lookups_per_minute_are_bounded() {
        let (mut policy, clock) = policy();
        for n in 0..MAX_PER_WINDOW {
            let jid = format!("u{n}@remote.example");
            assert_eq!(policy.request(&jid), Decision::Lookup);
            policy.finish(&jid, &Outcome::Found("x".into()));
        }
        assert_eq!(
            policy.request("over@remote.example"),
            Decision::Skip(Skip::OverBudget)
        );
        clock.advance(WINDOW);
        assert_eq!(policy.request("over@remote.example"), Decision::Lookup);
    }

    #[test]
    fn names_are_kept_by_lowercase_address() {
        let mut names = RemoteNames::new(Manual::new(), "me@waddle.test");
        assert!(names.wants_lookup("Ann@remote.example"));
        assert!(names.finish("Ann@remote.example", Outcome::Found(" Ann Lee ".into())));
        assert_eq!(names.name("ann@REMOTE.example"), Some("Ann Lee"));
        assert!(!names.wants_lookup("ann@remote.example"));
        assert!(!names.finish("ann@remote.example", Outcome::Found("Ann Lee".into())));
    }
}
