//! The registry's established streams, indexed so that admitting, counting
//! and choosing a stream to evict cost the logarithm of the table, not its
//! size (ADR-0020 gate G7).
//!
//! At the ceiling of 10,000 peers and 32,768 streams, scanning every stream
//! for each registration, each eviction and each count, as the registry once
//! did (with a pass over every stream for every stream considered, when it
//! chose one by whether its pair kept another), is the cost an attacker who
//! opens streams from many domains makes the server pay on every
//! connection. The table keeps:
//!
//! - the streams in key order, so one directional pair's streams (and
//!   whether a pair carries any stream) are a range;
//! - the stream and peer counts the caps are checked against;
//! - for eviction, ordered indexes by when a stream last carried traffic,
//!   one for each combination of direction, reserve and whether the
//!   stream's pair keeps another, and two ordered indexes of peers by their
//!   latest traffic (all their streams, and only those outside the
//!   reserve).
//!
//! Traffic is recorded lock-free by each connection's task in its
//! [`Activity`], so an index entry can only be an under-estimate of the
//! stream's latest traffic. Choosing a victim takes the first index entry
//! and re-reads its true time: if the stream has carried traffic since, the
//! entry is moved to its true place and the next is tried; otherwise
//! nothing in the index can be quieter. Each such move answers at least one
//! stream's traffic since its entry was made, so choosing costs amortised
//! logarithmic time per recorded traffic, and an idle table costs one
//! lookup.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use waddle_xmpp::identity::CanonicalDomain;

use super::peer_stream::StreamDirection;
use super::registry::Activity;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct StreamKey {
    pub(super) direction: StreamDirection,
    pub(super) local: CanonicalDomain,
    pub(super) remote: CanonicalDomain,
    /// The connection carrying the stream: a pair has at most one outbound
    /// stream but may have several inbound ones.
    pub(super) connection: u64,
}

impl StreamKey {
    fn pair_bound(&self, connection: u64) -> StreamKey {
        StreamKey {
            direction: self.direction,
            local: self.local.clone(),
            remote: self.remote.clone(),
            connection,
        }
    }
}

/// What the table needs of a stream's value.
pub(super) trait Tracked {
    /// When the stream carries traffic.
    fn activity(&self) -> &Activity;
    /// Whether the stream's peer uses the reserved share of the caps.
    fn reserved(&self) -> bool;
}

/// Streams a registration would replace or evict, which the counts and the
/// choice of further victims leave out.
#[derive(Debug, Default)]
pub(super) struct Removals {
    /// The pair's existing outbound stream, which the new one replaces.
    pub(super) replaced: Option<StreamKey>,
    /// Streams evicted to stay within the caps.
    pub(super) evicted: BTreeSet<StreamKey>,
}

impl Removals {
    pub(super) fn contains(&self, key: &StreamKey) -> bool {
        self.replaced.as_ref() == Some(key) || self.evicted.contains(key)
    }

    fn iter(&self) -> impl Iterator<Item = &StreamKey> {
        self.replaced.iter().chain(self.evicted.iter())
    }
}

/// The caps' counts among the streams that stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LiveCounts {
    pub(super) streams: usize,
    /// Streams outside the reserve.
    pub(super) general_streams: usize,
    /// Distinct remote domains.
    pub(super) peers: usize,
    /// Distinct remote domains with a stream outside the reserve.
    pub(super) general_peers: usize,
    /// Whether the asked remote domain keeps a stream.
    pub(super) remote_present: bool,
}

#[derive(Debug)]
struct Slot<V> {
    value: V,
    /// The index the stream is in, and the time it is indexed under.
    class: usize,
    stamp: Instant,
}

#[derive(Debug)]
struct PeerState {
    keys: BTreeSet<StreamKey>,
    /// Streams outside the reserve.
    general: usize,
    /// The peer's index entries: latest traffic of all its streams, and of
    /// those outside the reserve.
    stamp_all: Instant,
    stamp_general: Option<Instant>,
}

