//! #1803: "can anything at all still hand this exact full JID its copy?"
//!
//! The one answer both irreversible decisions rest on — evicting a ghost
//! occupancy (`recovery_ghosts`) and settling a frozen copy the room no longer
//! lists (`recovery_departed`). Both permanently take something away, so both
//! ask the same question with the same fail-closed rules; keeping it in one
//! place is what stops the two paths drifting apart, which is exactly how the
//! settlement came to trust a purely LOCAL answer while the eviction already
//! asked the whole cluster.
//!
//! Reachability is proven against SOCKETS, never against ownership claims: a
//! live idle socket is known only to the node holding it, and nothing
//! re-registers it anywhere when the account's claim owner dies or moves.

use std::time::Duration;

use jid::FullJid;
use waddle_xmpp::stream_management::ResumableSessionProbe;
use waddle_xmpp::telemetry::attributes::IngressReachabilityBlockReason as BlockReason;
use waddle_xmpp::telemetry::reliability::increment_ingress_recovery_reachability_blocked;

use crate::server::routes::interpret::Deps;

/// Fan-out budget for ghost repair. It runs after maintenance has already
/// classified the row as stalled, outside the per-row execution deadline, so
/// it can afford to wait out a slow peer: half a second over one peer's own
/// one-second ask budget, so a single slow peer resolves inside it rather
/// than being cut off by it.
pub(super) const GHOST_FANOUT_BUDGET: Duration = Duration::from_millis(1_500);

/// Fan-out budget for the departed-copy settlement, which runs INSIDE
/// `recover_row`'s ~1 s row deadline and before the rebuild that still has to
/// execute this row's effects. A budget that outran the row deadline would be
/// cancelled mid-flight and lose the whole attempt's work, so the settlement
/// takes the tighter bound and simply leaves the copy owed when it elapses —
/// the next pass re-asks against a warm relay cache.
pub(super) const SETTLEMENT_FANOUT_BUDGET: Duration = Duration::from_millis(500);

/// Where else this exact resource can still be reached.
///
/// The three outcomes are deliberately distinct, because the caller's
/// *classification* of the attempt depends on which one it got — see
/// `recovery_departed::settle_departed_occupants`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceReachability {
    /// Every unexpired peer denied this resource (including the degenerate
    /// single-node case). Combined with local absence, this is the only
    /// outcome that permits taking something away.
    AbsentEverywhere,
}

/// Whether THIS node can still hand the occupant its copy itself.
///
/// A missing SM registry cannot prove anything, so it also counts as
/// reachable. A registered-remote mirror is routing state, not evidence
/// that the socket still exists: only its hosting peer can answer that.
pub(super) async fn locally_reachable(deps: &Deps<'_>, occupant: &FullJid) -> bool {
    if deps.connection_registry.is_locally_hosted(occupant) {
        increment_ingress_recovery_reachability_blocked(BlockReason::LocalSocket);
        return true;
    }
    let Some(sm) = deps.sm_session_registry else {
        increment_ingress_recovery_reachability_blocked(BlockReason::SessionRegistryMissing);
        return true;
    };
    match sm.probe_resumable_session_for_full_jid(occupant).await {
        // Checks this node's memory AND the shared durable store, so a
        // session resume-stolen by another node still counts as resumable.
        ResumableSessionProbe::Present => {
            increment_ingress_recovery_reachability_blocked(BlockReason::ResumableSession);
            true
        }
        ResumableSessionProbe::Failed => {
            increment_ingress_recovery_reachability_blocked(BlockReason::SessionProbeFailed);
            true
        }
        // Resume publishes the local socket before deleting its detached
        // session. The asynchronous session read may overlap that transition.
        ResumableSessionProbe::Absent => {
            let connected = deps.connection_registry.is_locally_hosted(occupant);
            if connected {
                increment_ingress_recovery_reachability_blocked(BlockReason::LocalSocket);
            }
            connected
        }
    }
}

/// Whether anything OTHER than this node's own socket/session state can still
/// reach the exact resource: every unexpired cluster peer must answer about
/// its own sockets and sessions. Neither an actor-tree entry nor a remote
/// connection mirror can vouch for another node's socket.
pub(super) async fn reachable_elsewhere(
    deps: &Deps<'_>,
    occupant: &FullJid,
    budget: Duration,
) -> ResourceReachability {
    let reachability = reachable_on_a_peer(deps, occupant, budget).await;
    match reachability {
        ResourceReachability::AbsentEverywhere => {}
    }
    reachability
}

/// Cluster peers exist only behind the `clustering` feature; without it this
/// node is the only one there is.
async fn reachable_on_a_peer(
    _deps: &Deps<'_>,
    _occupant: &FullJid,
    _budget: Duration,
) -> ResourceReachability {
    ResourceReachability::AbsentEverywhere
}
