//! The session claim a durable resume commits under.
//!
//! A single node holds every session's claim in process, so a resume claims
//! the session on this node and commits under that claim.

use waddle_xmpp::ownership::CurrentNodeIdentityGuard;
use waddle_xmpp::pending_delivery::SmSessionId;
use waddle_xmpp::stream_management::persistence::SmClaimFence;

use super::super::WebSocketState;

/// The claim a resume holds while it commits.
pub(super) struct ResumeClaim {
    /// Keeps this node's identity from rotating until the commit is issued.
    _publication: CurrentNodeIdentityGuard,
    /// The fence the commit asserts. Absent where the claim bookkeeping
    /// holds none.
    pub(super) fence: Option<SmClaimFence>,
}

/// Why a resume has no claim to commit under. Nothing was committed to the
/// session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ClaimUnavailable;

/// Hold the session's claim on this node for a resume.
pub(super) async fn claim_for_resume(
    state: &WebSocketState,
    stream_id: &SmSessionId,
) -> Result<ResumeClaim, ClaimUnavailable> {
    let registry = &state.deps.protocol.sm_session_registry;
    let stream_id = stream_id.as_str();
    let publication = registry
        .ensure_session_claim(stream_id)
        .await
        .ok_or(ClaimUnavailable)?;
    Ok(ResumeClaim {
        _publication: publication,
        fence: registry.current_sm_claim_fence(stream_id),
    })
}