const CLASSES: usize = 8;

fn class_of(direction: StreamDirection, reserved: bool, shared: bool) -> usize {
    let direction = match direction {
        StreamDirection::Inbound => 0,
        StreamDirection::Outbound => 1,
    };
    usize::from(shared) * 4 + direction * 2 + usize::from(reserved)
}

fn is_evictable(last_traffic: Instant, now: Instant, idle: Duration) -> bool {
    now.saturating_duration_since(last_traffic) >= idle
}

#[derive(Debug)]
pub(super) struct StreamTable<V> {
    streams: BTreeMap<StreamKey, Slot<V>>,
    inbound: usize,
    outbound: usize,
    general_streams: usize,
    peers: HashMap<CanonicalDomain, PeerState>,
    /// Streams by when they last carried traffic, per class.
    quiet: [BTreeSet<(Instant, StreamKey)>; CLASSES],
    /// Peers by the latest traffic of any stream.
    peers_quiet: BTreeSet<(Instant, CanonicalDomain)>,
    /// Peers with a stream outside the reserve, by the latest traffic of
    /// those.
    peers_quiet_general: BTreeSet<(Instant, CanonicalDomain)>,
}

impl<V: Tracked> StreamTable<V> {
    pub(super) fn new() -> Self {
        Self {
            streams: BTreeMap::new(),
            inbound: 0,
            outbound: 0,
            general_streams: 0,
            peers: HashMap::new(),
            quiet: Default::default(),
            peers_quiet: BTreeSet::new(),
            peers_quiet_general: BTreeSet::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.streams.len()
    }

    /// Established streams in `direction`.
    pub(super) fn count(&self, direction: StreamDirection) -> usize {
        match direction {
            StreamDirection::Inbound => self.inbound,
            StreamDirection::Outbound => self.outbound,
        }
    }

    pub(super) fn get(&self, key: &StreamKey) -> Option<&V> {
        self.streams.get(key).map(|slot| &slot.value)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.streams.values().map(|slot| &slot.value)
    }

    /// The streams carrying the same directional pair as `key`, whatever
    /// their connection.
    pub(super) fn pair(&self, key: &StreamKey) -> Vec<(&StreamKey, &V)> {
        self.streams
            .range(key.pair_bound(0)..=key.pair_bound(u64::MAX))
            .map(|(key, slot)| (key, &slot.value))
            .collect()
    }

    /// Whether any stream carries the pair `key` names.
    pub(super) fn carries_pair(&self, key: &StreamKey) -> bool {
        self.streams
            .range(key.pair_bound(0)..=key.pair_bound(u64::MAX))
            .next()
            .is_some()
    }

    /// Add a stream.
    pub(super) fn insert(&mut self, key: StreamKey, value: V) {
        self.remove(&key);
        let stamp = value.activity().last_traffic();
        let reserved = value.reserved();
        let class = class_of(key.direction, reserved, false);
        self.quiet[class].insert((stamp, key.clone()));
        match key.direction {
            StreamDirection::Inbound => self.inbound += 1,
            StreamDirection::Outbound => self.outbound += 1,
        }
        if !reserved {
            self.general_streams += 1;
        }
        self.streams.insert(
            key.clone(),
            Slot {
                value,
                class,
                stamp,
            },
        );
        let peer = self
            .peers
            .entry(key.remote.clone())
            .or_insert_with(|| PeerState {
                keys: BTreeSet::new(),
                general: 0,
                stamp_all: stamp,
                stamp_general: None,
            });
        peer.keys.insert(key.clone());
        if !reserved {
            peer.general += 1;
        }
        self.index_peer(&key.remote);
        let pair: Vec<StreamKey> = self
            .streams
            .range(key.pair_bound(0)..=key.pair_bound(u64::MAX))
            .map(|(key, _)| key.clone())
            .collect();
        if pair.len() >= 2 {
            for sharing in &pair {
                self.set_shared(sharing, true);
            }
        }
    }

    /// Remove a stream.
    pub(super) fn remove(&mut self, key: &StreamKey) -> Option<V> {
        let slot = self.streams.remove(key)?;
        self.quiet[slot.class].remove(&(slot.stamp, key.clone()));
        match key.direction {
            StreamDirection::Inbound => self.inbound = self.inbound.saturating_sub(1),
            StreamDirection::Outbound => self.outbound = self.outbound.saturating_sub(1),
        }
        let reserved = slot.value.reserved();
        if !reserved {
            self.general_streams = self.general_streams.saturating_sub(1);
        }
        if let Some(peer) = self.peers.get_mut(&key.remote) {
            peer.keys.remove(key);
            if !reserved {
                peer.general = peer.general.saturating_sub(1);
            }
            if peer.keys.is_empty() {
                let (all, general) = (peer.stamp_all, peer.stamp_general);
                self.peers.remove(&key.remote);
                self.peers_quiet.remove(&(all, key.remote.clone()));
                if let Some(general) = general {
                    self.peers_quiet_general
                        .remove(&(general, key.remote.clone()));
                }
            } else {
                self.index_peer(&key.remote);
            }
        }
        let rest: Vec<StreamKey> = self
            .streams
            .range(key.pair_bound(0)..=key.pair_bound(u64::MAX))
            .map(|(key, _)| key.clone())
            .collect();
        if let [only] = rest.as_slice() {
            self.set_shared(only, false);
        }
        Some(slot.value)
    }

    /// Move a stream to the class of streams whose pair keeps another
    /// stream, or back.
    fn set_shared(&mut self, key: &StreamKey, shared: bool) {
        let Some(slot) = self.streams.get_mut(key) else {
            return;
        };
        let class = class_of(key.direction, slot.value.reserved(), shared);
        if class == slot.class {
            return;
        }
        self.quiet[slot.class].remove(&(slot.stamp, key.clone()));
        slot.class = class;
        self.quiet[class].insert((slot.stamp, key.clone()));
    }

    /// Recompute the peer's index entries from its streams' traffic.
    fn index_peer(&mut self, remote: &CanonicalDomain) {
        let Some(peer) = self.peers.get(remote) else {
            return;
        };
        let (old_all, old_general) = (peer.stamp_all, peer.stamp_general);
        let mut all: Option<Instant> = None;
        let mut general: Option<Instant> = None;
        for key in &peer.keys {
            if let Some(slot) = self.streams.get(key) {
                let traffic = slot.value.activity().last_traffic();
                all = Some(all.map_or(traffic, |latest| latest.max(traffic)));
                if !slot.value.reserved() {
                    general = Some(general.map_or(traffic, |latest| latest.max(traffic)));
                }
            }
        }
        let Some(all) = all else {
            return;
        };
        self.peers_quiet.remove(&(old_all, remote.clone()));
        if let Some(old) = old_general {
            self.peers_quiet_general.remove(&(old, remote.clone()));
        }
        self.peers_quiet.insert((all, remote.clone()));
        if let Some(general) = general {
            self.peers_quiet_general.insert((general, remote.clone()));
        }
        if let Some(peer) = self.peers.get_mut(remote) {
            peer.stamp_all = all;
            peer.stamp_general = general;
        }
    }

    /// The counts among the streams `removals` leaves, and whether `remote`
    /// keeps one.
    pub(super) fn live(&self, remote: &CanonicalDomain, removals: &Removals) -> LiveCounts {
        let mut removed: HashMap<&CanonicalDomain, (usize, usize)> = HashMap::new();
        let mut streams = self.streams.len();
        let mut general_streams = self.general_streams;
        for key in removals.iter() {
            let Some(slot) = self.streams.get(key) else {
                continue;
            };
            streams -= 1;
            let entry = removed.entry(&key.remote).or_default();
            entry.0 += 1;
            if !slot.value.reserved() {
                general_streams -= 1;
                entry.1 += 1;
            }
        }
        let mut peers = self.peers.len();
        let mut general_peers = self.peers_quiet_general.len();
        let mut remote_present = self.peers.contains_key(remote);
        for (domain, (all, general)) in removed {
            let Some(peer) = self.peers.get(domain) else {
                continue;
            };
            if peer.keys.len() == all {
                peers -= 1;
                if domain == remote {
                    remote_present = false;
                }
            }
            if peer.general > 0 && peer.general == general {
                general_peers -= 1;
            }
        }
        LiveCounts {
            streams,
            general_streams,
            peers,
            general_peers,
            remote_present,
        }
    }

    /// The stream in `class` that last carried traffic longest ago, not in
    /// `removals`, with the time of that traffic.
    fn first_in_class(
        &mut self,
        class: usize,
        removals: &Removals,
    ) -> Option<(StreamKey, Instant)> {
        loop {
            let mut stale = None;
            let mut found = None;
            for (stamp, key) in &self.quiet[class] {
                if removals.contains(key) {
                    continue;
                }
                let Some(slot) = self.streams.get(key) else {
                    continue;
                };
                let traffic = slot.value.activity().last_traffic();
                if traffic > *stamp {
                    stale = Some((*stamp, key.clone(), traffic));
                } else {
                    found = Some((key.clone(), *stamp));
                }
                break;
            }
            if let Some((stamp, key, traffic)) = stale {
                self.quiet[class].remove(&(stamp, key.clone()));
                self.quiet[class].insert((traffic, key.clone()));
                if let Some(slot) = self.streams.get_mut(&key) {
                    slot.stamp = traffic;
                }
                continue;
            }
            return found;
        }
    }

    /// The stream without traffic the longest, if it has had none for
    /// `idle`; in `direction` and with the reserve flag `reserved` when
    /// given. A stream whose pair keeps another stream goes before the only
    /// stream of a pair.
    pub(super) fn quietest_stream(
        &mut self,
        direction: Option<StreamDirection>,
        reserved: Option<bool>,
        removals: &Removals,
        now: Instant,
        idle: Duration,
    ) -> Option<StreamKey> {
        let directions: &[StreamDirection] = match direction {
            Some(StreamDirection::Inbound) => &[StreamDirection::Inbound],
            Some(StreamDirection::Outbound) => &[StreamDirection::Outbound],
            None => &[StreamDirection::Inbound, StreamDirection::Outbound],
        };
        let reserves: &[bool] = match reserved {
            Some(true) => &[true],
            Some(false) => &[false],
            None => &[false, true],
        };
        for shared in [true, false] {
            let mut best: Option<(StreamKey, Instant)> = None;
            for direction in directions {
                for reserved in reserves {
                    let class = class_of(*direction, *reserved, shared);
                    if let Some((key, traffic)) = self.first_in_class(class, removals) {
                        if best.as_ref().is_none_or(|(_, latest)| traffic < *latest) {
                            best = Some((key, traffic));
                        }
                    }
                }
            }
            if let Some((key, traffic)) = best {
                if is_evictable(traffic, now, idle) {
                    return Some(key);
                }
            }
        }
        None
    }

    /// Every stream, other than those in `removals`, of the peer whose
    /// latest traffic is the oldest, if all its streams have had none for
    /// `idle`; counting only streams outside the reserve when `general`.
    pub(super) fn quietest_peer(
        &mut self,
        general: bool,
        removals: &Removals,
        now: Instant,
        idle: Duration,
    ) -> Vec<StreamKey> {
        let Some(peer) = self.first_peer(general, removals) else {
            return Vec::new();
        };
        if !is_evictable(peer.1, now, idle) {
            return Vec::new();
        }
        self.peers
            .get(&peer.0)
            .map(|state| {
                state
                    .keys
                    .iter()
                    .filter(|key| !removals.contains(key))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn first_peer(
        &mut self,
        general: bool,
        removals: &Removals,
    ) -> Option<(CanonicalDomain, Instant)> {
        loop {
            let index = if general {
                &self.peers_quiet_general
            } else {
                &self.peers_quiet
            };
            let mut stale = None;
            let mut found = None;
            for (stamp, domain) in index {
                let Some(state) = self.peers.get(domain) else {
                    continue;
                };
                let latest = state
                    .keys
                    .iter()
                    .filter(|key| !removals.contains(key))
                    .filter_map(|key| self.streams.get(key))
                    .filter(|slot| !general || !slot.value.reserved())
                    .map(|slot| slot.value.activity().last_traffic())
                    .max();
                let Some(latest) = latest else {
                    continue;
                };
                if latest > *stamp {
                    stale = Some(domain.clone());
                } else {
                    found = Some((domain.clone(), latest));
                }
                break;
            }
            if let Some(domain) = stale {
                self.index_peer(&domain);
                continue;
            }
            return found;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    struct Probe {
        activity: Arc<Activity>,
        reserved: bool,
    }

    impl Tracked for Probe {
        fn activity(&self) -> &Activity {
            &self.activity
        }

        fn reserved(&self) -> bool {
            self.reserved
        }
    }

    fn domain(text: &str) -> CanonicalDomain {
        CanonicalDomain::parse_exact(text).expect("a domain")
    }

    fn peer(index: usize) -> CanonicalDomain {
        domain(&format!("peer-{index}.example"))
    }

    fn key(direction: StreamDirection, remote: &CanonicalDomain, connection: u64) -> StreamKey {
        StreamKey {
            direction,
            local: domain("home.example"),
            remote: remote.clone(),
            connection,
        }
    }

    fn probe(reserved: bool) -> Probe {
        Probe {
            activity: Activity::new(),
            reserved,
        }
    }

    const IDLE: Duration = Duration::from_millis(20);

    #[test]
    fn counts_pairs_and_peers_follow_inserts_and_removes() {
        let mut table = StreamTable::new();
        let a = peer(1);
        let b = peer(2);
        table.insert(key(StreamDirection::Inbound, &a, 1), probe(false));
        table.insert(key(StreamDirection::Inbound, &a, 2), probe(false));
        table.insert(key(StreamDirection::Outbound, &a, 3), probe(true));
        table.insert(key(StreamDirection::Inbound, &b, 4), probe(true));
        assert_eq!(table.len(), 4);
        assert_eq!(table.count(StreamDirection::Inbound), 3);
        assert_eq!(table.count(StreamDirection::Outbound), 1);
        let probe_key = key(StreamDirection::Inbound, &a, 0);
        assert_eq!(table.pair(&probe_key).len(), 2);
        assert!(table.carries_pair(&key(StreamDirection::Outbound, &a, 0)));
        assert!(!table.carries_pair(&key(StreamDirection::Outbound, &b, 0)));
        let live = table.live(&a, &Removals::default());
        assert_eq!(
            live,
            LiveCounts {
                streams: 4,
                general_streams: 2,
                peers: 2,
                general_peers: 1,
                remote_present: true,
            }
        );
        // Removing all of a peer's streams from the count.
        let mut removals = Removals::default();
        removals
            .evicted
            .insert(key(StreamDirection::Inbound, &a, 1));
        removals
            .evicted
            .insert(key(StreamDirection::Inbound, &a, 2));
        removals.replaced = Some(key(StreamDirection::Outbound, &a, 3));
        let live = table.live(&a, &removals);
        assert_eq!(live.streams, 1);
        assert_eq!(live.peers, 1);
        assert_eq!(live.general_peers, 0);
        assert!(!live.remote_present);
        table.remove(&key(StreamDirection::Inbound, &a, 1));
        table.remove(&key(StreamDirection::Inbound, &a, 2));
        table.remove(&key(StreamDirection::Outbound, &a, 3));
        assert_eq!(table.live(&a, &Removals::default()).peers, 1);
        assert!(table
            .remove(&key(StreamDirection::Inbound, &a, 1))
            .is_none());
    }

    #[test]
    fn the_quietest_evictable_stream_goes_and_traffic_protects_a_stream() {
        let mut table = StreamTable::new();
        let none = Removals::default();
        for index in 0..5 {
            table.insert(
                key(StreamDirection::Inbound, &peer(index), index as u64),
                probe(false),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // Nothing has been quiet for the idle time yet.
        let now = Instant::now();
        assert!(table
            .quietest_stream(None, None, &none, now, Duration::from_secs(60))
            .is_none());
        std::thread::sleep(IDLE);
        // The first stream is the quietest, until it carries traffic.
        let victim = table.quietest_stream(None, None, &none, Instant::now(), IDLE);
        assert_eq!(victim, Some(key(StreamDirection::Inbound, &peer(0), 0)));
        table
            .get(&key(StreamDirection::Inbound, &peer(0), 0))
            .expect("stream")
            .activity
            .traffic();
        let victim = table.quietest_stream(None, None, &none, Instant::now(), IDLE);
        assert_eq!(victim, Some(key(StreamDirection::Inbound, &peer(1), 1)));
        // Streams that are being removed are never chosen again.
        let mut removals = Removals::default();
        removals
            .evicted
            .insert(key(StreamDirection::Inbound, &peer(1), 1));
        let victim = table.quietest_stream(None, None, &removals, Instant::now(), IDLE);
        assert_eq!(victim, Some(key(StreamDirection::Inbound, &peer(2), 2)));
    }

    #[test]
    fn a_stream_whose_pair_keeps_another_goes_before_a_pair_s_only_stream() {
        let mut table = StreamTable::new();
        let none = Removals::default();
        let a = peer(1);
        let b = peer(2);
        // The only stream of b's pair is the quietest of all.
        table.insert(key(StreamDirection::Inbound, &b, 1), probe(false));
        std::thread::sleep(Duration::from_millis(2));
        table.insert(key(StreamDirection::Inbound, &a, 2), probe(false));
        table.insert(key(StreamDirection::Inbound, &a, 3), probe(false));
        std::thread::sleep(IDLE);
        let victim = table.quietest_stream(None, None, &none, Instant::now(), IDLE);
        assert_eq!(victim, Some(key(StreamDirection::Inbound, &a, 2)));
        // Once the pair keeps one stream again, b's is the quietest.
        table.remove(&key(StreamDirection::Inbound, &a, 3));
        let victim = table.quietest_stream(None, None, &none, Instant::now(), IDLE);
        assert_eq!(victim, Some(key(StreamDirection::Inbound, &b, 1)));
    }

    #[test]
    fn direction_and_reserve_filter_the_victims() {
        let mut table = StreamTable::new();
        let none = Removals::default();
        let a = peer(1);
        table.insert(key(StreamDirection::Inbound, &a, 1), probe(true));
        std::thread::sleep(Duration::from_millis(2));
        table.insert(key(StreamDirection::Outbound, &a, 2), probe(false));
        std::thread::sleep(IDLE);
        let now = Instant::now();
        let inbound = Some(StreamDirection::Inbound);
        assert!(table
            .quietest_stream(inbound, Some(false), &none, now, IDLE)
            .is_none());
        assert_eq!(
            table.quietest_stream(inbound, Some(true), &none, now, IDLE),
            Some(key(StreamDirection::Inbound, &a, 1))
        );
        assert_eq!(
            table.quietest_stream(None, Some(false), &none, now, IDLE),
            Some(key(StreamDirection::Outbound, &a, 2))
        );
    }

    #[test]
    fn the_peer_with_the_oldest_latest_traffic_goes_with_all_its_streams() {
        let mut table = StreamTable::new();
        let none = Removals::default();
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        table.insert(key(StreamDirection::Inbound, &a, 1), probe(false));
        table.insert(key(StreamDirection::Inbound, &a, 2), probe(false));
        std::thread::sleep(Duration::from_millis(2));
        table.insert(key(StreamDirection::Inbound, &b, 3), probe(false));
        std::thread::sleep(Duration::from_millis(2));
        table.insert(key(StreamDirection::Inbound, &c, 4), probe(true));
        std::thread::sleep(IDLE);
        // One of a's streams carries traffic, so a is as busy as its latest.
        table
            .get(&key(StreamDirection::Inbound, &a, 2))
            .expect("stream")
            .activity
            .traffic();
        std::thread::sleep(2 * IDLE);
        table
            .get(&key(StreamDirection::Inbound, &b, 3))
            .expect("stream")
            .activity
            .traffic();
        let now = Instant::now();
        let victims = table.quietest_peer(false, &none, now, IDLE);
        // c, last in traffic order of the quiet ones, has the oldest latest
        // traffic; the reserve is not counted when only the general peers
        // may go.
        assert_eq!(victims, vec![key(StreamDirection::Inbound, &c, 4)]);
        let victims = table.quietest_peer(true, &none, now, IDLE);
        assert_eq!(
            victims,
            vec![
                key(StreamDirection::Inbound, &a, 1),
                key(StreamDirection::Inbound, &a, 2)
            ]
        );
        // A peer with recent traffic is not evictable.
        let victims = table.quietest_peer(true, &none, now, Duration::from_secs(60));
        assert!(victims.is_empty());
    }

    /// Ten thousand peers with three streams each: choosing victims,
    /// counting and replacing must not scan the table.
    #[test]
    fn ten_thousand_peers_evict_in_logarithmic_time() {
        let peers = 10_000usize;
        let mut table = StreamTable::new();
        let domains: Vec<CanonicalDomain> = (0..peers).map(peer).collect();
        let none = Removals::default();
        let clock = Instant::now();
        let mut connection = 0u64;
        for domain in &domains {
            for _ in 0..3 {
                connection += 1;
                table.insert(
                    key(StreamDirection::Inbound, domain, connection),
                    probe(false),
                );
            }
        }
        assert_eq!(table.len(), peers * 3);
        assert_eq!(table.live(&domains[0], &none).peers, peers);
        // Every stream has been quiet long enough: evict one stream at a
        // time (the way a full registry makes room), then whole peers.
        std::thread::sleep(IDLE);
        let mut evicted = 0usize;
        for _ in 0..peers {
            let now = Instant::now();
            let victim = table
                .quietest_stream(None, None, &none, now, IDLE)
                .expect("an evictable stream");
            table.remove(&victim);
            evicted += 1;
        }
        assert_eq!(table.len(), peers * 3 - evicted);
        let mut gone = 0usize;
        while gone < 2_000 {
            let victims = table.quietest_peer(false, &none, Instant::now(), IDLE);
            assert!(!victims.is_empty());
            for victim in victims {
                table.remove(&victim);
            }
            gone += 1;
        }
        // Busy streams are refreshed lazily: all of them carry traffic, so
        // nothing is evictable, and finding that out costs one pass of
        // refreshes, not a pass per attempt.
        let keys: Vec<StreamKey> = table.streams.keys().cloned().collect();
        for key in &keys {
            table.get(key).expect("stream").activity.traffic();
        }
        for _ in 0..100 {
            assert!(table
                .quietest_stream(None, None, &none, Instant::now(), Duration::from_secs(60))
                .is_none());
        }
        let elapsed = clock.elapsed();
        // Scanning the 30,000 streams for each of the 12,000 evictions
        // alone is 3.6e8 visits, and the former pass over every stream per
        // stream considered was quadratic; the indexed table takes seconds
        // at worst, even unoptimised.
        assert!(elapsed < Duration::from_secs(60), "took {elapsed:?}");
        // The indexes still agree with the streams.
        let indexed: usize = table.quiet.iter().map(BTreeSet::len).sum();
        assert_eq!(indexed, table.len());
        assert_eq!(
            table
                .peers
                .values()
                .map(|peer| peer.keys.len())
                .sum::<usize>(),
            table.len()
        );
        assert_eq!(table.peers_quiet.len(), table.peers.len());
    }
}
