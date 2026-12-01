//! #1594 cross-node routing for `participant_joined` media-grant
//! re-assertion: decide from the room's claim which replica should
//! enforce, and relay the re-assert to a fresh foreign claim owner.
//!
//! Split out of `livekit_webhook.rs` so the HTTP webhook module stays
//! HTTP-shaped: claim-store reads, relay-ask plumbing, and the
//! webhook-scoped timeout policy all live here, behind one entry
//! point ([`reassert_on_claim_owner`]).

use jid::{BareJid, FullJid};
use tracing::warn;

use super::livekit_webhook::ReassertOutcome;
use super::websocket::WebSocketState;

/// Fallback when there is no fresh foreign owner to relay to (no
/// clustering, room unclaimed, stale owner lease, or the claim is this
/// node's own): acknowledge the delivery and leave convergence to the
/// owning node's reconciliation pass, exactly the pre-#1594 behavior.
/// (A claim-store read *error* is transient and maps to a LiveKit
/// retry instead — see [`route_from_claim`].)
fn converge_on_reconcile(room_jid: &BareJid, full_jid: &FullJid) -> ReassertOutcome {
    warn!(
        room = %room_jid,
        user = %full_jid.to_bare(),
        "no local room actor on this node; media grants for this join \
         will converge on the owning node's reconciliation pass",
    );
    ReassertOutcome::UnenforceableHere
}

/// Without the `clustering` feature there is no relay to route
/// through; keep the pre-#1594 acknowledge-and-reconcile behavior.
pub(super) async fn reassert_on_claim_owner(
    _state: &WebSocketState,
    room_jid: &BareJid,
    full_jid: &FullJid,
) -> ReassertOutcome {
    converge_on_reconcile(room_jid, full_jid)
}
