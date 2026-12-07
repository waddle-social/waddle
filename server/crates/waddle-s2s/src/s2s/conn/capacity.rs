//! Global socket, handshake and rate limits (ADR-0020 gate G7).
//!
//! Every admitted socket and handshake holds a slot whose drop releases it,
//! so a connection task that ends in any way, including cancellation,
//! returns its capacity. The lock is never held across an await.
//!
//! A socket's place in the socket counts is a [`SocketCount`], which the
//! registry also holds for an established stream: evicting an idle stream
//! to make room for a new socket hands the evicted socket's place to the
//! new one at once, under the lock, while the evicted connection sends
//! `resource-constraint` and closes within the write deadline.
//!
//! Dialback verification connections have a budget of their own, a cap on
//! those in progress and a rate of new ones, and are outside every socket
//! and handshake count of ordinary connections, so verifications that
//! remote parties cause can never take capacity from ordinary streams.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use waddle_xmpp::telemetry::attributes::S2sResource;

use super::peer_stream::StreamDirection;
use crate::s2s::config::{RateLimit, ResourceLimits};

/// How long a source address with no unauthenticated socket stays in the
/// table after its last connection.
const ADDRESS_EXPIRY: Duration = Duration::from_secs(60);

/// The bits of an IPv6 address that name its /64 prefix.
const IPV6_PREFIX_64: u128 = !((1u128 << 64) - 1);

/// A token bucket. Tokens may go negative when more is consumed than was
/// available, which delays the next use instead of refusing it.
#[derive(Debug, Clone)]
pub(super) struct TokenBucket {
    per_second: f64,
    burst: f64,
    tokens: f64,
    updated: Instant,
}

impl TokenBucket {
    pub(super) fn new(limit: RateLimit, now: Instant) -> Self {
        Self {
            per_second: f64::from(limit.per_second),
            burst: f64::from(limit.burst),
            tokens: f64::from(limit.burst),
            updated: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.per_second).min(self.burst);
        self.updated = now;
    }

    /// Whether a token is available, without taking it.
    fn has_token(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= 1.0
    }

    /// Take one token if one is available.
    pub(super) fn try_take(&mut self, now: Instant) -> bool {
        if self.has_token(now) {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Consume `amount` tokens, going negative if needed.
    pub(super) fn consume(&mut self, amount: usize, now: Instant) {
        self.refill(now);
        self.tokens -= f64::from(u32::try_from(amount).unwrap_or(u32::MAX));
    }

    /// How long from `now` until the balance is no longer negative.
    pub(super) fn delay(&self, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        let tokens = (self.tokens + elapsed * self.per_second).min(self.burst);
        if tokens >= 0.0 || self.per_second <= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-tokens / self.per_second)
    }
}

/// The key a source address is counted under: an IPv4 address as itself
/// (also when written as an IPv4-mapped IPv6 address), and an IPv6 address
/// by its /64 prefix, the smallest block a site is usually given, so a
/// source cannot multiply its per-address allowance by rotating through
/// the addresses of its own prefix.
fn address_key(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & IPV6_PREFIX_64)),
        },
    }
}

#[derive(Debug)]
struct AddressState {
    bucket: TokenBucket,
    unauthenticated: usize,
    last_seen: Instant,
}

/// The tracked source addresses, bounded by the caller, with an index of
/// those that hold no unauthenticated socket by when they were last seen:
/// the ones that expire. Expiring and counting cost the logarithm of the
/// table, however many addresses scan the port, where a pass over the table
/// per new address would cost each of them its size.
#[derive(Debug, Default)]
struct AddressTable {
    entries: HashMap<IpAddr, AddressState>,
    /// Addresses with no unauthenticated socket, by last connection.
    idle: BTreeSet<(Instant, IpAddr)>,
}

impl AddressTable {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get_mut(&mut self, key: &IpAddr) -> Option<&mut AddressState> {
        self.entries.get_mut(key)
    }

