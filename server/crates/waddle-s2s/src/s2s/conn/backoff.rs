//! The outbound backoff table and the table of remote domains found to have
//! no endpoint (ADR-0020 gate G7).
//!
//! Both tables are bounded, and both used to find the entry to expire or to
//! replace by scanning every entry, on every recorded failure. At the
//! ceiling of 65,536 destinations that is a scan per failed dial, which an
//! attacker who can make this server dial arbitrary domains turns into the
//! cost of every dial. Each table now keeps ordered indexes beside its
//! entries, so recording a failure, forgetting, replacing and removing cost
//! the logarithm of the table, and an entry moves between indexes at most
//! once per update (amortised constant index moves).

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use waddle_xmpp::identity::CanonicalDomain;

use super::endpoints::ResolveError;

#[derive(Debug, Clone, Copy)]
struct Backoff {
    failures: u32,
    retry_at: Instant,
    /// When the entry last recorded a failure.
    updated: Instant,
    /// Whether the entry sits in `settled` (its wait had passed when last
    /// looked at) rather than in `waiting`.
    settled: bool,
}

/// How long the waits are: the doubling from `initial` up to `max`, and
/// the horizon after which a passed wait is forgotten (also `max`).
#[derive(Debug, Clone, Copy)]
pub(super) struct BackoffTiming {
    pub(super) initial: Duration,
    pub(super) max: Duration,
}

/// Outbound backoff of failing remote domains, bounded to `capacity`
/// entries.
///
/// An entry is kept at least until its wait has passed. An entry whose
/// wait passed longer ago than the maximum backoff is forgotten, so a later
/// failure starts again from the initial wait. When the table is full, a
/// new domain's entry replaces only the entry updated longest ago among
/// those whose wait has passed, and when every entry is still waiting the
/// new failure is not recorded.
#[derive(Debug)]
pub(super) struct BackoffTable {
    capacity: usize,
    entries: HashMap<CanonicalDomain, Backoff>,
    /// Every entry by when its wait ends: the forgetting order.
    by_retry: BTreeSet<(Instant, CanonicalDomain)>,
    /// Entries last seen still waiting, by when their wait ends: the order
    /// they settle in.
    waiting: BTreeSet<(Instant, CanonicalDomain)>,
    /// Entries whose wait has passed, by when they were updated: the order
    /// they are replaced in.
    settled: BTreeSet<(Instant, CanonicalDomain)>,
}

impl BackoffTable {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            by_retry: BTreeSet::new(),
            waiting: BTreeSet::new(),
            settled: BTreeSet::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// When `remote`'s wait ends, if it has an entry.
    pub(super) fn retry_at(&self, remote: &CanonicalDomain) -> Option<Instant> {
        self.entries.get(remote).map(|entry| entry.retry_at)
    }

    /// How many consecutive failures `remote` has recorded.
    #[cfg(test)]
    fn failures(&self, remote: &CanonicalDomain) -> Option<u32> {
        self.entries.get(remote).map(|entry| entry.failures)
    }

    /// Forget the backoff of `remote` after a successful attempt.
    pub(super) fn remove(&mut self, remote: &CanonicalDomain) {
        if let Some(entry) = self.entries.remove(remote) {
            self.unindex(remote, &entry);
        }
    }

    fn unindex(&mut self, remote: &CanonicalDomain, entry: &Backoff) {
        self.by_retry.remove(&(entry.retry_at, remote.clone()));
        if entry.settled {
            self.settled.remove(&(entry.updated, remote.clone()));
        } else {
            self.waiting.remove(&(entry.retry_at, remote.clone()));
        }
    }

    /// Forget every entry whose wait passed `horizon` or longer ago.
    fn forget_old(&mut self, now: Instant, horizon: Duration) {
        while let Some((retry_at, _)) = self.by_retry.first() {
            if now.saturating_duration_since(*retry_at) < horizon {
                break;
            }
            let Some((_, domain)) = self.by_retry.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&domain) {
                if entry.settled {
                    self.settled.remove(&(entry.updated, domain));
                } else {
                    self.waiting.remove(&(entry.retry_at, domain));
                }
            }
        }
    }

    /// Move every entry whose wait has passed by `now` to the replaceable
    /// ones.
    fn settle(&mut self, now: Instant) {
        while let Some((retry_at, _)) = self.waiting.first() {
            if *retry_at > now {
                break;
            }
            let Some((_, domain)) = self.waiting.pop_first() else {
                break;
            };
            if let Some(entry) = self.entries.get_mut(&domain) {
                entry.settled = true;
                self.settled.insert((entry.updated, domain));
            }
        }
    }

    /// Record a failed outbound attempt to `remote` at `now`: the wait
    /// doubles from the initial backoff up to the maximum. Returns `false`
    /// when the table is full of waiting entries and the failure was not
    /// recorded.
    pub(super) fn record_failure(
        &mut self,
        remote: &CanonicalDomain,
        now: Instant,
        timing: BackoffTiming,
    ) -> bool {
        self.forget_old(now, timing.max);
        if !self.entries.contains_key(remote) && self.entries.len() >= self.capacity {
            self.settle(now);
            let Some((_, victim)) = self.settled.first().cloned() else {
                return false;
            };
            self.remove(&victim);
        }
        let previous = self.entries.get(remote).copied();
        let failures = previous.map_or(1, |entry| entry.failures.saturating_add(1));
        if let Some(previous) = previous {
            self.unindex(remote, &previous);
        }
        let exponent = failures.saturating_sub(1).min(31);
        let wait = timing
            .initial
            .saturating_mul(1u32 << exponent)
            .min(timing.max);
        let retry_at = now + wait;
        self.entries.insert(
            remote.clone(),
            Backoff {
                failures,
                retry_at,
                updated: now,
                settled: false,
            },
        );
        self.by_retry.insert((retry_at, remote.clone()));
        self.waiting.insert((retry_at, remote.clone()));
        true
    }
}