    /// Forget the addresses with no unauthenticated socket whose last
    /// connection was [`ADDRESS_EXPIRY`] ago or longer.
    fn expire(&mut self, now: Instant) {
        while let Some((last_seen, _)) = self.idle.first() {
            if now.saturating_duration_since(*last_seen) < ADDRESS_EXPIRY {
                break;
            }
            if let Some((_, key)) = self.idle.pop_first() {
                self.entries.remove(&key);
            }
        }
    }

    /// Count one more unauthenticated socket from `key`, a new address
    /// starting with a full bucket from `limit`.
    fn admit(&mut self, key: IpAddr, limit: RateLimit, now: Instant) -> &mut AddressState {
        let entry = self.entries.entry(key).or_insert_with(|| AddressState {
            bucket: TokenBucket::new(limit, now),
            unauthenticated: 0,
            last_seen: now,
        });
        if entry.unauthenticated == 0 {
            self.idle.remove(&(entry.last_seen, key));
        }
        entry.last_seen = now;
        entry.unauthenticated += 1;
        entry
    }

    /// One unauthenticated socket from `key` authenticated or closed.
    fn release(&mut self, key: &IpAddr) {
        let Some(entry) = self.entries.get_mut(key) else {
            return;
        };
        if entry.unauthenticated == 0 {
            return;
        }
        entry.unauthenticated -= 1;
        if entry.unauthenticated == 0 {
            self.idle.insert((entry.last_seen, *key));
        }
    }
}

#[derive(Debug)]
struct State {
    sockets: usize,
    inbound: usize,
    outbound: usize,
    unauthenticated: usize,
    inbound_handshakes: usize,
    outbound_handshakes: usize,
    verifications: usize,
    verification_rate: TokenBucket,
    accept: TokenBucket,
    input: TokenBucket,
    addresses: AddressTable,
}

/// The process-wide S2S socket, handshake and rate limits.
#[derive(Debug)]
pub(super) struct Capacity {
    limits: ResourceLimits,
    state: Mutex<State>,
}

impl Capacity {
    pub(super) fn new(limits: ResourceLimits) -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            limits,
            state: Mutex::new(State {
                sockets: 0,
                inbound: 0,
                outbound: 0,
                unauthenticated: 0,
                inbound_handshakes: 0,
                outbound_handshakes: 0,
                verifications: 0,
                verification_rate: TokenBucket::new(limits.verification_rate, now),
                accept: TokenBucket::new(limits.accept_rate, now),
                input: TokenBucket::new(limits.input_rate_global, now),
                addresses: AddressTable::default(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing fails while the lock is held. A poisoned lock means the
        // counters may no longer match the sockets they count, and a limit
        // that miscounts would refuse or admit without bound: the process
        // stops instead.
        self.state
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
    }

    /// Admit a new inbound socket from `address`, or name the limit that
    /// refuses it. A refused socket is closed without any XML.
    ///
    /// Every other limit is checked before the socket caps, and nothing is
    /// spent until all of them admit the socket: the global unauthenticated
    /// cap, the address table, the per-address unauthenticated cap and
    /// rate, and the global accept rate. [`S2sResource::Sockets`] therefore
    /// refuses only a socket every other limit admits, so a caller that
    /// evicts a stream for it ([`Capacity::admit_inbound_replacing`]) never
    /// evicts one for a socket that is refused anyway. A source over its
    /// own limits cannot drain the global accept allowance every other
    /// source shares.
    pub(super) fn admit_inbound(
        self: &Arc<Self>,
        address: IpAddr,
    ) -> Result<InboundSlot, S2sResource> {
        self.admit_inbound_with(address, None)
    }

    /// Admit a new inbound socket from `address` in place of `evicted`, the
    /// socket of an inbound stream evicted to make room for it. The evicted
    /// socket's place passes to the new one under the lock, so no other
    /// connection can take it in between. The evicted socket stops being
    /// counted whether or not the new one is admitted.
    pub(super) fn admit_inbound_replacing(
        self: &Arc<Self>,
        address: IpAddr,
        evicted: &SocketCount,
    ) -> Result<InboundSlot, S2sResource> {
        self.admit_inbound_with(address, Some(evicted))
    }

    fn admit_inbound_with(
        self: &Arc<Self>,
        address: IpAddr,
        evicted: Option<&SocketCount>,
    ) -> Result<InboundSlot, S2sResource> {
        let now = Instant::now();
        let limits = self.limits;
        let key = address_key(address);
        let mut state = self.state();
        if let Some(evicted) = evicted {
            evicted.release_locked(&mut state);
        }
        if state.unauthenticated >= limits.max_unauthenticated {
            return Err(S2sResource::Unauthenticated);
        }
        match state.addresses.get_mut(&key) {
            Some(entry) => {
                if entry.unauthenticated >= limits.max_unauthenticated_per_address {
                    return Err(S2sResource::SourceAddress);
                }
                if !entry.bucket.has_token(now) {
                    return Err(S2sResource::AcceptRate);
                }
            }
            None => {
                state.addresses.expire(now);
                if state.addresses.len() >= limits.max_tracked_addresses {
                    return Err(S2sResource::SourceAddress);
                }
                // A new address has no socket and a full bucket, which the
                // loader keeps at one token or more.
            }
        }
        if !state.accept.has_token(now) {
            return Err(S2sResource::AcceptRate);
        }
        if state.sockets >= limits.max_sockets || state.inbound >= limits.max_inbound_sockets {
            return Err(S2sResource::Sockets);
        }
        // Every limit admits the socket; spend and count, under the same
        // lock and at the same instant as the checks above.
        state.accept.try_take(now);
        let entry = state
            .addresses
            .admit(key, limits.accept_rate_per_address, now);
        entry.bucket.try_take(now);
        state.sockets += 1;
        state.inbound += 1;
        state.unauthenticated += 1;
        Ok(InboundSlot {
            socket: SocketCount::new(Arc::clone(self), StreamDirection::Inbound),
            address: key,
            authenticated: false,
        })
    }

    /// Admit a new outbound socket.
    pub(super) fn admit_outbound(self: &Arc<Self>) -> Result<OutboundSlot, S2sResource> {
        self.admit_outbound_with(None)
    }

    /// Admit a new outbound socket in place of `evicted`, as
    /// [`Capacity::admit_inbound_replacing`] does for inbound ones.
    pub(super) fn admit_outbound_replacing(
        self: &Arc<Self>,
        evicted: &SocketCount,
    ) -> Result<OutboundSlot, S2sResource> {
        self.admit_outbound_with(Some(evicted))
    }

    fn admit_outbound_with(
        self: &Arc<Self>,
        evicted: Option<&SocketCount>,
    ) -> Result<OutboundSlot, S2sResource> {
        let mut state = self.state();
        if let Some(evicted) = evicted {
            evicted.release_locked(&mut state);
        }
        if state.sockets >= self.limits.max_sockets
            || state.outbound >= self.limits.max_outbound_sockets
        {
            return Err(S2sResource::Sockets);
        }
        state.sockets += 1;
        state.outbound += 1;
        Ok(OutboundSlot {
            socket: SocketCount::new(Arc::clone(self), StreamDirection::Outbound),
        })
    }

    /// Start a TLS handshake in `direction` if fewer than that direction's
    /// limit are in progress.
    pub(super) fn handshake(
        self: &Arc<Self>,
        direction: StreamDirection,
    ) -> Result<HandshakeSlot, S2sResource> {
        let mut state = self.state();
        let (count, limit) = match direction {
            StreamDirection::Inbound => (
                &mut state.inbound_handshakes,
                self.limits.max_inbound_handshakes,
            ),
            StreamDirection::Outbound => (
                &mut state.outbound_handshakes,
                self.limits.max_outbound_handshakes,
            ),
        };
        if *count >= limit {
            return Err(S2sResource::Handshakes);
        }
        *count += 1;
        Ok(HandshakeSlot {
            capacity: Arc::clone(self),
            direction,
        })
    }

    /// Start a dialback verification connection if fewer than the cap are
    /// in progress and the verification rate has a token. The cap is
    /// checked first, so a refusal for it spends no token. The slot covers
    /// the whole verification, from the DNS lookup of the Authoritative
    /// Server to the close, including its socket and TLS handshake.
    pub(super) fn admit_verification(self: &Arc<Self>) -> Result<VerificationSlot, S2sResource> {
        let mut state = self.state();
        if state.verifications >= self.limits.max_verifications {
            return Err(S2sResource::Verifications);
        }
        if !state.verification_rate.try_take(Instant::now()) {
            return Err(S2sResource::VerificationRate);
        }
        state.verifications += 1;
        Ok(VerificationSlot {
            capacity: Arc::clone(self),
        })
    }

    /// Account `bytes` read from any S2S socket against the global input
    /// rate.
    pub(super) fn consume_input(&self, bytes: usize) {
        self.state().input.consume(bytes, Instant::now());
    }

    /// How long from `now` every S2S socket waits before its next read,
    /// because the global input rate is exhausted.
    pub(super) fn input_delay(&self, now: Instant) -> Duration {
        self.state().input.delay(now)
    }

    /// Open sockets, for tests and logs.
    pub(super) fn open_sockets(&self) -> usize {
        self.state().sockets
    }
}

impl State {
    fn release_socket(&mut self, direction: StreamDirection) {
        self.sockets = self.sockets.saturating_sub(1);
        let count = match direction {
            StreamDirection::Inbound => &mut self.inbound,
            StreamDirection::Outbound => &mut self.outbound,
        };
        *count = count.saturating_sub(1);
    }
}

/// One admitted socket's place in the socket counts. It is released
/// exactly once: when its slot drops, or earlier when its established
/// stream is evicted and a new socket takes its place.
#[derive(Debug)]
pub(super) struct SocketCount {
    capacity: Arc<Capacity>,
    direction: StreamDirection,
    released: AtomicBool,
}

impl SocketCount {
    fn new(capacity: Arc<Capacity>, direction: StreamDirection) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            direction,
            released: AtomicBool::new(false),
        })
    }

    /// Stop counting this socket. Later calls do nothing.
    pub(super) fn release(&self) {
        self.release_locked(&mut self.capacity.state());
    }

    /// [`SocketCount::release`] under a lock the caller holds.
    fn release_locked(&self, state: &mut State) {
        if !self.released.swap(true, Ordering::AcqRel) {
            state.release_socket(self.direction);
        }
    }
}