/// A remembered lookup that found no endpoint.
#[derive(Debug, Clone, Copy)]
struct NoEndpoint {
    until: Instant,
    error: ResolveError,
}

/// Remote domains whose endpoint lookup found nothing, until when that
/// answer is repeated without a new lookup. The table holds at most as many
/// domains as its capacity; when it is full of current entries, the one that
/// expires first makes room, which costs that domain only one more token
/// later.
#[derive(Debug)]
pub(super) struct NoEndpointTable {
    capacity: usize,
    entries: HashMap<CanonicalDomain, NoEndpoint>,
    by_until: BTreeSet<(Instant, CanonicalDomain)>,
}

impl NoEndpointTable {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            by_until: BTreeSet::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The answer remembered for `remote`, while it lasts at `now`.
    pub(super) fn get(&self, remote: &CanonicalDomain, now: Instant) -> Option<ResolveError> {
        self.entries
            .get(remote)
            .filter(|entry| entry.until > now)
            .map(|entry| entry.error)
    }

    /// Remember until `until` that `remote` has no endpoint, as `error`
    /// says. `now` expires the answers that ran out.
    pub(super) fn record(
        &mut self,
        remote: &CanonicalDomain,
        error: ResolveError,
        now: Instant,
        until: Instant,
    ) {
        while let Some((expires, _)) = self.by_until.first() {
            if *expires > now {
                break;
            }
            if let Some((_, domain)) = self.by_until.pop_first() {
                self.entries.remove(&domain);
            }
        }
        if let Some(previous) = self.entries.remove(remote) {
            self.by_until.remove(&(previous.until, remote.clone()));
        } else if self.entries.len() >= self.capacity {
            if let Some((_, first)) = self.by_until.pop_first() {
                self.entries.remove(&first);
            }
        }
        self.entries
            .insert(remote.clone(), NoEndpoint { until, error });
        self.by_until.insert((until, remote.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMING: BackoffTiming = BackoffTiming {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(300),
    };

    fn domain(index: usize) -> CanonicalDomain {
        CanonicalDomain::parse_exact(&format!("peer-{index}.example")).expect("a domain")
    }

    #[test]
    fn waits_double_up_to_the_maximum_and_success_forgets() {
        let mut table = BackoffTable::new(8);
        let start = Instant::now();
        let peer = domain(0);
        for (failure, seconds) in [(1u32, 1u64), (2, 2), (3, 4), (4, 8)] {
            assert!(table.record_failure(&peer, start, TIMING));
            assert_eq!(table.failures(&peer), Some(failure));
            assert_eq!(
                table.retry_at(&peer),
                Some(start + Duration::from_secs(seconds))
            );
        }
        for _ in 0..40 {
            table.record_failure(&peer, start, TIMING);
        }
        assert_eq!(table.retry_at(&peer), Some(start + TIMING.max));
        assert_eq!(table.len(), 1);
        table.remove(&peer);
        assert_eq!(table.len(), 0);
        assert_eq!(table.retry_at(&peer), None);
    }

    #[test]
    fn an_entry_whose_wait_passed_long_ago_starts_again() {
        let mut table = BackoffTable::new(8);
        let start = Instant::now();
        let peer = domain(0);
        table.record_failure(&peer, start, TIMING);
        table.record_failure(&peer, start, TIMING);
        assert_eq!(table.failures(&peer), Some(2));
        // Its wait (2 s) passed a full maximum backoff ago.
        let later = start + Duration::from_secs(2) + TIMING.max;
        table.record_failure(&peer, later, TIMING);
        assert_eq!(table.failures(&peer), Some(1));
    }

    #[test]
    fn a_full_table_replaces_the_longest_updated_passed_entry_only() {
        let mut table = BackoffTable::new(3);
        let start = Instant::now();
        for index in 0..3 {
            let at = start + Duration::from_millis(index as u64);
            assert!(table.record_failure(&domain(index), at, TIMING));
        }
        // Every entry is still waiting: a new domain is not recorded.
        let soon = start + Duration::from_millis(500);
        assert!(!table.record_failure(&domain(9), soon, TIMING));
        assert_eq!(table.len(), 3);
        // Once the waits have passed, the entry updated longest ago goes.
        let later = start + Duration::from_secs(10);
        assert!(table.record_failure(&domain(9), later, TIMING));
        assert_eq!(table.len(), 3);
        assert_eq!(table.retry_at(&domain(0)), None);
        assert!(table.retry_at(&domain(1)).is_some());
        assert!(table.retry_at(&domain(2)).is_some());
        assert!(table.retry_at(&domain(9)).is_some());
        // A refreshed entry is no longer the longest updated.
        let much_later = later + Duration::from_secs(10);
        assert!(table.record_failure(&domain(1), much_later, TIMING));
        assert!(table.record_failure(&domain(10), much_later, TIMING));
        assert_eq!(table.retry_at(&domain(2)), None);
        assert!(table.retry_at(&domain(1)).is_some());
    }

    #[test]
    fn indexes_stay_consistent_with_the_entries() {
        let mut table = BackoffTable::new(64);
        let start = Instant::now();
        for round in 0..200usize {
            let now = start + Duration::from_secs(round as u64);
            table.record_failure(&domain(round % 97), now, TIMING);
            if round % 5 == 0 {
                table.remove(&domain((round * 7) % 97));
            }
            assert_eq!(table.by_retry.len(), table.entries.len());
            assert_eq!(
                table.waiting.len() + table.settled.len(),
                table.entries.len()
            );
            assert!(table.entries.len() <= 64);
        }
    }

    /// Thousands of destinations at the table's ceiling: a failure per
    /// destination with the table always full must not scan the table.
    #[test]
    fn thousands_of_destinations_replace_in_logarithmic_time() {
        let capacity = 65_536;
        let mut table = BackoffTable::new(capacity);
        let start = Instant::now();
        for index in 0..capacity {
            assert!(table.record_failure(&domain(index), start, TIMING));
        }
        assert_eq!(table.len(), capacity);
        // All waits have passed (and are within the forgetting horizon):
        // 100,000 more destinations, one a millisecond, each replace the
        // entry updated longest ago. The first 65,536 replace the original
        // entries; by then the new ones' one-second waits have passed too.
        let later = start + Duration::from_secs(60);
        let clock = Instant::now();
        for index in capacity..capacity + 100_000 {
            let at = later + Duration::from_millis((index - capacity) as u64);
            assert!(table.record_failure(&domain(index), at, TIMING));
        }
        let elapsed = clock.elapsed();
        assert_eq!(table.len(), capacity);
        assert!(table.retry_at(&domain(0)).is_none());
        assert!(table.retry_at(&domain(capacity + 99_999)).is_some());
        // A scan per failure would take minutes (6.5e9 entry visits); the
        // indexed table takes well under a few seconds even unoptimised.
        assert!(elapsed < Duration::from_secs(30), "took {elapsed:?}");
    }

    #[test]
    fn no_endpoint_answers_expire_and_the_soonest_makes_room() {
        let mut table = NoEndpointTable::new(2);
        let start = Instant::now();
        let wait = Duration::from_secs(30);
        table.record(&domain(0), ResolveError::NoEndpoints, start, start + wait);
        table.record(
            &domain(1),
            ResolveError::NoEndpoints,
            start + Duration::from_secs(1),
            start + Duration::from_secs(1) + wait,
        );
        assert!(table.get(&domain(0), start).is_some());
        // Full of current entries: the one expiring first goes.
        table.record(
            &domain(2),
            ResolveError::NoEndpoints,
            start + Duration::from_secs(2),
            start + Duration::from_secs(2) + wait,
        );
        assert_eq!(table.len(), 2);
        assert!(table.get(&domain(0), start).is_none());
        assert!(table.get(&domain(1), start).is_some());
        assert!(table.get(&domain(2), start).is_some());
        // An expired answer is not given, and is dropped by the next record.
        let after = start + Duration::from_secs(40);
        assert!(table.get(&domain(1), after).is_none());
        table.record(&domain(3), ResolveError::NoEndpoints, after, after + wait);
        assert_eq!(table.len(), 1);
        assert!(table.get(&domain(3), after).is_some());
    }

    #[test]
    fn thousands_of_no_endpoint_domains_stay_bounded() {
        let capacity = 65_536;
        let mut table = NoEndpointTable::new(capacity);
        let start = Instant::now();
        let wait = Duration::from_secs(30);
        for index in 0..capacity + 50_000 {
            let now = start + Duration::from_micros(index as u64);
            table.record(&domain(index), ResolveError::NoEndpoints, now, now + wait);
        }
        assert_eq!(table.len(), capacity);
        assert_eq!(table.by_until.len(), capacity);
    }
}