/// An admitted inbound socket.
#[derive(Debug)]
pub(super) struct InboundSlot {
    socket: Arc<SocketCount>,
    /// The source address key the socket counts under.
    address: IpAddr,
    authenticated: bool,
}

impl InboundSlot {
    /// The socket's place in the socket counts.
    pub(super) fn socket(&self) -> Arc<SocketCount> {
        Arc::clone(&self.socket)
    }

    /// The socket's stream authenticated: it no longer counts against the
    /// unauthenticated limits.
    pub(super) fn authenticated(&mut self) {
        if self.authenticated {
            return;
        }
        self.authenticated = true;
        let mut state = self.socket.capacity.state();
        state.unauthenticated = state.unauthenticated.saturating_sub(1);
        state.addresses.release(&self.address);
    }
}

impl Drop for InboundSlot {
    fn drop(&mut self) {
        self.authenticated();
        self.socket.release();
    }
}

/// An admitted outbound socket.
#[derive(Debug)]
pub(super) struct OutboundSlot {
    socket: Arc<SocketCount>,
}

impl OutboundSlot {
    /// The socket's place in the socket counts.
    pub(super) fn socket(&self) -> Arc<SocketCount> {
        Arc::clone(&self.socket)
    }
}

impl Drop for OutboundSlot {
    fn drop(&mut self) {
        self.socket.release();
    }
}

/// A dialback verification connection in progress.
#[derive(Debug)]
pub(super) struct VerificationSlot {
    capacity: Arc<Capacity>,
}

impl Drop for VerificationSlot {
    fn drop(&mut self) {
        let mut state = self.capacity.state();
        state.verifications = state.verifications.saturating_sub(1);
    }
}

/// A TLS handshake in progress.
#[derive(Debug)]
pub(super) struct HandshakeSlot {
    capacity: Arc<Capacity>,
    direction: StreamDirection,
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut state = self.capacity.state();
        let count = match self.direction {
            StreamDirection::Inbound => &mut state.inbound_handshakes,
            StreamDirection::Outbound => &mut state.outbound_handshakes,
        };
        *count = count.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn address(index: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + index))
    }

    const LIMIT: RateLimit = RateLimit {
        per_second: 2,
        burst: 4,
    };

    #[test]
    fn an_address_with_a_socket_stays_and_an_idle_one_expires() {
        let mut table = AddressTable::default();
        let start = Instant::now();
        table.admit(address(1), LIMIT, start);
        table.admit(address(2), LIMIT, start);
        table.release(&address(2));
        // Neither has been quiet for the expiry yet.
        table.expire(start + ADDRESS_EXPIRY - Duration::from_millis(1));
        assert_eq!(table.len(), 2);
        // Address 1 still holds a socket, so only address 2 goes.
        table.expire(start + ADDRESS_EXPIRY);
        assert_eq!(table.len(), 1);
        assert!(table.get_mut(&address(1)).is_some());
        // Once its socket is released it expires from its last connection.
        table.release(&address(1));
        table.expire(start + ADDRESS_EXPIRY + Duration::from_secs(1));
        assert_eq!(table.len(), 0);
        assert!(table.idle.is_empty());
    }

    #[test]
    fn a_new_connection_keeps_an_address_from_expiring() {
        let mut table = AddressTable::default();
        let start = Instant::now();
        table.admit(address(1), LIMIT, start);
        table.release(&address(1));
        let again = start + ADDRESS_EXPIRY - Duration::from_secs(1);
        table.admit(address(1), LIMIT, again);
        assert!(table.idle.is_empty());
        table.release(&address(1));
        table.expire(start + ADDRESS_EXPIRY);
        assert_eq!(table.len(), 1);
        table.expire(again + ADDRESS_EXPIRY);
        assert_eq!(table.len(), 0);
    }

    /// The ceiling's 65,536 tracked addresses, each admitted by a new
    /// source while the table is full of expiring ones: no scan of the
    /// table per new address.
    #[test]
    fn a_full_table_of_tracked_addresses_expires_without_scanning() {
        let capacity = 65_536usize;
        let mut table = AddressTable::default();
        let start = Instant::now();
        for index in 0..capacity as u32 {
            table.admit(address(index), LIMIT, start);
            table.release(&address(index));
        }
        assert_eq!(table.len(), capacity);
        let clock = Instant::now();
        let mut now = start;
        let (mut admitted, mut refused) = (0usize, 0usize);
        for index in capacity as u32..capacity as u32 + 200_000 {
            // One new source per millisecond, as `admit_inbound` handles a
            // new address: expire, refuse while full, otherwise admit.
            now += Duration::from_millis(1);
            table.expire(now);
            if table.len() >= capacity {
                refused += 1;
                continue;
            }
            table.admit(address(index), LIMIT, now);
            table.release(&address(index));
            admitted += 1;
        }
        let elapsed = clock.elapsed();
        // Full until the first entries are a minute old, then everything
        // that was idle at once expires and the table fills again.
        assert!(refused >= 59_999, "{refused}");
        assert!(admitted >= capacity, "{admitted}");
        assert!(table.len() <= capacity);
        assert_eq!(
            table.idle.len(),
            table.len(),
            "every address is idle: the index agrees with the entries"
        );
        // 200,000 scans of a 65,536-entry table are 1.3e10 visits.
        assert!(elapsed < Duration::from_secs(30), "took {elapsed:?}");
    }
}
